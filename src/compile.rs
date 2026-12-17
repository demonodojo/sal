use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ast::{FnDef, Item, Program};
use crate::device::check_devices;
use crate::diag::{Diagnostic, ErrorCode};
use crate::effects::check_effects_with_infer;
use crate::fuse::fuse_module;
use crate::incremental::{
    cache_dir, cache_key_with_deps, cache_path, import_graph_digest_with, is_cache_hit, ll_cache_path,
    load_cached_meta, obj_cache_path, store_cached_meta, CacheMeta, CompileFlags,
};
use crate::infer::infer_program;
use crate::ir::{ir_to_text, lower_program_with_callables_env};
use crate::string_expr::StringEnv;
use crate::llvm::{host_tensors_for_module, emit_llvm_with_externs, take_unknown_callees, LlvmOptions};
use crate::modules::{
    callable_fn_names, check_module_semantics, check_module_semantics_with_infer, infer_module,
    resolve_module_graph, LoadedModule,
    ModuleGraph,
};
use crate::borrowck::check_borrows;
use crate::parser::parse;
use crate::typed::TypedProgram;

#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub toolchain: crate::target::Toolchain,
    pub output: Option<PathBuf>,
    pub release: bool,
    pub instrument: bool,
    pub device: String,
    pub project_root: PathBuf,
    pub skip_link: bool,
}

#[derive(Debug)]
pub struct CompileArtifacts {
    pub program: Program,
    pub typed: TypedProgram,
    pub ir_text: String,
    pub llvm: String,
    pub binary: Option<PathBuf>,
    pub cache_hit: bool,
}

fn security_error(message: String) -> Vec<Diagnostic> {
    vec![Diagnostic::new(ErrorCode::EEffect, message, Default::default())]
}

fn discover_security(root: &Path, source: Option<&Path>) -> Result<Option<PathBuf>, Vec<Diagnostic>> {
    crate::security_policy::discover_project(root, source).map_err(security_error)
}

fn reject_unreviewed_input(root: &Path, source: Option<&Path>) -> Result<(), Vec<Diagnostic>> {
    if discover_security(root, source)?.is_some() {
        return Err(security_error("security project requires reviewed source compilation; raw AST/IR route disabled".into()));
    }
    Ok(())
}

pub fn compile_source(source: &str, opts: &CompileOptions) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    reject_unreviewed_input(&opts.project_root, None)?;
    let source = crate::reflect::with_reflect(source).map_err(|d| vec![d])?;
    let mut program = parse(&crate::interp::with_prelude_enums(&source)).map_err(|d| vec![d])?;
    crate::interp::expand_interpolation(&mut program);
    crate::inline_for::unroll_inline_for(&mut program)?;
    crate::for_loops::desugar_for(&mut program)?;
    crate::loops::desugar_break(&mut program)?;
    crate::threads::desugar_thread_spawn(&mut program)?;
    crate::protocols::desugar_drop_calls(&mut program);
    crate::methods::prepare_program(&mut program)?;
    compile_program(&program, opts)
}

pub fn compile_file(path: &Path, opts: &CompileOptions) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    if let Some(root) = discover_security(&opts.project_root, Some(path))? {
        let security = crate::security_policy::load_project(&root).map_err(security_error)?;
        let mut effective = opts.clone();
        effective.project_root = root;
        return compile_restricted_file(path, &effective, &security.policy, &security.lock);
    }
    let source = fs::read_to_string(path).map_err(|e| {
        vec![Diagnostic::new(
            ErrorCode::EInternal,
            e.to_string(),
            Default::default(),
        )]
    })?;
    let source = crate::reflect::with_reflect(&source).map_err(|d| vec![d])?;
    let mut program = parse(&crate::interp::with_prelude_enums(&source)).map_err(|d| vec![d])?;
    crate::interp::expand_interpolation(&mut program);
    crate::inline_for::unroll_inline_for(&mut program)?;
    crate::for_loops::desugar_for(&mut program)?;
    crate::loops::desugar_break(&mut program)?;
    crate::threads::desugar_thread_spawn(&mut program)?;
    crate::protocols::desugar_drop_calls(&mut program);
    compile_program_at(&program, opts, Some(path))
}

pub fn compile_program(program: &Program, opts: &CompileOptions) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    reject_unreviewed_input(&opts.project_root, None)?;
    compile_program_at(program, opts, None)
}

fn compile_program_at(
    program: &Program,
    opts: &CompileOptions,
    source_path: Option<&Path>,
) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    if opts.toolchain.target == crate::target::Target::Soso && (opts.instrument || opts.device != "cpu") {
        return Err(vec![internal_diag("soso admite CPU sin instrumentación".into())]);
    }
    if opts.toolchain.target == crate::target::Target::Soso && sanitize_enabled() {
        return Err(vec![Diagnostic::new(ErrorCode::ETarget, "--sanitize no existe para el destino soso", Default::default())]);
    }
    if let Some(path) = source_path {
        return compile_file_with_imports(program, path, opts);
    }

    print_warnings(&crate::deprecation::check_deprecations(&[(
        std::path::PathBuf::from("<input>"),
        program,
    )]));
    let infer_out = infer_program(program)?;
    let strings_for_attrs = StringEnv::from_program(program).with_infer(&infer_out);
    crate::attrs::check_layout_structs(program)?;
    crate::attrs::check_stack_lets(program, &strings_for_attrs)?;
    crate::attrs::check_no_heap_fns(program, &strings_for_attrs)?;
    crate::attrs::check_arena_fns(program)?;
    check_effects_with_infer(program, &infer_out)?;
    // The move desugaring runs before `check_borrows`: the moves it makes (`enum_take`, hoisted
    // temporaries) are then in the body the borrow checker publishes, and the lowering inserts
    // only releases.
    crate::ir::set_struct_drops(&strings_for_attrs);
    let desugared = crate::drops::desugar_moves(
        program,
        &strings_for_attrs.types,
        &strings_for_attrs.structs,
        &strings_for_attrs.enums,
        &[],
    );
    let program = &desugared;
    check_borrows(program, &infer_out)?;
    check_devices(program)?;

    let strings_env = StringEnv::from_program(program).with_infer(&infer_out);
    let typed = TypedProgram::from_program(program.clone(), infer_out.expr_types_by_fn);

    let flags = CompileFlags {
        toolchain: opts.toolchain.identity(),
        release: opts.release,
        instrument: opts.instrument,
        device: opts.device.clone(),
        emit_entry_main: true,
    };
    let key = cache_key_with_deps(program, &typed, &flags, &[]);
    let fn_names: HashMap<String, ()> = program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Fn(f) => Some((f.name.clone(), ())),
            _ => None,
        })
        .collect();
    let mut artifacts = compile_single_module(
        program,
        &typed,
        &key,
        &fn_names,
        &HashMap::new(),
        &strings_env,
        opts,
        true,
        &[],
        &crate::symbols::program_symbols(&[program]),
        None,
    )?;
    if !opts.skip_link {
        require_device_toolchain(&opts.device)?;
        let obj = module_obj_path(opts, &key);
        let externs = extern_decls(program.items.iter());
        artifacts.binary = Some(link_binary_multi(&opts.project_root, &[obj], opts, &externs)?);
    }
    Ok(artifacts)
}

/// Prints the warnings of a compilation to stderr; they never stop it.
pub fn print_warnings(warnings: &[crate::deprecation::Warning]) {
    for w in warnings {
        eprintln!("{}", w.format_human());
    }
}

fn compile_file_with_imports(
    program: &Program,
    path: &Path,
    opts: &CompileOptions,
) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    let mut graph = resolve_module_graph(path, &opts.project_root)?;
    compile_resolved_graph(program, &mut graph, opts, None)
}

/// Experimental restricted compilation. The policy must be supplied by the
/// trusted application owner. Runtime isolation and complete semantic
/// classification are still required before treating the binary as sandboxed.
pub fn compile_restricted_file(path: &Path, opts: &CompileOptions, policy: &str,
    reviewed_lock: &crate::security_lock::SecurityLock)
    -> Result<CompileArtifacts, Vec<Diagnostic>>
{
    let mut effective = opts.clone();
    if let Some(root) = discover_security(&opts.project_root, Some(path))? {
        let installed = crate::security_policy::load_project(&root).map_err(security_error)?;
        if policy != installed.policy || reviewed_lock != &installed.lock {
            return Err(security_error("explicit policy or lock differs from installed project security".into()));
        }
        effective.project_root = root;
    }
    let opts = &effective;
    if opts.instrument || opts.device != "cpu" || sanitize_enabled() {
        return Err(vec![Diagnostic::new(ErrorCode::EEffect,
            "restricted compilation currently supports only uninstrumented CPU builds", Default::default())]);
    }
    crate::security_boundary::verify_native_manifest(&opts.project_root)?;
    if !opts.skip_link && opts.toolchain.target != crate::target::Target::Linux {
        return Err(vec![Diagnostic::new(ErrorCode::EEffect,
            "restricted executable linking is currently supported only for Linux", Default::default())]);
    }
    let (mut graph, lock, provenance, authority) =
        crate::modules::restricted_compile_graph(path, &opts.project_root, policy)?;
    reviewed_lock.verify(&lock).map_err(|e| vec![Diagnostic::new(
        ErrorCode::EEffect, e, Default::default())])?;
    if !opts.skip_link {
        crate::security_boundary::verify_executable_boundary(&graph)?;
    }
    let identity = crate::security_lock::compilation_identity(&lock, &provenance)
        .map_err(|e| vec![internal_diag(e)])?;
    let root = graph.order.last().ok_or_else(|| vec![internal_diag("empty module graph".into())])?.program.clone();
    let security = RestrictedCodegen { identity: &identity, authority: &authority };
    compile_resolved_graph(&root, &mut graph, opts, Some(&security))
}

struct RestrictedCodegen<'a> {
    identity: &'a str,
    authority: &'a crate::security_ir::RuntimeAuthority,
}

fn compile_resolved_graph(
    program: &Program,
    graph: &mut ModuleGraph,
    opts: &CompileOptions,
    security: Option<&RestrictedCodegen<'_>>,
) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    let security_identity = security.map(|s| s.identity);
    let modules: Vec<(std::path::PathBuf, &Program)> =
        graph.order.iter().map(|m| (m.path.clone(), &m.program)).collect();
    print_warnings(&crate::deprecation::check_deprecations(&modules));
    // External names for the borrow checker, as `check_module_semantics` sets them; the move
    // desugaring reads signatures too.
    crate::borrowck::set_extern_sigs(crate::modules::graph_sigs(&graph));
    crate::borrowck::set_extern_enums(crate::modules::graph_enums(&graph));
    crate::borrowck::set_extern_structs(crate::modules::graph_structs(&graph));
    // The types are inferred once, before the move desugaring: the desugared body reuses the
    // spans of the expressions it replaces, and re-inferring it would lose their types.
    let mut infers = Vec::with_capacity(graph.order.len());
    for i in 0..graph.order.len() {
        let cur = graph.order[i].program.clone();
        let callees: Vec<FnDef> = graph
            .order
            .iter()
            .flat_map(|m| m.program.items.iter().filter_map(|it| if let Item::Fn(f) = it { Some(f.clone()) } else { None }))
            .collect();
        let callee_refs: Vec<&FnDef> = callees.iter().collect();
        let infer_m = infer_module(&graph.order[i], &graph, opts.toolchain.target)?;
        let progs: Vec<&Program> = graph.order.iter().map(|m| &m.program).collect();
        let strings = StringEnv::from_module_graph(&progs).with_infer(&infer_m);
        crate::ir::set_struct_drops(&strings);
        let desugared = crate::drops::desugar_moves(
            &cur,
            &strings.types,
            &strings.structs,
            &strings.enums,
            &callee_refs,
        );
        graph.order[i].program = desugared;
        infers.push(infer_m);
    }
    for (i, m) in graph.order.iter().enumerate() {
        if let Err(d) = check_module_semantics_with_infer(m, &graph, &infers[i]) {
            return Err(d);
        }
    }

    let root = graph
        .order
        .last()
        .ok_or_else(|| vec![internal_diag("empty module graph".into())])?;

    let infer_out = infers
        .last()
        .ok_or_else(|| vec![internal_diag("empty module graph".into())])?;
    let typed = TypedProgram::from_program(program.clone(), infer_out.expr_types_by_fn.clone());

    let base_flags = CompileFlags {
        toolchain: opts.toolchain.identity(),
        release: opts.release,
        instrument: opts.instrument,
        device: opts.device.clone(),
        emit_entry_main: false,
    };

    let mut all_objs = Vec::new();
    let mut object_keys = Vec::new();
    let mut all_cache_hit = true;
    let mut root_artifacts: Option<CompileArtifacts> = None;
    let callees = graph_fns(&graph);
    // Shared by every module: the import digest of a file and the graph-wide string env do
    // not depend on the module being compiled. `from_module_graph` also records the structs
    // returned by reference (`scalarize::note_ref_returned`) for the lowering below; nothing in
    // the loop resets that record (the per-module checks that do run before it).
    let mut digest_cache = crate::incremental::DigestCache::default();
    let graph_progs: Vec<&Program> = graph.order.iter().map(|x| &x.program).collect();
    let graph_strings = StringEnv::from_module_graph(&graph_progs);
    let graph_symbols = crate::symbols::program_symbols(&graph_progs);

    for (i, m) in graph.order.iter().enumerate() {
        let infer_m = &infers[i];
        // The moves are published per module, right before its lowering: the checks above ran
        // for every module first, and the last one would otherwise be what this one lowers with.
        crate::borrowck::publish_moved_locals(&m.program, infer_m);
        let strings_env = graph_strings.clone().with_infer(&infer_m);
        let typed_m = TypedProgram::from_program(m.program.clone(), infer_m.expr_types_by_fn.clone());
        let mut deps_m = if let Some(identity) = security_identity {
            // The snapshot includes all exact source hashes and import edges.
            // Do not re-read mutable source files to calculate secure keys.
            format!("sal-scs-v1:{identity}").into_bytes()
        } else {
            import_graph_digest_with(&m.program, &m.path, &graph.project_root, &mut digest_cache)
        };
        // The layout of this module's structs also depends on modules that import it (a field
        // `&'a mut Pool` there keeps `Pool` a heap block): the key carries those facts too.
        deps_m.extend(crate::scalarize::layout_digest(&strings_env.structs));
        let is_root = fs::canonicalize(&m.path).unwrap_or_else(|_| m.path.clone())
            == fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        let flags_m = CompileFlags {
            emit_entry_main: is_root,
            ..base_flags.clone()
        };
        let key_m = cache_key_with_deps(&m.program, &typed_m, &flags_m, &deps_m);
        let callables = callable_fn_names(m, &graph);
        let mut externs = extern_fn_arity(m, &graph, &callables, &strings_env);
        // The per-type glue of the other modules' structs (`drop.<Struct>`) is linked, not emitted here.
        externs.extend(crate::ir::struct_glue_externs(&strings_env, &m.program));
        let artifacts = compile_single_module(
            &m.program,
            &typed_m,
            &key_m,
            &callables,
            &externs,
            &strings_env,
            opts,
            is_root,
            &callees,
            &graph_symbols,
            security,
        )?;
        all_cache_hit &= artifacts.cache_hit;
        if is_root {
            root_artifacts = Some(artifacts);
        }
        let obj = module_obj_path(opts, &key_m);
        object_keys.push(key_m);
        all_objs.push(obj);
    }

    let root_art = root_artifacts.ok_or_else(|| {
        vec![internal_diag("root module missing from compile loop".into())]
    })?;
    let ir_text = root_art.ir_text;
    let llvm = root_art.llvm;

    let binary = if opts.skip_link {
        None
    } else {
        require_device_toolchain(&opts.device)?;
        if let Some(identity) = security_identity {
            for (obj, key) in all_objs.iter().zip(&object_keys) {
                crate::security_lock::ObjectSecurityMeta::verify(obj, identity, key)
                    .map_err(|e| vec![Diagnostic::new(ErrorCode::EEffect, e, Default::default())])?;
            }
        }
        let externs = extern_decls(graph.order.iter().flat_map(|m| m.program.items.iter()));
        if let Some(security) = security {
            if !externs.is_empty() {
                return Err(vec![internal_diag("native externs in restricted link".into())]);
            }
            Some(link_restricted_scalar(&all_objs, opts, security.authority)?)
        } else {
            Some(link_binary_multi(&opts.project_root, &all_objs, opts, &externs)?)
        }
    };

    Ok(CompileArtifacts {
        program: program.clone(),
        typed,
        ir_text,
        llvm,
        binary,
        cache_hit: all_cache_hit,
    })
}

fn extern_fn_arity(
    module: &LoadedModule,
    graph: &ModuleGraph,
    callables: &HashMap<String, ()>,
    strings_env: &StringEnv,
) -> HashMap<String, usize> {
    let local: HashSet<String> = module
        .program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Fn(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect();
    let mut out = HashMap::new();
    for name in callables.keys() {
        if local.contains(name) {
            continue;
        }
        for m in &graph.order {
            for item in &m.program.items {
                if let Item::Fn(f) = item {
                    // An `extern fn` is declared with its C types from the IR module instead.
                    if &f.name == name && !f.is_extern() {
                        // Flattened: struct parameters are passed slot by slot and a struct
                        // result adds the hidden `sret` pointer.
                        let arity = match strings_env.fn_sigs.get(name) {
                            Some(sig) => crate::scalarize::flat_arity(sig, &strings_env.structs),
                            None => f.params.len(),
                        };
                        out.insert(name.clone(), arity);
                    }
                }
            }
        }
    }
    out
}

fn graph_fns(graph: &ModuleGraph) -> Vec<&FnDef> {
    let mut out = Vec::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Fn(f) = item {
                out.push(f);
            }
        }
    }
    out
}

fn compile_single_module(
    program: &Program,
    typed: &TypedProgram,
    key: &str,
    callables: &HashMap<String, ()>,
    externs: &HashMap<String, usize>,
    strings_env: &StringEnv,
    opts: &CompileOptions,
    emit_entry_main: bool,
    callees: &[&FnDef],
    program_symbols: &std::collections::BTreeSet<String>,
    security: Option<&RestrictedCodegen<'_>>,
) -> Result<CompileArtifacts, Vec<Diagnostic>> {
    if opts.toolchain.target == crate::target::Target::Soso {
        // Walk typed AST fields, never source text (a string "gpu" is ordinary data).
        fn device(v: &serde_json::Value) -> bool {
            match v {
                serde_json::Value::Object(m) => m.iter().any(|(k, v)|
                    (k == "place" && matches!(v.as_str(), Some("gpu" | "tpu"))) || device(v)),
                serde_json::Value::Array(a) => a.iter().any(device),
                _ => false,
            }
        }
        if device(&serde_json::to_value(program).map_err(|e| vec![internal_diag(e.to_string())])?) {
            return Err(vec![internal_diag("soso admite únicamente código CPU".into())]);
        }
    }
    let meta_file = cache_path(&opts.project_root, key);
    let ll_path = ll_cache_path(&opts.project_root, key);
    let obj_path = module_obj_path(opts, key);
    let cache_hit = is_cache_hit(&meta_file, key);
    // Until LLVM cache metadata is authenticated, always regenerate restricted
    // LLVM and objects from the verified graph. Never bless existing bytes.
    let security_identity = security.map(|s| s.identity);
    let cache_hit = cache_hit && security_identity.is_none();
    let prev_meta = load_cached_meta(&meta_file);

    let mut ir = lower_program_with_callables_env(program, callables, strings_env.clone(), callees);
    fuse_module(&mut ir);
    if let Some(security) = security.filter(|_| !opts.skip_link) {
        let source_functions = callees.iter().map(|f| f.name.as_str()).collect();
        crate::security_ir::lower_literal_metadata(&mut ir, security.authority);
        crate::security_ir::verify(&ir, &source_functions, security.authority)?;
    }
    let ir_text = ir_to_text(&ir);

    let (llvm, llvm_writes) = if cache_hit && ll_path.is_file() {
        let llvm = fs::read_to_string(&ll_path).map_err(|e| vec![internal_diag(e.to_string())])?;
        let writes = prev_meta.as_ref().map(|m| m.llvm_writes).unwrap_or(1);
        (llvm, writes)
    } else {
        let tensors = host_tensors_for_module(&ir, program);
        let mut restricted_externs;
        let externs = if let Some(security) = security.filter(|_| !opts.skip_link) {
            restricted_externs = externs.clone();
            let metadata = security.authority.metadata_wrappers();
            let output = security.authority.output_wrappers();
            let environment = security.authority.environment_wrappers();
            for (symbol, (op, _, _)) in security.authority.tcp_session_wrappers() {
                if restricted_externs.insert(symbol, crate::security_ir::tcp_session_arity(op)).is_some() {
                    return Err(vec![internal_diag("restricted TCP session wrapper symbol collision".into())]);
                }
            }
            for symbol in security.authority.tcp_wrappers().keys() {
                if restricted_externs.insert(symbol.clone(), 0).is_some() {
                    return Err(vec![internal_diag("restricted TCP wrapper symbol collision".into())]);
                }
            }
            for symbol in security.authority.creation_wrappers().keys() {
                if restricted_externs.insert(symbol.clone(), 0).is_some() {
                    return Err(vec![internal_diag("restricted creation wrapper symbol collision".into())]);
                }
            }
            for (symbol, (byte, _)) in security.authority.file_wrappers() {
                if restricted_externs.insert(symbol, usize::from(byte)).is_some() {
                    return Err(vec![internal_diag("restricted file wrapper symbol collision".into())]);
                }
            }
            for (symbol, (byte, _)) in &environment {
                if restricted_externs.insert(symbol.clone(), usize::from(*byte)).is_some() {
                    return Err(vec![internal_diag("restricted environment wrapper symbol collision".into())]);
                }
            }
            for symbol in metadata.keys().chain(output.keys()) {
                if restricted_externs.insert(symbol.clone(), 0).is_some() {
                    return Err(vec![internal_diag("restricted runtime wrapper symbol collision".into())]);
                }
            }
            &restricted_externs
        } else { externs };
        let llvm = emit_llvm_with_externs(
            &ir,
            &LlvmOptions {
                target: opts.toolchain.target,
                instrument: opts.instrument,
                extern_user_fns: externs.clone(),
                emit_entry_main,
                struct_defs: crate::layout::collect_struct_defs(program),
                agg_structs: (*strings_env.structs).clone(),
                fn_sigs: (*strings_env.fn_sigs).clone(),
                program_symbols: if emit_entry_main {
                    program_symbols.iter().cloned().collect()
                } else {
                    Vec::new()
                },
            },
            &tensors,
            externs,
        );
        if let Some(security) = security.filter(|_| !opts.skip_link) {
            let source_functions = callees.iter().map(|f| f.name.as_str()).collect();
            crate::security_ir::verify_llvm_calls(&llvm, &source_functions, security.authority)?;
        }
        let unknown = take_unknown_callees();
        if !unknown.is_empty() {
            let mut names = unknown;
            names.sort();
            names.dedup();
            return Err(vec![internal_diag(format!(
                "internal: no emitter for call(s) to {} (unresolved callee reached the backend)",
                names.join(", ")
            ))]);
        }
        if let Some(parent) = ll_path.parent() {
            fs::create_dir_all(parent).map_err(|e| vec![internal_diag(e.to_string())])?;
        }
        crate::incremental::write_atomic(&ll_path, llvm.as_bytes()).map_err(|e| vec![internal_diag(e.to_string())])?;
        let writes = prev_meta.as_ref().map(|m| m.llvm_writes + 1).unwrap_or(1);
        (llvm, writes)
    };

    if !opts.skip_link {
        require_device_toolchain(&opts.device)?;
        compile_obj_from_ll(&ll_path, &obj_path, cache_hit, opts)?;
        if let Some(identity) = security_identity {
            let metadata = crate::security_lock::ObjectSecurityMeta::capture(&obj_path, identity, key)
                .map_err(|e| vec![internal_diag(e)])?;
            metadata.store(&obj_path).map_err(|e| vec![internal_diag(e)])?;
        }
    }

    let meta = CacheMeta {
        key: key.to_string(),
        llvm_writes,
        ll_path: ll_path.display().to_string(),
        obj_path: obj_path.display().to_string(),
    };
    let _ = store_cached_meta(&meta_file, &meta);

    Ok(CompileArtifacts {
        program: program.clone(),
        typed: typed.clone(),
        ir_text,
        llvm,
        binary: None,
        cache_hit,
    })
}

fn compile_obj_from_ll(
    ll_path: &Path,
    obj_path: &Path,
    cache_hit: bool,
    opts: &CompileOptions,
) -> Result<(), Vec<Diagnostic>> {
    if cache_hit && obj_path.is_file() {
        return Ok(());
    }
    if let Some(parent) = obj_path.parent() {
        fs::create_dir_all(parent).map_err(|e| vec![internal_diag(e.to_string())])?;
    }
    let opt_flag = if opts.release && !sanitize_enabled() { "-O3" } else { "-O0" };
    let mut clang = Command::new(&opts.toolchain.cc);
    if opts.toolchain.target == crate::target::Target::Soso {
        clang.args(["--target=x86_64-unknown-none-elf", "-ffreestanding", "-fno-stack-protector", "-mno-red-zone", "-fno-pic"]);
    }
    // clang writes a scratch object that `rename` puts in place: another build of the same
    // module at once never reads or links a half-written one.
    let tmp_obj = crate::incremental::scratch_path(obj_path);
    clang
        .arg("-x")
        .arg("ir")
        .arg(ll_path)
        .arg("-c")
        .arg("-o")
        .arg(&tmp_obj);
    clang.arg(opt_flag);
    if lto_enabled(opts) {
        clang.arg("-flto");
    }
    if opts.instrument || !opts.release || sanitize_enabled() {
        clang.arg("-g");
    }
    clang.args(sanitize_flags());
    let out = run_cmd(clang);
    match out {
        Ok(()) => fs::rename(&tmp_obj, obj_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_obj);
            vec![internal_diag(e.to_string())]
        }),
        Err(d) => {
            let _ = fs::remove_file(&tmp_obj);
            Err(d)
        }
    }
}

/// `sal build --sanitize` (or `SAL_SANITIZE=1`): compile and link with ASan + UBSan (LSan comes
/// with ASan on Linux), so leaks, double frees, use-after-free and overflows are reported by clang's
/// runtime independently of `--instrument`. Objects are cached apart (`module.asan.o`).
pub fn sanitize_enabled() -> bool {
    std::env::var_os("SAL_SANITIZE").is_some_and(|v| v != "0" && !v.is_empty())
}

fn sanitize_flags() -> Vec<&'static str> {
    if sanitize_enabled() {
        vec!["-fsanitize=address,undefined", "-fno-omit-frame-pointer", "-fno-sanitize-recover=undefined"]
    } else {
        Vec::new()
    }
}

/// `--release` for Linux links by full LTO: the module objects and the C runtime are LLVM
/// bitcode, so the fast path of `push`, `get`, `len`, `str_append`… inlines into the program
/// instead of costing a call (in `benches/mem/ints.sal`, about a third of the time). ThinLTO
/// imports too little across modules to get there. Off with `SAL_LTO=0`, under `--sanitize`
/// and `--instrument`, for soso, and when the C compiler cannot link bitcode.
pub fn lto_enabled(opts: &CompileOptions) -> bool {
    opts.release
        && !opts.instrument
        && !sanitize_enabled()
        && opts.toolchain.target == crate::target::Target::Linux
        && std::env::var_os("SAL_LTO").is_none_or(|v| v != "0")
        && toolchain_links_lto(&opts.project_root, &opts.toolchain.cc)
}

/// The cached object of a module. An LTO object is bitcode: it keeps its own name so that
/// a build without LTO (`SAL_LTO=0`) never links it as a native object.
fn module_obj_path(opts: &CompileOptions, key: &str) -> PathBuf {
    if lto_enabled(opts) {
        cache_dir(&opts.project_root, key).join("module.lto.o")
    } else {
        obj_cache_path(&opts.project_root, key)
    }
}

/// Whether `cc -flto` compiles and links a C file (it needs the LLVM linker plugin or lld).
/// Probed once per compiler and process, under the lock (threads that build at the same time
/// wait for one probe). A yes is also kept under `rt-cache/` so a later build does not pay for
/// the probe; a no is not, so a failure that passes (a full disk) does not stick.
fn toolchain_links_lto(root: &Path, cc: &Path) -> bool {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<(PathBuf, bool)>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, ok)) = seen.iter().find(|(c, _)| c == cc) {
        return ok;
    }
    let mut h = DefaultHasher::new();
    cc.hash(&mut h);
    env!("SAL_COMPILER_ID").hash(&mut h);
    let dir = root.join("target").join("sal-out").join("rt-cache");
    let mark = dir.join(format!("lto-{:016x}.ok", h.finish()));
    let ok = if mark.is_file() {
        true
    } else {
        let probe = dir.join(format!("lto-probe.{}", std::process::id()));
        let ok = fs::create_dir_all(&probe).is_ok()
            && fs::write(probe.join("p.c"), "int main(void) { return 0; }\n").is_ok()
            && Command::new(cc)
                .args(["-flto", "-c"])
                .arg(probe.join("p.c"))
                .arg("-o")
                .arg(probe.join("p.o"))
                .output()
                .is_ok_and(|o| o.status.success())
            && Command::new(cc)
                .arg("-flto")
                .arg(probe.join("p.o"))
                .arg("-o")
                .arg(probe.join("p"))
                .output()
                .is_ok_and(|o| o.status.success());
        let _ = fs::remove_dir_all(&probe);
        if ok {
            let _ = fs::write(&mark, "");
        }
        ok
    };
    seen.push((cc.to_path_buf(), ok));
    ok
}

/// Whether a physical device / native toolchain is present (no network).
pub fn device_toolchain_present(device: &str) -> bool {
    match device {
        "cpu" => true,
        "gpu" => {
            std::env::var_os("SAL_HAVE_GPU").is_some()
                || Path::new("/dev/nvidia0").exists()
                || command_exists("nvcc")
        }
        "tpu" => std::env::var_os("SAL_HAVE_TPU").is_some(),
        _ => false,
    }
}

fn require_device_toolchain(device: &str) -> Result<(), Vec<Diagnostic>> {
    if device_toolchain_present(device) {
        return Ok(());
    }
    Err(vec![Diagnostic::new(
        ErrorCode::EDeviceMissing,
        format!("device '{device}' or its toolchain is not available"),
        Default::default(),
    )])
}

fn command_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn runtime_dir(root: &Path) -> PathBuf {
    let candidate = root.join("runtime");
    if candidate.join("sal_runtime.c").exists() {
        candidate
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("runtime")
    }
}

/// `a.out`, or `a.out.<pid>.<n>` when `SAL_OUT_UNIQUE` is set: tests that compile on many
/// threads (or in many processes) opt in so they do not overwrite each other's binary.
fn default_bin_name() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if std::env::var_os("SAL_OUT_UNIQUE").is_some() {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("a.out.{}.{n}", std::process::id())
    } else {
        "a.out".to_string()
    }
}

/// The `extern fn`s among `items`, once per link symbol (SPEC «Enlace con Rust»).
fn extern_decls<'a>(items: impl Iterator<Item = &'a Item>) -> Vec<crate::rust_link::ExternDecl> {
    let mut out: Vec<crate::rust_link::ExternDecl> = Vec::new();
    for item in items {
        if let Item::Fn(f) = item {
            if let Some(sym) = &f.extern_sym {
                if !out.iter().any(|e| &e.symbol == sym) {
                    out.push(crate::rust_link::ExternDecl { symbol: sym.clone(), span: f.span });
                }
            }
        }
    }
    out
}

/// Link the verified scalar subset without project runtime sources, Rust
/// crates, libc, dynamic loader or SDK libraries. The fixed entry stub is
/// compiler-owned, and has no access to the initial argv/environment.
fn link_restricted_scalar(objects: &[PathBuf], opts: &CompileOptions, authority: &crate::security_ir::RuntimeAuthority)
    -> Result<PathBuf, Vec<Diagnostic>>
{
    let out_dir = opts.project_root.join("target").join("sal-out");
    fs::create_dir_all(&out_dir).map_err(|e| vec![internal_diag(e.to_string())])?;
    let bin = opts.output.clone().unwrap_or_else(|| out_dir.join("restricted-a.out"));
    if let Some(parent) = bin.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| vec![internal_diag(e.to_string())])?;
    }
    let entry = crate::incremental::scratch_path(&out_dir.join("restricted-entry.S"));
    // Linux x86-64 process entry, stack aligned for the System V ABI.
    // The only syscall in this compiler-owned stub is exit.
    let asm = concat!(
        ".text\n.globl _start\n.type _start,@function\n_start:\n",
        "mov (%rsp),%rax\nlea 16(%rsp,%rax,8),%rax\nmov %rax,.Lscs_envp(%rip)\n",
        "xor %ebp,%ebp\nandq $-16,%rsp\nxor %edi,%edi\nxor %esi,%esi\n",
        "call main\nmov %rax,%rdi\nmov $60,%eax\nsyscall\nud2\n",
        ".globl sal_runtime_init\n.type sal_runtime_init,@function\nsal_runtime_init:\nret\n",
        ".bss\n.balign 8\n.Lscs_envp:\n.quad 0\n",
        ".section .note.GNU-stack,\"\",@progbits\n"
    );
    let mut asm = asm.to_owned();
    if authority.needs(crate::capabilities::Capability::Clock) {
        // Fixed CLOCK_MONOTONIC, private stack result, no caller-supplied
        // syscall number, clock ID or pointer. Return zero on OS failure.
        asm.push_str(concat!(
            ".text\n.globl sal_now_ns\n.type sal_now_ns,@function\nsal_now_ns:\n",
            "sub $16,%rsp\nmov $228,%eax\nmov $1,%edi\nmov %rsp,%rsi\nsyscall\n",
            "test %rax,%rax\njnz .Lclock_failed\nmov (%rsp),%rax\n",
            "imul $1000000000,%rax,%rax\nadd 8(%rsp),%rax\nadd $16,%rsp\nret\n",
            ".Lclock_failed:\nxor %eax,%eax\nadd $16,%rsp\nret\n"
        ));
    }
    if authority.needs(crate::capabilities::Capability::StdioWrite) {
        // Only signed integer output to fd 1, formatted in a private bounded
        // stack buffer. No SAL-provided address, length, or descriptor.
        asm.push_str(concat!(
            ".text\n.globl sal_print_i64\n.type sal_print_i64,@function\nsal_print_i64:\n",
            "sub $40,%rsp\nmov %rdi,%r8\nmov %rdi,%rax\nxor %r9d,%r9d\n",
            "test %rax,%rax\njns .Lprint_magnitude\nmov $1,%r9d\nneg %rax\n",
            ".Lprint_magnitude:\nlea 39(%rsp),%rsi\nmovb $10,(%rsi)\nmov $10,%r10d\n",
            ".Lprint_digit:\nxor %edx,%edx\ndiv %r10\nadd $48,%dl\ndec %rsi\nmov %dl,(%rsi)\n",
            "test %rax,%rax\njnz .Lprint_digit\ntest %r9d,%r9d\njz .Lprint_length\n",
            "dec %rsi\nmovb $45,(%rsi)\n.Lprint_length:\nlea 40(%rsp),%rdx\nsub %rsi,%rdx\n",
            ".Lprint_write:\nmov $1,%eax\nmov $1,%edi\nsyscall\ncmp $-4,%rax\nje .Lprint_write\n",
            "test %rax,%rax\njle .Lprint_done\nadd %rax,%rsi\nsub %rax,%rdx\njnz .Lprint_write\n",
            ".Lprint_done:\nmov %r8,%rax\nadd $40,%rsp\nret\n"
        ));
    }
    for (symbol, path) in authority.metadata_wrappers() {
        append_metadata_wrapper(&mut asm, &symbol, &path);
    }
    for (symbol, (stderr, value)) in authority.output_wrappers() {
        append_output_wrapper(&mut asm, &symbol, stderr, &value);
    }
    for (symbol, (byte, name)) in authority.environment_wrappers() {
        append_environment_wrapper(&mut asm, &symbol, byte, &name);
    }
    let files = authority.file_wrappers();
    let creations = authority.creation_wrappers();
    let tcp = authority.tcp_wrappers();
    let sessions = authority.tcp_session_wrappers();
    for (symbol, (op, owner, address)) in &sessions {
        append_tcp_session_wrapper(&mut asm, symbol, *op, *owner, *address);
    }
    for (symbol, address) in &tcp {
        append_tcp_wrapper(&mut asm, symbol, *address);
    }
    for (symbol, (path, data)) in &creations {
        append_creation_wrapper(&mut asm, symbol, path, data);
    }
    for (symbol, (byte, path)) in &files {
        append_file_wrapper(&mut asm, symbol, *byte, path);
    }
    fs::write(&entry, asm).map_err(|e| vec![internal_diag(e.to_string())])?;
    // The mediator is compiler-owned source embedded at build time. Do not
    // use a runtime C file, headers or build scripts from the SAL project.
    let helper = if files.is_empty() && creations.is_empty() && tcp.is_empty() && sessions.is_empty() { None } else {
        let source = crate::incremental::scratch_path(&out_dir.join("scs-file.c"));
        let object = crate::incremental::scratch_path(&out_dir.join("scs-file.o"));
        fs::write(&source, include_str!("../runtime/scs_file_scalar.c"))
            .map_err(|e| vec![internal_diag(e.to_string())])?;
        let mut cc = Command::new(&opts.toolchain.cc);
        cc.args(["--target=x86_64-unknown-linux-gnu", "-x", "c", "-std=c11",
            "-O2", "-ffreestanding", "-fno-builtin", "-fno-stack-protector",
            "-fno-unwind-tables", "-fno-asynchronous-unwind-tables", "-c"])
            .arg(&source).arg("-o").arg(&object);
        let result = run_cmd(cc);
        let _ = fs::remove_file(&source);
        if let Err(errors) = result {
            let _ = fs::remove_file(&entry);
            let _ = fs::remove_file(&object);
            return Err(errors);
        }
        Some(object)
    };
    let mut link = Command::new(&opts.toolchain.cc);
    link.args(["--target=x86_64-unknown-linux-gnu", "-nostdlib", "-static", "-no-pie",
        "-Wl,-e,_start", "-Wl,--no-undefined"]);
    if lto_enabled(opts) { link.arg("-flto"); }
    link.args(objects);
    if let Some(object) = &helper { link.arg(object); }
    link.args(["-x", "assembler"]).arg(&entry).arg("-o").arg(&bin);
    let result = run_cmd(link);
    let _ = fs::remove_file(&entry);
    if let Some(object) = helper { let _ = fs::remove_file(object); }
    result?;
    Ok(bin)
}

/// A fixed literal-only metadata query. Linux statx and faccessat2 operate
/// on the same O_PATH descriptor; there is no pathname re-open or fallback.
/// The compiler emits path bytes, not interpolated assembler text.
/// Emit immutable data bytes and a zero-argument wrapper. The payload cannot
/// be replaced by a pointer, and the stream is fixed at compilation time.
fn append_output_wrapper(asm: &mut String, symbol: &str, stderr: bool, value: &str) {
    use std::fmt::Write as _;
    let fd = if stderr { 2 } else { 1 };
    let _ = writeln!(asm, ".section .rodata\n.L{symbol}_data:");
    for chunk in value.as_bytes().chunks(32) {
        let bytes = chunk.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let _ = writeln!(asm, ".byte {bytes}");
    }
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    let _ = writeln!(asm, "lea .L{symbol}_data(%rip),%rsi\nmov ${},%edx", value.len());
    let _ = writeln!(asm, ".L{symbol}_loop:\ntest %rdx,%rdx\njz .L{symbol}_ok\nmov $1,%eax\nmov ${fd},%edi\nsyscall\ncmp $-4,%rax\nje .L{symbol}_loop\ntest %rax,%rax\njle .L{symbol}_error\nadd %rax,%rsi\nsub %rax,%rdx\njmp .L{symbol}_loop");
    let _ = writeln!(asm, ".L{symbol}_ok:\nxor %eax,%eax\nret\n.L{symbol}_error:\nmov $1,%eax\nret");
}

/// Read the initial process environment without exposing its addresses.
/// A fixed name is embedded as bytes. Results are length or unsigned byte,
/// with -1 for absence, invalid index, or the bounded scan being exceeded.
fn append_environment_wrapper(asm: &mut String, symbol: &str, byte: bool, name: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(asm, ".section .rodata\n.L{symbol}_name:");
    for chunk in name.as_bytes().chunks(32) {
        let bytes = chunk.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let _ = writeln!(asm, ".byte {bytes}");
    }
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    if byte {
        let _ = writeln!(asm, "mov %rdi,%rsi\ntest %rsi,%rsi\njs .L{symbol}_fail\ncmp $1048576,%rsi\njae .L{symbol}_fail");
    }
    let _ = writeln!(asm, "mov .Lscs_envp(%rip),%r8\ntest %r8,%r8\njz .L{symbol}_fail\nlea .L{symbol}_name(%rip),%r10\nmov $65536,%r11d");
    let _ = writeln!(asm, ".L{symbol}_next:\ntest %r11d,%r11d\njz .L{symbol}_fail\ndec %r11d\nmov (%r8),%r9\ntest %r9,%r9\njz .L{symbol}_fail\nadd $8,%r8\nxor %ecx,%ecx");
    let _ = writeln!(asm, ".L{symbol}_match:\ncmp ${},%rcx\nje .L{symbol}_equals\nmovzbl (%r9,%rcx),%edx\ncmpb (%r10,%rcx),%dl\njne .L{symbol}_next\ninc %rcx\njmp .L{symbol}_match", name.len());
    let _ = writeln!(asm, ".L{symbol}_equals:\ncmpb $61,(%r9,%rcx)\njne .L{symbol}_next\nlea 1(%r9,%rcx),%r9\nxor %ecx,%ecx");
    let _ = writeln!(asm, ".L{symbol}_length:\ncmp $1048576,%rcx\nja .L{symbol}_fail\ncmpb $0,(%r9,%rcx)\nje .L{symbol}_found\ninc %rcx\njmp .L{symbol}_length\n.L{symbol}_found:");
    if byte {
        let _ = writeln!(asm, "cmp %rcx,%rsi\njae .L{symbol}_fail\nmovzbl (%r9,%rsi),%eax\nret");
    } else {
        let _ = writeln!(asm, "mov %rcx,%rax\nret");
    }
    let _ = writeln!(asm, ".L{symbol}_fail:\nmov $-1,%rax\nret");
}

/// A fixed literal path is the only pointer accepted by the trusted mediator.
/// The wrapper forwards a scalar index and an immutable operation selector.
/// Both operands and the exact byte count come from trusted read-only data.
/// Encode the Linux sockaddr ABI from compiler-parsed IP bytes, not a
/// user-supplied pointer or a hostname resolved at execution time.
/// Session wrappers carry a private compiler-generated owner and endpoint.
/// The only caller operands are the integer handle and optional byte.
fn append_tcp_session_wrapper(asm: &mut String, symbol: &str, op: u8, owner: u64,
    address: std::net::SocketAddr) {
    use std::fmt::Write as _;
    let (_, mut bytes) = tcp_sockaddr(address);
    let len = bytes.len();
    bytes.resize(28, 0);
    let values = bytes.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
    let _ = writeln!(asm, ".section .rodata\n.balign 8\n.L{symbol}_endpoint:\n.quad {owner}\n.long {len}\n.byte {values}");
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    match op {
        0 | 4 => { let _ = writeln!(asm, "xor %edx,%edx\nxor %ecx,%ecx"); }
        1 | 6 => { let _ = writeln!(asm, "mov %rsi,%rcx\nmov %rdi,%rdx"); }
        2 | 3 | 5 | 7 | 8 | 9 => { let _ = writeln!(asm, "mov %rdi,%rdx\nxor %ecx,%ecx"); }
        _ => unreachable!("invalid compiler-owned TCP operation"),
    }
    let _ = writeln!(asm, "lea .L{symbol}_endpoint(%rip),%rdi\nmov ${op},%esi\njmp scs_tcp_session");
}

fn tcp_sockaddr(address: std::net::SocketAddr) -> (u8, Vec<u8>) {
    match address {
        std::net::SocketAddr::V4(a) => {
            let mut bytes = vec![2, 0];
            bytes.extend(a.port().to_be_bytes());
            bytes.extend(a.ip().octets());
            bytes.extend([0; 8]);
            (2, bytes)
        }
        std::net::SocketAddr::V6(a) => {
            let mut bytes = vec![10, 0];
            bytes.extend(a.port().to_be_bytes());
            bytes.extend([0; 4]);
            bytes.extend(a.ip().octets());
            bytes.extend([0; 4]);
            (10, bytes)
        }
    }
}

fn append_tcp_wrapper(asm: &mut String, symbol: &str, address: std::net::SocketAddr) {
    use std::fmt::Write as _;
    let (family, bytes) = tcp_sockaddr(address);
    let values = bytes.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
    let _ = writeln!(asm, ".section .rodata\n.balign 8\n.L{symbol}_addr:\n.byte {values}");
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    let _ = writeln!(asm, "lea .L{symbol}_addr(%rip),%rdi\nmov ${family},%esi\nmov ${},%edx\njmp scs_tcp_probe", bytes.len());
}

fn append_creation_wrapper(asm: &mut String, symbol: &str, path: &str, data: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(asm, ".section .rodata\n.L{symbol}_path:");
    let bytes: Vec<u8> = path.bytes().chain(std::iter::once(0)).collect();
    for chunk in bytes.chunks(32) {
        let values = chunk.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let _ = writeln!(asm, ".byte {values}");
    }
    let _ = writeln!(asm, ".L{symbol}_data:");
    for chunk in data.as_bytes().chunks(32) {
        let values = chunk.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let _ = writeln!(asm, ".byte {values}");
    }
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    let _ = writeln!(asm, "lea .L{symbol}_path(%rip),%rdi\nlea .L{symbol}_data(%rip),%rsi\nmov ${},%edx\njmp scs_file_create", data.len());
}

fn append_file_wrapper(asm: &mut String, symbol: &str, byte: bool, path: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(asm, ".section .rodata\n.L{symbol}_path:");
    let bytes: Vec<u8> = path.bytes().chain(std::iter::once(0)).collect();
    for chunk in bytes.chunks(32) {
        let values = chunk.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
        let _ = writeln!(asm, ".byte {values}");
    }
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    if byte {
        let _ = writeln!(asm, "mov %rdi,%rsi\nmov $1,%edx");
    } else {
        let _ = writeln!(asm, "xor %esi,%esi\nxor %edx,%edx");
    }
    let _ = writeln!(asm, "lea .L{symbol}_path(%rip),%rdi\njmp scs_file_scalar");
}

fn append_metadata_wrapper(asm: &mut String, symbol: &str, path: &str) {
    use std::fmt::Write as _;
    let bytes = path.bytes().chain(std::iter::once(0))
        .map(|b| b.to_string()).collect::<Vec<_>>().join(",");
    let _ = writeln!(asm, ".section .rodata\n.L{symbol}_path:\n.byte {bytes}\n.L{symbol}_empty:\n.byte 0\n.balign 8\n.L{symbol}_how:\n.quad 0x280000,0,7");
    let _ = writeln!(asm, ".text\n.globl sal_u_{symbol}\n.type sal_u_{symbol},@function\nsal_u_{symbol}:");
    let _ = writeln!(asm, "mov $437,%eax\nmov $-100,%edi\nlea .L{symbol}_path(%rip),%rsi\nlea .L{symbol}_how(%rip),%rdx\nmov $24,%r10d\nsyscall\ntest %rax,%rax\njs .L{symbol}_fail");
    let _ = writeln!(asm, "mov %rax,%r9\nsub $256,%rsp\nmov $332,%eax\nmov %r9,%rdi\nlea .L{symbol}_empty(%rip),%rsi\nmov $4096,%edx\nmov $5,%r10d\nmov %rsp,%r8\nsyscall\ntest %rax,%rax\njnz .L{symbol}_close_fail");
    // struct statx: mask 0, nlink 16, mode 28. Only regular single-link files.
    let _ = writeln!(asm, "mov (%rsp),%eax\nand $5,%eax\ncmp $5,%eax\njne .L{symbol}_close_fail\ncmpl $1,16(%rsp)\njne .L{symbol}_close_fail\nmovzwl 28(%rsp),%eax\nand $0xf000,%eax\ncmp $0x8000,%eax\njne .L{symbol}_close_fail");
    let _ = writeln!(asm, "mov $439,%eax\nmov %r9,%rdi\nlea .L{symbol}_empty(%rip),%rsi\nmov $4,%edx\nmov $4096,%r10d\nsyscall\ntest %rax,%rax\nsete %r8b\nmovzbl %r8b,%r8d\njmp .L{symbol}_close");
    let _ = writeln!(asm, ".L{symbol}_close_fail:\nxor %r8d,%r8d\n.L{symbol}_close:\nmov $3,%eax\nmov %r9,%rdi\nsyscall\nmov %r8,%rax\nadd $256,%rsp\nret\n.L{symbol}_fail:\nxor %eax,%eax\nret");
}

fn link_binary_multi(
    root: &Path,
    obj_paths: &[PathBuf],
    opts: &CompileOptions,
    externs: &[crate::rust_link::ExternDecl],
) -> Result<PathBuf, Vec<Diagnostic>> {
    let out_dir = root.join("target").join("sal-out");
    fs::create_dir_all(&out_dir).map_err(|e| vec![internal_diag(e.to_string())])?;
    let bin = opts.output.clone().unwrap_or_else(|| out_dir.join(default_bin_name()));
    if let Some(parent) = bin.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| vec![internal_diag(e.to_string())])?;
    }
    if opts.toolchain.target == crate::target::Target::Soso {
        let sdk = &opts.toolchain.sdk;
        for f in ["manifest.txt", "link.ld", "libsal-soso.a", "runtime.o", "kernels.o"] {
            if !sdk.join(f).is_file() { return Err(vec![internal_diag(format!("SDK de Sal incompleto: {}", sdk.join(f).display()))]); }
        }
        let mut link = Command::new(&opts.toolchain.linker);
        if opts.toolchain.linker.file_name().is_some_and(|s| s == "rust-lld") { link.args(["-flavor", "gnu"]); }
        link.args(["-static", "--gc-sections"]);
        // The native wild-soso linker owns the fixed 0x400000 layout and
        // selects _start itself; it does not interpret GNU linker scripts.
        if !(cfg!(target_os = "soso") && opts.toolchain.linker.file_name().is_some_and(|s| s == "wild-soso")) {
            link.arg("-T").arg(sdk.join("link.ld"));
        }
        link.args(obj_paths).arg(sdk.join("runtime.o")).arg(sdk.join("kernels.o"))
            .arg(sdk.join("libsal-soso.a")).arg("-o").arg(&bin);
        run_cmd(link)?;
        return Ok(bin);
    }
    let opt_flag = if opts.release && !sanitize_enabled() { "-O3" } else { "-O0" };

    let runtime = runtime_dir(root);
    let use_cuda = opts.device == "gpu" && device_toolchain_present("gpu") && command_exists("nvcc");
    let gpu_obj = if use_cuda {
        let obj = out_dir.join("sal_gpu_matmul.o");
        let mut nvcc = Command::new("nvcc");
        nvcc.arg("-c")
            .arg(runtime.join("gpu_matmul.cu"))
            .arg("-o")
            .arg(&obj)
            .arg("-DSAL_USE_CUDA=1");
        if opts.release {
            nvcc.arg("-O3");
        } else {
            nvcc.arg("-O0");
        }
        run_cmd(nvcc)?;
        Some(obj)
    } else {
        None
    };

    // Runtime C sources are compiled once per (source, flags) into cached
    // objects, so linking a program does not recompile ~3.5k lines of C.
    let mut defs: Vec<&str> = sanitize_flags();
    // Threads (SPEC «Hilos»): the runtime uses pthreads on linux.
    defs.push("-pthread");
    if gpu_obj.is_some() {
        defs.push("-DSAL_USE_CUDA=1");
    }
    if opts.instrument {
        defs.push("-DSAL_INSTRUMENT=1");
    }
    // Bitcode runtime: the program inlines it at link time (see `lto_enabled`). The flag is
    // part of the object's cache key, so native and bitcode objects never mix.
    let lto = lto_enabled(opts);
    if lto {
        defs.push("-flto");
    }
    let mut rt_srcs = vec![runtime.join("sal_runtime.c")];
    rt_srcs.push(runtime.join("soso/linux_host_syscall.c"));
    rt_srcs.push(runtime.join("kernels.c"));
    rt_srcs.push(runtime.join("instrument.c"));
    rt_srcs.push(runtime.join("sal_threads.c"));
    let rt_objs = runtime_objects(&out_dir, &rt_srcs, &defs, opt_flag, &opts.toolchain.cc)?;

    // SPEC «Enlace con Rust»: the `[rust]` crates, built by cargo, and their native libraries.
    let rust = crate::rust_link::build_crates(root, opts.release)?;
    crate::rust_link::check_symbols(&rust, externs)?;

    let mut link = Command::new(&opts.toolchain.cc);
    for obj in obj_paths {
        link.arg(obj);
    }
    for obj in &rt_objs {
        link.arg(obj);
    }
    if let Some(obj) = gpu_obj {
        link.arg(obj);
        if let Ok(cuda_home) = std::env::var("CUDA_HOME") {
            link.arg(format!("-L{cuda_home}/lib64"));
        } else {
            link.arg("-L/usr/local/cuda/lib64");
        }
        link.arg("-lcudart");
    }
    link.args(sanitize_flags());
    if lto {
        link.arg("-flto");
    }
    for lib in &rust.libs {
        link.arg(lib);
    }
    link.arg("-o").arg(&bin).arg(opt_flag).arg("-lm").arg("-pthread");
    link.args(&rust.native);
    run_cmd(link)?;
    Ok(bin)
}

/// Compile each runtime source to a cached object (keyed by contents, flags
/// and compiler); missing ones are built in parallel. The cache lives next to
/// the output binary under `rt-cache/`.
fn runtime_objects(
    out_dir: &Path,
    srcs: &[PathBuf],
    defs: &[&str],
    opt_flag: &str,
    cc: &Path,
) -> Result<Vec<PathBuf>, Vec<Diagnostic>> {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    // Tests (and hosts) may link several programs at once; a tmp keyed only by
    // pid races when two threads compile the same missing object.
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = out_dir.join("rt-cache");
    fs::create_dir_all(&dir).map_err(|e| vec![internal_diag(e.to_string())])?;
    let mut objs = Vec::new();
    let mut children = Vec::new();
    for src in srcs {
        let text = fs::read(src).map_err(|e| vec![internal_diag(format!("{}: {e}", src.display()))])?;
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        defs.hash(&mut h);
        opt_flag.hash(&mut h);
        cc.hash(&mut h);
        let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("rt");
        let obj = dir.join(format!("{stem}-{:016x}.o", h.finish()));
        if !obj.is_file() {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!(
                "{stem}-{:016x}.{}-{seq}.tmp",
                h.finish(),
                std::process::id()
            ));
            let mut cmd = Command::new(cc);
            cmd.arg("-c").arg(src).args(defs).arg(opt_flag).arg("-w").arg("-o").arg(&tmp);
            let child = cmd
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|e| vec![internal_diag(e.to_string())])?;
            children.push((child, tmp, obj.clone()));
        }
        objs.push(obj);
    }
    for (child, tmp, obj) in children {
        let out = child.wait_with_output().map_err(|e| vec![internal_diag(e.to_string())])?;
        if !out.status.success() {
            let _ = fs::remove_file(&tmp);
            return Err(vec![internal_diag(String::from_utf8_lossy(&out.stderr).into_owned())]);
        }
        // Another concurrent linker may already have published `obj`.
        if let Err(e) = fs::rename(&tmp, &obj) {
            let _ = fs::remove_file(&tmp);
            if !obj.is_file() {
                return Err(vec![internal_diag(e.to_string())]);
            }
        }
    }
    Ok(objs)
}

fn run_cmd(mut cmd: Command) -> Result<(), Vec<Diagnostic>> {
    let out = cmd.output().map_err(|e| vec![internal_diag(format!("{}: {e}", cmd.get_program().to_string_lossy()))])?;
    if !out.status.success() {
        return Err(vec![internal_diag(format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        ))]);
    }
    Ok(())
}

fn internal_diag(msg: String) -> Diagnostic {
    Diagnostic::new(ErrorCode::EInternal, msg, Default::default())
}

/// Every function of the module graph, in order: the callees the drops pass looks at.
fn graph_callee_fns(graph: &ModuleGraph) -> Vec<&FnDef> {
    let mut out = Vec::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Fn(f) = item {
                out.push(f);
            }
        }
    }
    out
}

/// IR of `file` as the bootstrap compiler lowers it (the `sal emit ir` text): the module graph,
/// inference, the moves the borrow checker publishes, drops, lowering and fusion.
pub fn bootstrap_ir_text(
    file: &Path,
    root: &Path,
    target: crate::target::Target,
) -> Result<String, Vec<Diagnostic>> {
    reject_unreviewed_input(root, Some(file))?;
    let graph = resolve_module_graph(&file.to_path_buf(), &root.to_path_buf())?;
    let root_mod = graph.order.last().expect("empty module graph");
    let callables = callable_fn_names(root_mod, &graph);
    // The moves the borrow checker publishes depend on the other modules' signatures, as when
    // compiling (`compile_file_with_imports`).
    crate::borrowck::set_extern_sigs(crate::modules::graph_sigs(&graph));
    crate::borrowck::set_extern_enums(crate::modules::graph_enums(&graph));
    crate::borrowck::set_extern_structs(crate::modules::graph_structs(&graph));
    let infer_out = infer_module(root_mod, &graph, target)?;
    let graph_progs: Vec<&Program> = graph.order.iter().map(|m| &m.program).collect();
    let strings = StringEnv::from_module_graph(&graph_progs).with_infer(&infer_out);
    let callees = graph_callee_fns(&graph);
    // The drops pass reads the moves the borrow checker publishes (SPEC «Memoria»); a call moves
    // its by-value arguments by the callee's parameter modes, which `check_borrows` loads when
    // compiling. Without them `emit ir` showed a lowering other than the one compiled.
    crate::ownership::load_param_modes(&root_mod.program);
    crate::ir::set_struct_drops(&strings);
    let desugared = crate::drops::desugar_moves(
        &root_mod.program,
        &strings.types,
        &strings.structs,
        &strings.enums,
        &callees,
    );
    crate::borrowck::publish_moved_locals(&desugared, &infer_out);
    let mut ir = lower_program_with_callables_env(&desugared, &callables, strings, &callees);
    crate::fuse::fuse_module(&mut ir);
    Ok(ir_to_text(&ir))
}
