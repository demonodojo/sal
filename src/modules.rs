use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::ast::{EnumDef, FnDef, FrameDef, Item, Program, StructDef};
use crate::consteval::ConstValue;
use crate::diag::{Diagnostic, ErrorCode, DiagResult};
use crate::parser::parse;
use crate::span::Span;

/// Exported signatures visible across modules.
#[derive(Default, Clone)]
pub struct ModuleExports {
    pub structs: HashMap<String, StructDef>,
    pub enums: HashMap<String, EnumDef>,
    pub frames: HashMap<String, FrameDef>,
    /// Signatures only (`FnDef::signature`): the bodies stay in their module.
    pub fns: HashMap<String, FnDef>,
    pub protocols: HashMap<String, crate::ast::ProtocolDef>,
    pub consts: HashMap<String, ConstValue>,
}

#[derive(Clone)]
pub struct LoadedModule {
    pub path: PathBuf,
    pub program: Program,
    /// The module defines `method`s (`methods::has_methods` before desugaring).
    pub has_methods: bool,
}

#[derive(Clone)]
pub struct ModuleGraph {
    pub root: PathBuf,
    pub project_root: PathBuf,
    /// Dependency order: imports before importers; root is last.
    pub order: Vec<LoadedModule>,
}

/// Extra search bases from manifest paths and lock packages (see `packages` module).
pub fn dependency_search_bases(project_root: &Path) -> Vec<PathBuf> {
    crate::packages::dependency_search_bases(project_root)
        .into_iter()
        .map(|b| b.path)
        .collect()
}

fn all_search_bases(project_root: &Path) -> Vec<crate::packages::DepSearchBase> {
    crate::packages::dependency_search_bases(project_root)
}

fn dep_split_matches(base: &crate::packages::DepSearchBase, dep: &str) -> bool {
    if base
        .dep_name
        .as_deref()
        .is_some_and(|n| n == dep || (n == "std" && dep == "std"))
    {
        return true;
    }
    base.path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == dep)
}

pub fn resolve_import_path_with_manifest(
    import_path: &str,
    source_file: &Path,
    project_root: &Path,
) -> Option<PathBuf> {
    // Same order as always (source dir, project root, `sal_modules/`, dependencies), but the
    // dependency bases read `Sal.toml`/`Sal.lock`: only when nothing nearer has the file.
    let mut candidates = Vec::new();
    if let Some(dir) = source_file.parent() {
        push_candidates(&mut candidates, dir, import_path);
    }
    push_candidates(&mut candidates, project_root, import_path);
    push_candidates(&mut candidates, &project_root.join("sal_modules"), import_path);
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let mut candidates = Vec::new();
    for base in all_search_bases(project_root) {
        push_candidates(&mut candidates, &base.path, import_path);
        if let Some((dep, rest)) = import_path.split_once('/') {
            if dep_split_matches(&base, dep) {
                push_candidates(&mut candidates, &base.path, rest);
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn push_candidates(out: &mut Vec<PathBuf>, base: &Path, import_path: &str) {
    out.push(base.join(import_path));
    if !import_path.ends_with(".sal") {
        out.push(base.join(format!("{import_path}.sal")));
    }
}

thread_local! {
    /// `fs::canonicalize` per path. Module lookups compare `path_key`s inside loops over the
    /// graph, and each canonicalization is a `readlink` per path component (millions on
    /// `selfhost/main.sal`); `packages` clears this when it changes links or packages
    /// (`forget_path_keys`).
    static PATH_KEYS: std::cell::RefCell<HashMap<PathBuf, PathBuf>> = std::cell::RefCell::new(HashMap::new());
}

/// The canonical path of a module, the key that identifies it in the graph. Only a path that
/// canonicalizes is kept, so a file created later is not stuck with the raw path.
pub(crate) fn path_key(path: &Path) -> PathBuf {
    if let Some(key) = PATH_KEYS.with(|k| k.borrow().get(path).cloned()) {
        return key;
    }
    match fs::canonicalize(path) {
        Ok(key) => {
            PATH_KEYS.with(|k| k.borrow_mut().insert(path.to_path_buf(), key.clone()));
            key
        }
        Err(_) => path.to_path_buf(),
    }
}

pub(crate) fn forget_path_keys() {
    PATH_KEYS.with(|k| k.borrow_mut().clear());
}

pub fn resolve_module_graph(root: &Path, project_root: &Path) -> Result<ModuleGraph, Vec<Diagnostic>> {
    resolve_module_graph_with_provenance(root, project_root).map(|(graph, _)| graph)
}

/// Transitional provenance report for original functions, generic copies and
/// simple lambda specializations and unambiguous provided protocol methods.
/// Mixed-origin bodies remain unregistered. This is not enforcement.
pub fn resolve_module_graph_with_provenance(root: &Path, project_root: &Path)
    -> Result<(ModuleGraph, crate::security_provenance::Provenance), Vec<Diagnostic>>
{
    resolve_graph_impl(root, project_root, None)
}

/// Experimental audit of the actual compiler graph, using the same source
/// bytes for declarations, hashes and transformations. Does not emit code.
pub fn audit_transformed_graph(root: &Path, project_root: &Path, policy: &str)
    -> Result<(), Vec<Diagnostic>>
{
    audited_graph_snapshot(root, project_root, policy, false).map(|_| ())
}

/// Restrictive validation only: no code generation and no runtime guarantee.
pub fn restricted_graph_snapshot(root: &Path, project_root: &Path, policy: &str)
    -> Result<crate::security_lock::SecurityLock, Vec<Diagnostic>>
{
    audited_graph_snapshot(root, project_root, policy, true).map(|(_, lock, _, _)| lock)
}

/// The verified graph is returned by value: callers must not resolve the source again.
pub(crate) fn restricted_compile_graph(root: &Path, project_root: &Path, policy: &str)
    -> Result<(ModuleGraph, crate::security_lock::SecurityLock, String, crate::security_ir::RuntimeAuthority), Vec<Diagnostic>>
{
    audited_graph_snapshot(root, project_root, policy, true)
}

fn audited_graph_snapshot(root: &Path, project_root: &Path, policy: &str, restricted: bool)
    -> Result<(ModuleGraph, crate::security_lock::SecurityLock, String, crate::security_ir::RuntimeAuthority), Vec<Diagnostic>>
{
    let mut audit = SecurityGraphInput::default();
    let (graph, provenance) = resolve_graph_impl(root, project_root, Some(&mut audit))?;
    let fail = |message: String| Diagnostic::new(ErrorCode::EEffect, message, Default::default());
    crate::security_graph::verify_scoped_imports(&audit.modules)
        .map_err(|errors| errors.into_iter().map(fail).collect::<Vec<_>>())?;
    crate::security_policy::check_policy(policy, root, project_root, &audit.modules)
        .map_err(|message| vec![fail(message)])?;
    let declarations = audit.modules.iter()
        .map(|(key, module)| (PathBuf::from(key), module.declared.clone())).collect();
    crate::security_provenance::verify_transformed_operations(&graph, &provenance, &declarations)?;
    if restricted {
        crate::security_provenance::verify_restricted_graph(&graph, &provenance)?;
        crate::security_effects::verify_effects(&graph, &provenance, &declarations)?;
    }
    let lock = crate::security_lock::SecurityLock::from_snapshot(&audit.modules, &audit.hashes, policy)
        .map_err(|message| vec![fail(message)])?;
    let digest = provenance.fingerprint().map_err(|message| vec![fail(message)])?;
    // Derive executable authority only from the validated lexical owner.
    let mut authority = crate::security_ir::RuntimeAuthority::default();
    for f in graph.order.iter().flat_map(|m| m.program.items.iter()).filter_map(|item|
        match item { Item::Fn(f) => Some(f), _ => None }) {
        for capability in [crate::capabilities::Capability::Clock, crate::capabilities::Capability::StdioWrite] {
            let request = crate::security_scopes::ScopedCapability::unrestricted(capability);
            if provenance.authorize(&f.name, &request, &declarations).is_ok() {
                authority.grant(&f.name, capability);
            }
        }
        if authority.allows(&f.name, crate::capabilities::Capability::StdioWrite) {
            let mut body = f.body.clone();
            crate::specialize::walk_block(&mut body, &mut |e| {
                use crate::ast::Expr;
                if let Expr::Call { func, args, .. } = e {
                    if let Expr::Ident { name, .. } = func.as_ref() {
                        if matches!(name.as_str(), "print_str" | "eprint_str") && args.len() == 1 {
                            if let Expr::String { value, parts, .. } = &args[0] {
                                if parts.is_empty() && value.len() <= 1024 * 1024 {
                                    authority.grant_output_literal(&f.name, name == "eprint_str", value.clone());
                                }
                            }
                        }
                    }
                }
            }, &mut |_| {});
        }
        // Only a reviewed literal pair can become a native creation wrapper.
        let mut body = f.body.clone();
        crate::specialize::walk_block(&mut body, &mut |e| {
            use crate::ast::Expr;
            let Expr::Call { func, args, .. } = e else { return };
            if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == "file_create") || args.len() != 2 { return; }
            let (Expr::String { value: path, parts: pp, .. }, Expr::String { value: data, parts: dp, .. }) = (&args[0], &args[1]) else { return };
            if !pp.is_empty() || !dp.is_empty() || path.len() >= 4096 || data.len() > 1048576 { return; }
            let Ok(request) = crate::security_scopes::ScopedCapability::path(crate::capabilities::Capability::FsWrite, path) else { return };
            if request.exact_file_path().as_deref() == Some(path.as_str())
                && provenance.authorize(&f.name, &request, &declarations).is_ok() {
                authority.grant_creation(&f.name, path.clone(), data.clone());
            }
        }, &mut |_| {});
        for request in crate::security_scan::function_requests(f).iter() {
            if request.capability() == crate::capabilities::Capability::NetListen
                && provenance.authorize(&f.name, request, &declarations).is_ok() {
                if let Some(address) = request.literal_socket_address() {
                    authority.grant_tcp_listen(&f.name, address);
                    if let Ok(origin) = provenance.origin(&f.name) {
                        authority.bind_tcp_owner(&f.name, &origin.module);
                    }
                }
            }
            if request.capability() == crate::capabilities::Capability::NetConnect
                && provenance.authorize(&f.name, request, &declarations).is_ok() {
                if let Some(address) = request.literal_socket_address() {
                    authority.grant_tcp_probe(&f.name, address);
                    if let Ok(origin) = provenance.origin(&f.name) {
                        authority.bind_tcp_owner(&f.name, &origin.module);
                    }
                }
            }
            if request.capability() == crate::capabilities::Capability::FsRead
                && provenance.authorize(&f.name, request, &declarations).is_ok() {
                if let Some(path) = request.exact_file_path() {
                    if path.len() < 4096 { authority.grant_file(&f.name, path); }
                }
            }
            if request.capability() == crate::capabilities::Capability::EnvRead
                && provenance.authorize(&f.name, request, &declarations).is_ok() {
                if let Some(name) = request.exact_environment_name() {
                    if name.len() <= 1024 {
                        authority.grant_environment(&f.name, name.to_owned());
                    }
                }
            }
            if request.capability() == crate::capabilities::Capability::FsMetadata
                && provenance.authorize(&f.name, request, &declarations).is_ok() {
                if let Some(path) = request.exact_file_path() {
                    authority.grant_metadata(&f.name, path);
                }
            }
        }
    }
    Ok((graph, lock, digest, authority))
}

#[derive(Default)]
struct SecurityGraphInput {
    modules: std::collections::BTreeMap<String, crate::security_graph::ScopedSecurityModule>,
    hashes: std::collections::BTreeMap<String, String>,
}

fn resolve_graph_impl(root: &Path, project_root: &Path, audit: Option<&mut SecurityGraphInput>)
    -> Result<(ModuleGraph, crate::security_provenance::Provenance), Vec<Diagnostic>>
{
    let restricted = audit.is_some();
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut order: Vec<LoadedModule> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    load_module_recursive(
        &root,
        project_root,
        &mut order,
        &mut visited,
        &mut stack,
        None,
        audit,
    )?;
    let mut graph = ModuleGraph {
        root: root.clone(),
        project_root: project_root.to_path_buf(),
        order,
    };
    let original_names: Vec<Vec<Option<String>>> = graph.order.iter().map(|module|
        module.program.items.iter().map(|item| match item {
            Item::Fn(f) => Some(f.name.clone()),
            _ => None,
        }).collect()
    ).collect();
    crate::qualify::qualify_module_graph(&mut graph)?;
    let mut provenance = crate::security_provenance::Provenance::default();
    for (module, names) in graph.order.iter().zip(original_names) {
        for (item, original) in module.program.items.iter().zip(names) {
            if let (Item::Fn(f), Some(original_symbol)) = (item, original) {
                let origin = crate::security_provenance::FunctionOrigin {
                    module: path_key(&module.path), original_symbol,
                };
                // Ordinary compilation retains its existing diagnostics. A
                // conflicting symbol must never have a usable provenance entry.
                provenance.register_observed(&f.name, origin);
            }
        }
    }
    prepare_graph_protocols(&mut graph, &mut provenance)?;
    resolve_graph_methods(&mut graph)?;
    monomorphize_graph(&mut graph, &mut provenance, restricted)?;
    resolve_graph_for(&mut graph)?;
    Ok((graph, provenance))
}

fn prepare_graph_protocols(graph: &mut ModuleGraph, provenance: &mut crate::security_provenance::Provenance) -> Result<(), Vec<Diagnostic>> {
    // Protocol names are not globally qualified in all compiler paths. Only
    // a unique definition in the graph can provide an unambiguous origin.
    let mut owners: HashMap<String, Option<PathBuf>> = HashMap::new();
    for module in &graph.order {
        for item in &module.program.items {
            if let Item::Protocol(p) = item {
                owners.entry(p.name.clone()).and_modify(|owner| *owner = None)
                    .or_insert_with(|| Some(path_key(&module.path)));
            }
        }
    }
    for i in 0..graph.order.len() {
        if !crate::protocols::has_protocols(&graph.order[i].program) {
            continue;
        }
        let env = type_env_for_module(&graph.order[i], graph)?;
        let mut program = graph.order[i].program.clone();
        let origins = crate::protocols::instantiate_provided_with_origins(&mut program, &env.protocols);
        crate::protocols::attach_local_impl_claims(&mut program);
        let module = LoadedModule {
            path: graph.order[i].path.clone(),
            has_methods: graph.order[i].has_methods,
            program,
        };
        let types = type_env_for_module(&module, graph)?;
        crate::protocols::check_program_protocols(&module.program, &types)?;
        for (protocol, method, generated) in origins {
            match owners.get(&protocol).and_then(|owner| owner.as_ref()) {
                Some(owner) => provenance.register_observed(&generated,
                    crate::security_provenance::FunctionOrigin {
                        module: owner.clone(), original_symbol: format!("{protocol}.{method}"),
                    }),
                None => provenance.invalidate(&generated),
            }
        }
        graph.order[i].program = module.program;
    }
    Ok(())
}

/// `specialize::monomorphize` per module, in dependency order. A module specializes its own
/// generics and those of other modules that it calls: it calls the copy the defining module
/// already made, or makes its own (SPEC «Genéricos»). The originals nobody calls any more go at
/// the end.
fn monomorphize_graph(graph: &mut ModuleGraph, provenance: &mut crate::security_provenance::Provenance, restricted: bool) -> Result<(), Vec<Diagnostic>> {
    let mut ctx = crate::specialize::MonoCtx::default();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Fn(f) = item {
                ctx.taken.insert(f.name.clone());
            }
        }
    }
    let mut existing: HashMap<(String, Vec<String>), String> = HashMap::new();
    for i in 0..graph.order.len() {
        let mut externals = HashMap::new();
        for (j, m) in graph.order.iter().enumerate() {
            if j == i {
                continue;
            }
            for item in &m.program.items {
                if let Item::Fn(f) = item {
                    if !crate::specialize::type_params_of(f).is_empty() {
                        externals.insert(f.name.clone(), f.clone());
                    }
                }
            }
        }
        ctx.externals = externals;
        ctx.existing = existing.clone();
        let mut prog = graph.order[i].program.clone();
        let path = graph.order[i].path.clone();
        let has_methods = graph.order[i].has_methods;
        let g: &ModuleGraph = graph;
        let made = crate::specialize::monomorphize(&mut prog, &mut ctx, &|p: &Program| {
            let m = LoadedModule { path: path.clone(), program: p.clone(), has_methods };
            type_env_for_module(&m, g).ok()
        })?;
        let current = LoadedModule { path: path.clone(), program: prog.clone(), has_methods };
        let env = type_env_for_module(&current, graph)?;
        crate::methods::resolve_methods(&mut prog, &env);
        let lambda_origins = crate::specialize::specialize_lambdas_graph(&mut prog, &|p: &Program| {
            let m = LoadedModule { path: path.clone(), program: p.clone(), has_methods };
            type_env_for_module(&m, g).ok()
        }, restricted)?;
        for (original, generated) in ctx.security_derivations.drain(..) {
            provenance.derive_observed(&original, &generated);
        }
        for (contributors, generated) in lambda_origins {
            provenance.derive_composite(&contributors, &generated);
        }
        existing.extend(made);
        graph.order[i].program = prog;
    }
    for module in &mut graph.order {
        module.program.items.retain(|item| !matches!(item, Item::Fn(f) if f.params.iter().any(|p| matches!(p.ty, crate::ast::Type::Fn { .. }))));
    }
    {
        let mut progs: Vec<&mut Program> = graph.order.iter_mut().map(|m| &mut m.program).collect();
        crate::specialize::sweep_generics(&mut progs);
    }
    monomorphize_graph_structs(graph)
}

/// The same for generic structs, once the functions are concrete: a module instantiates its own
/// generic structs and those of other modules that it names, reusing the instance the defining
/// module made.
fn monomorphize_graph_structs(graph: &mut ModuleGraph) -> Result<(), Vec<Diagnostic>> {
    crate::specialize::reset_instances();
    let mut ctx = crate::specialize::StructCtx::default();
    for m in &graph.order {
        for item in &m.program.items {
            match item {
                Item::Struct(s) => {
                    ctx.taken.insert(s.name.clone());
                }
                Item::Enum(e) => {
                    ctx.taken.insert(e.name.clone());
                }
                _ => {}
            }
        }
    }
    let mut existing: HashMap<(String, Vec<String>), String> = HashMap::new();
    for i in 0..graph.order.len() {
        let mut externals = HashMap::new();
        for (j, m) in graph.order.iter().enumerate() {
            if j == i {
                continue;
            }
            for item in &m.program.items {
                if let Item::Struct(s) = item {
                    if !s.type_params.is_empty() {
                        externals.insert(s.name.clone(), s.clone());
                    }
                }
            }
        }
        ctx.externals = externals;
        ctx.existing = existing.clone();
        let mut prog = graph.order[i].program.clone();
        let path = graph.order[i].path.clone();
        let has_methods = graph.order[i].has_methods;
        let g: &ModuleGraph = graph;
        let made = crate::specialize::monomorphize_structs(&mut prog, &mut ctx, &|p: &Program| {
            let m = LoadedModule { path: path.clone(), program: p.clone(), has_methods };
            type_env_for_module(&m, g).ok()
        })?;
        existing.extend(made);
        graph.order[i].program = prog;
    }
    let mut progs: Vec<&mut Program> = graph.order.iter_mut().map(|m| &mut m.program).collect();
    crate::specialize::sweep_generic_structs(&mut progs);
    Ok(())
}

/// `for x in xs` by the type of `xs` (`for_loops::resolve_by_value`), once each module has its
/// final types.
fn resolve_graph_for(graph: &mut ModuleGraph) -> Result<(), Vec<Diagnostic>> {
    for i in 0..graph.order.len() {
        let env = type_env_for_module(&graph.order[i], graph)?;
        let mut prog = graph.order[i].program.clone();
        crate::for_loops::resolve_by_value(&mut prog, &env);
        graph.order[i].program = prog;
    }
    Ok(())
}

/// Rewrite `p.m(args)` to `T__m(p, args)` (or to the builtin, for `xs.push(v)`)
/// in every module once the graph is qualified. Only when some module defines
/// a method (definitions were already desugared at load time, which is why that
/// flag is recorded by the loader) or calls something of the form `x.m(…)`.
fn resolve_graph_methods(graph: &mut ModuleGraph) -> Result<(), Vec<Diagnostic>> {
    if !graph
        .order
        .iter()
        .any(|m| m.has_methods || crate::methods::has_field_calls(&m.program))
    {
        return Ok(());
    }
    for i in 0..graph.order.len() {
        let env = type_env_for_module(&graph.order[i], graph)?;
        let mut prog = graph.order[i].program.clone();
        crate::methods::resolve_methods(&mut prog, &env);
        graph.order[i].program = prog;
    }
    Ok(())
}

fn load_module_recursive(
    path: &Path,
    project_root: &Path,
    order: &mut Vec<LoadedModule>,
    visited: &mut HashSet<PathBuf>,
    stack: &mut Vec<PathBuf>,
    cycle_span: Option<Span>,
    mut audit: Option<&mut SecurityGraphInput>,
) -> Result<(), Vec<Diagnostic>> {
    let key = path_key(path);
    if stack.iter().any(|p| path_key(p) == key) {
        return Err(vec![Diagnostic::new(
            ErrorCode::EType,
            "import cycle",
            cycle_span.unwrap_or_default(),
        )]);
    }
    if visited.contains(&key) {
        return Ok(());
    }
    let protected = crate::security_policy::discover_project(project_root, Some(path))
        .map_err(|message| vec![Diagnostic::new(ErrorCode::EEffect, message, cycle_span.unwrap_or_default())])?;
    if let Some(protected) = protected {
        if audit.is_none() {
            return Err(vec![Diagnostic::new(ErrorCode::EEffect,
                format!("{}: protected module cannot be loaded by unreviewed compilation", path.display()),
                cycle_span.unwrap_or_default())]);
        }
        // A reviewed graph must not silently replace another project's policy.
        // Independent protected projects need an explicit composition model.
        let root = fs::canonicalize(project_root).map_err(|e| vec![Diagnostic::new(
            ErrorCode::EEffect, e.to_string(), cycle_span.unwrap_or_default())])?;
        if root != protected {
            return Err(vec![Diagnostic::new(ErrorCode::EEffect,
                format!("{}: protected module belongs to another security project", path.display()),
                cycle_span.unwrap_or_default())]);
        }
    }
    stack.push(path.to_path_buf());
    let src = fs::read_to_string(path).map_err(|e| {
        vec![Diagnostic::new(
            ErrorCode::EInternal,
            e.to_string(),
            Default::default(),
        )]
    })?;
    if let Some(state) = audit.as_deref_mut() {
        use sha2::{Digest, Sha256};
        let identity = key.to_str().ok_or_else(|| vec![Diagnostic::new(
            ErrorCode::EEffect, "non-UTF-8 module identity", Default::default())])?;
        state.hashes.insert(identity.to_owned(), hex::encode(Sha256::digest(src.as_bytes())));
    }
    let (src, requirements, reviewed_source) = if audit.is_some() {
        let (requirements, body) = crate::security_requirements::audit_source(&src)
            .map_err(|mut d| { d.message = format!("{}: {}", path.display(), d.message); vec![d] })?;
        let original = crate::parser::parse_source_module(&src).map_err(|d| vec![d])?;
        let used = crate::security_scan::source_requests(&original.program);
        let missing = used.missing_from(&requirements.scoped);
        if !missing.is_empty() {
            return Err(vec![Diagnostic::new(ErrorCode::EEffect,
                format!("{}: undeclared source operations: {}", path.display(),
                    missing.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")),
                Default::default())]);
        }
        (body, Some(requirements), Some(original))
    } else { (src, None, None) };
    let src = crate::reflect::with_reflect(&src).map_err(|d| vec![d])?;
    let mut program = parse(&crate::interp::with_prelude_enums(&src)).map_err(|d| vec![d])?;
    crate::interp::expand_interpolation(&mut program);
    crate::inline_for::unroll_inline_for(&mut program)?;
    crate::for_loops::desugar_for(&mut program)?;
    crate::loops::desugar_break(&mut program)?;
    crate::threads::desugar_thread_spawn(&mut program)?;
    crate::protocols::desugar_drop_calls(&mut program);
    let has_methods = crate::methods::has_methods(&program);
    crate::methods::desugar_method_defs(&mut program)?;

    let mut security_imports = Vec::new();
    for item in &program.items {
        let Item::Import(imp) = item else {
            continue;
        };
        let Some(dep_path) =
            resolve_import_path_with_manifest(&imp.path, path, project_root)
        else {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("import not found: {}", imp.path),
                imp.span,
            )]);
        };
        if audit.is_some() {
            let dep_key = path_key(&dep_path);
            security_imports.push(dep_key.to_str().ok_or_else(|| vec![Diagnostic::new(
                ErrorCode::EEffect, "non-UTF-8 import identity", imp.span)])?.to_owned());
        }
        load_module_recursive(
            &dep_path,
            project_root,
            order,
            visited,
            stack,
            Some(imp.span),
            audit.as_deref_mut(),
        )?;
        if let (Some(state), Some(req), Some(source)) = (audit.as_deref(), requirements.as_ref(), reviewed_source.as_ref()) {
            let child = path_key(&dep_path);
            let child = child.to_str().ok_or_else(|| vec![Diagnostic::new(ErrorCode::EEffect,
                "non-UTF-8 import identity", imp.span)])?;
            let parent = key.to_str().ok_or_else(|| vec![Diagnostic::new(ErrorCode::EEffect,
                "non-UTF-8 module identity", imp.span)])?;
            let declared = &state.modules.get(child).ok_or_else(|| vec![Diagnostic::new(ErrorCode::EEffect,
                "import missing from reviewed graph", imp.span)])?.declared;
            let mut found = false;
            for original in source.program.items.iter().filter_map(|item| match item {
                Item::Import(original) if original.path == imp.path && original.alias == imp.alias => Some(original),
                _ => None,
            }) {
                found = true;
                let allowance = crate::security_requirements::import_grant(source, original).map_err(|d| vec![d])?;
                crate::security_graph::verify_import_allowance(parent, child, &req.scoped, declared, &allowance)
                    .map_err(|message| vec![Diagnostic::new(ErrorCode::EEffect, message, original.span)])?;
            }
            // Generated imports cannot acquire authority from the parent.
            if !found {
                crate::security_graph::verify_import_allowance(parent, child, &req.scoped, declared,
                    &crate::security_scopes::ScopedSet::default())
                    .map_err(|message| vec![Diagnostic::new(ErrorCode::EEffect, message, imp.span)])?;
            }
        }
    }

    if let (Some(audit), Some(requirements)) = (audit, requirements) {
        let name = key.to_str().ok_or_else(|| vec![Diagnostic::new(
            ErrorCode::EEffect, "non-UTF-8 module identity", Default::default())])?.to_owned();
        audit.modules.insert(name, crate::security_graph::ScopedSecurityModule {
            declared: requirements.scoped, imports: security_imports,
        });
    }
    stack.pop();
    visited.insert(key);
    order.push(LoadedModule {
        path: path.to_path_buf(),
        program,
        has_methods,
    });
    Ok(())
}

pub fn exports_for_module(module: &LoadedModule) -> ModuleExports {
    let mut out = ModuleExports::default();
    for item in &module.program.items {
        match item {
            Item::Struct(s) => {
                out.structs.insert(s.name.clone(), s.clone());
            }
            Item::Enum(e) => {
                out.enums.insert(e.name.clone(), e.clone());
            }
            Item::Fn(f) => {
                out.fns.insert(f.name.clone(), f.signature());
            }
            Item::Frame(f) => {
                out.frames.insert(f.name.clone(), f.clone());
                out.structs
                    .insert(f.name.clone(), crate::infer::frame_as_struct(f));
            }
            Item::Protocol(p) => {
                out.protocols.insert(p.name.clone(), p.clone());
            }
            Item::Const(_) | Item::Import(_) | Item::Impl(_) => {}
        }
    }
    out
}

fn merge_exports(
    into: &mut ModuleExports,
    from: &ModuleExports,
    at: Span,
) -> Result<(), Vec<Diagnostic>> {
    for (name, f) in &from.frames {
        if into.frames.contains_key(name)
            || into.structs.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.consts.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.frames.insert(name.clone(), f.clone());
    }
    for (name, s) in &from.structs {
        if into.structs.contains_key(name)
            || into.frames.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.consts.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.structs.insert(name.clone(), s.clone());
    }
    for (name, e) in &from.enums {
        // The type table's `Option`/`Result`: every copy is the same type.
        if crate::interp::is_table_enum(e)
            && into.enums.get(name).is_some_and(crate::interp::is_table_enum)
        {
            continue;
        }
        if into.structs.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.consts.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.enums.insert(name.clone(), e.clone());
    }
    for (name, f) in &from.fns {
        if into.structs.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.consts.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.fns.insert(name.clone(), f.clone());
    }
    for (name, p) in &from.protocols {
        if into.protocols.contains_key(name)
            || into.structs.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.consts.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.protocols.insert(name.clone(), p.clone());
    }
    for (name, v) in &from.consts {
        if into.consts.contains_key(name)
            || into.structs.contains_key(name)
            || into.enums.contains_key(name)
            || into.fns.contains_key(name)
            || into.frames.contains_key(name)
            || into.protocols.contains_key(name)
        {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{name}` defined in more than one imported module"),
                at,
            )]);
        }
        into.consts.insert(name.clone(), v.clone());
    }
    Ok(())
}

/// Transitive dependencies reachable without `import … as` (flattened into the type env).
pub(crate) fn flat_transitive_import_modules<'a>(
    module: &'a LoadedModule,
    graph: &'a ModuleGraph,
) -> Result<Vec<&'a LoadedModule>, Vec<Diagnostic>> {
    let mut out: Vec<&LoadedModule> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    walk_flat_imports(module, graph, &mut visited, &mut out)?;
    Ok(out)
}

fn walk_flat_imports<'a>(
    module: &'a LoadedModule,
    graph: &'a ModuleGraph,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<&'a LoadedModule>,
) -> Result<(), Vec<Diagnostic>> {
    for item in &module.program.items {
        let Item::Import(imp) = item else {
            continue;
        };
        if imp.alias.is_some() {
            continue;
        }
        let Some(dep_path) = resolve_import_path_with_manifest(
            &imp.path,
            &module.path,
            &graph.project_root,
        ) else {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("import not found: {}", imp.path),
                imp.span,
            )]);
        };
        let key = path_key(&dep_path);
        if !visited.insert(key.clone()) {
            continue;
        }
        let Some(dep) = graph
            .order
            .iter()
            .find(|m| path_key(&m.path) == key)
        else {
            continue;
        };
        walk_flat_imports(dep, graph, visited, out)?;
        out.push(dep);
    }
    Ok(())
}

fn transitive_import_modules<'a>(
    module: &'a LoadedModule,
    graph: &'a ModuleGraph,
) -> Result<Vec<&'a LoadedModule>, Vec<Diagnostic>> {
    let mut out: Vec<&LoadedModule> = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    walk_all_imports(module, graph, &mut visited, &mut out)?;
    Ok(out)
}

fn walk_all_imports<'a>(
    module: &'a LoadedModule,
    graph: &'a ModuleGraph,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<&'a LoadedModule>,
) -> Result<(), Vec<Diagnostic>> {
    for item in &module.program.items {
        let Item::Import(imp) = item else {
            continue;
        };
        let Some(dep_path) = resolve_import_path_with_manifest(
            &imp.path,
            &module.path,
            &graph.project_root,
        ) else {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("import not found: {}", imp.path),
                imp.span,
            )]);
        };
        let key = path_key(&dep_path);
        if !visited.insert(key.clone()) {
            continue;
        }
        let Some(dep) = graph
            .order
            .iter()
            .find(|m| path_key(&m.path) == key)
        else {
            continue;
        };
        walk_all_imports(dep, graph, visited, out)?;
        out.push(dep);
    }
    Ok(())
}

/// Build typing environment: transitive imports, then this module's items.
pub fn type_env_for_module(
    module: &LoadedModule,
    graph: &ModuleGraph,
) -> Result<crate::infer::TypeEnv, Vec<Diagnostic>> {
    let own_consts = own_consts_by_module(graph)?;
    let mut imports = ModuleExports::default();
    for dep in flat_transitive_import_modules(module, graph)? {
        let mut exp = exports_for_module(dep);
        if let Some(cs) = own_consts.get(&path_key(&dep.path)) {
            exp.consts = cs.clone();
        }
        let span = module
            .program
            .items
            .iter()
            .find_map(|i| {
                if let Item::Import(imp) = i {
                    let p = resolve_import_path_with_manifest(
                        &imp.path,
                        &module.path,
                        &graph.project_root,
                    )?;
                    if path_key(&p) == path_key(&dep.path) {
                        Some(imp.span)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .unwrap_or_default();
        merge_exports(&mut imports, &exp, span)?;
    }

    let mut env = crate::infer::TypeEnv::default();
    env.structs = imports.structs.clone();
    env.enums = imports.enums.clone();
    env.frames = imports.frames.clone();
    env.protocols = imports.protocols.clone();
    env.consts = imports.consts.clone();
    for f in imports.fns.values() {
        crate::infer::register_fn(&mut env, f);
    }
    // Functions reached through an aliased import (`alias.f()`, rewritten to a
    // plain call by `qualify`) are not flat exports but still have a signature.
    for dep in &graph.order {
        if path_key(&dep.path) == path_key(&module.path) {
            continue;
        }
        for item in &dep.program.items {
            if let Item::Fn(f) = item {
                if !env.fns.contains_key(&f.name) {
                    crate::infer::register_fn(&mut env, f);
                    // The types in its signature come with it (`one.pick1()` is a `Color`),
                    // but the module's other types stay out of this module's scope.
                    register_signature_types(&mut env, f, &dep.program.items);
                }
            }
        }
    }
    // `import … as alias` does not flatten, but `alias.NOMBRE` was rewritten to the
    // link name, so that constant's value has to be visible under that name.
    for item in &module.program.items {
        let Item::Import(imp) = item else { continue };
        if imp.alias.is_none() {
            continue;
        }
        let Some(dep_path) = resolve_import_path_with_manifest(
            &imp.path,
            &module.path,
            &graph.project_root,
        ) else {
            continue;
        };
        let Some(cs) = own_consts.get(&path_key(&dep_path)) else {
            continue;
        };
        for (n, v) in cs {
            env.consts.entry(n.clone()).or_insert_with(|| v.clone());
        }
    }
    for item in &module.program.items {
        match item {
            Item::Struct(s) => {
                if env.structs.contains_key(&s.name)
                    || env.enums.contains_key(&s.name)
                    || env.fns.contains_key(&s.name)
                    || env.frames.contains_key(&s.name)
                    || env.consts.contains_key(&s.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined in an imported module", s.name),
                        s.span,
                    )]);
                }
                env.structs.insert(s.name.clone(), s.clone());
            }
            Item::Frame(f) => {
                if env.structs.contains_key(&f.name)
                    || env.enums.contains_key(&f.name)
                    || env.fns.contains_key(&f.name)
                    || env.frames.contains_key(&f.name)
                    || env.consts.contains_key(&f.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined in an imported module", f.name),
                        f.span,
                    )]);
                }
                env.frames.insert(f.name.clone(), f.clone());
                env.structs
                    .insert(f.name.clone(), crate::infer::frame_as_struct(f));
            }
            Item::Enum(e) => {
                if env.structs.contains_key(&e.name)
                    || env.enums.contains_key(&e.name)
                    || env.fns.contains_key(&e.name)
                    || env.consts.contains_key(&e.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined in an imported module", e.name),
                        e.span,
                    )]);
                }
                env.enums.insert(e.name.clone(), e.clone());
            }
            Item::Fn(f) => {
                if env.structs.contains_key(&f.name)
                    || env.enums.contains_key(&f.name)
                    || env.fns.contains_key(&f.name)
                    || env.consts.contains_key(&f.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined in an imported module", f.name),
                        f.span,
                    )]);
                }
                crate::infer::register_fn(&mut env, f);
            }
            Item::Protocol(p) => {
                if env.protocols.contains_key(&p.name)
                    || env.structs.contains_key(&p.name)
                    || env.enums.contains_key(&p.name)
                    || env.fns.contains_key(&p.name)
                    || env.consts.contains_key(&p.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined in an imported module", p.name),
                        p.span,
                    )]);
                }
                env.protocols.insert(p.name.clone(), p.clone());
            }
            Item::Const(c) => {
                if env.structs.contains_key(&c.name)
                    || env.enums.contains_key(&c.name)
                    || env.fns.contains_key(&c.name)
                    || env.frames.contains_key(&c.name)
                    || env.protocols.contains_key(&c.name)
                    || env.consts.contains_key(&c.name)
                {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{}` already defined", c.name),
                        c.span,
                    )]);
                }
            }
            Item::Import(_) | Item::Impl(_) => {}
        }
    }
    for item in &module.program.items {
        let Item::Const(c) = item else { continue };
        if local_item_named(&module.program, &c.name, c.span).is_some() {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("name `{}` already defined", c.name),
                c.span,
            )]);
        }
    }
    for dep in flat_transitive_import_modules(module, graph)? {
        apply_foreign_impls(&mut env, &dep.program);
    }
    apply_foreign_impls(&mut env, &module.program);
    let own = crate::consteval::eval_consts(&module.program, &env.consts)?;
    env.consts.extend(own);
    Ok(env)
}

fn apply_foreign_impls(env: &mut crate::infer::TypeEnv, program: &Program) {
    for item in &program.items {
        let Item::Impl(imp) = item else { continue };
        let crate::ast::Type::Named { name, args, .. } = &imp.target else { continue };
        if !args.is_empty() { continue; }
        let local = program.items.iter().any(|item| match item {
            Item::Struct(s) => s.name == *name,
            Item::Enum(e) => e.name == *name,
            _ => false,
        });
        if local { continue; }
        let claims = if let Some(s) = env.structs.get_mut(name) {
            &mut s.protocols
        } else if let Some(e) = env.enums.get_mut(name) {
            &mut e.protocols
        } else {
            continue;
        };
        for claim in &imp.protocols {
            if !claims.iter().any(|existing| existing.name == claim.name) {
                claims.push(claim.clone());
            }
        }
    }
}

/// Another item of `prog` (not this constant) already uses `name`.
fn local_item_named(prog: &Program, name: &str, self_span: Span) -> Option<Span> {
    for item in &prog.items {
        let (n, span) = match item {
            Item::Fn(f) => (f.name.as_str(), f.span),
            Item::Struct(s) => (s.name.as_str(), s.span),
            Item::Enum(e) => (e.name.as_str(), e.span),
            Item::Frame(f) => (f.name.as_str(), f.span),
            Item::Protocol(p) => (p.name.as_str(), p.span),
            Item::Const(c) if c.span != self_span => (c.name.as_str(), c.span),
            _ => continue,
        };
        if n == name {
            return Some(span);
        }
    }
    None
}

/// Each module's own constants, dependencies first. The key is `path_key`.
fn own_consts_by_module(
    graph: &ModuleGraph,
) -> Result<HashMap<PathBuf, HashMap<String, ConstValue>>, Vec<Diagnostic>> {
    let mut cache: HashMap<PathBuf, HashMap<String, ConstValue>> = HashMap::new();
    for m in &graph.order {
        let mut visible: HashMap<String, ConstValue> = HashMap::new();
        for dep in flat_transitive_import_modules(m, graph)? {
            let Some(cs) = cache.get(&path_key(&dep.path)) else {
                continue;
            };
            for (n, v) in cs {
                if visible.contains_key(n) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("name `{n}` defined in more than one imported module"),
                        Span::default(),
                    )]);
                }
                visible.insert(n.clone(), v.clone());
            }
        }
        for item in &m.program.items {
            let Item::Import(imp) = item else { continue };
            if imp.alias.is_none() {
                continue;
            }
            let Some(dep_path) = resolve_import_path_with_manifest(
                &imp.path,
                &m.path,
                &graph.project_root,
            ) else {
                continue;
            };
            let Some(cs) = cache.get(&path_key(&dep_path)) else {
                continue;
            };
            for (n, v) in cs {
                visible.entry(n.clone()).or_insert_with(|| v.clone());
            }
        }
        let own = crate::consteval::eval_consts(&m.program, &visible)?;
        cache.insert(path_key(&m.path), own);
    }
    Ok(cache)
}

/// Callable user function names visible when lowering `module` (imports + local).
pub fn callable_fn_names(module: &LoadedModule, graph: &ModuleGraph) -> HashMap<String, ()> {
    let mut names = HashMap::new();
    if let Ok(deps) = transitive_import_modules(module, graph) {
        for m in deps {
            for item in &m.program.items {
                if let Item::Fn(f) = item {
                    names.insert(f.name.clone(), ());
                }
            }
        }
    }
    for item in &module.program.items {
        if let Item::Fn(f) = item {
            names.insert(f.name.clone(), ());
        }
    }
    names
}

pub fn infer_module(
    module: &LoadedModule,
    graph: &ModuleGraph,
    target: crate::target::Target,
) -> DiagResult<crate::infer::InferOutput> {
    let mut env = type_env_for_module(module, graph)?;
    env.target = target;
    let out = crate::infer::infer_program_with_env(&module.program, &env)?;
    crate::for_loops::unresolved(&env)?;
    Ok(out)
}

/// Parameter types of every fn of the graph, by final name (the borrow checker reads them to
/// know what a call across modules does with each argument).
pub fn graph_sigs(graph: &ModuleGraph) -> HashMap<String, Vec<crate::ast::Type>> {
    let mut sigs = HashMap::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Fn(f) = item {
                sigs.insert(f.name.clone(), f.params.iter().map(|p| p.ty.clone()).collect());
            }
        }
    }
    sigs
}

pub fn graph_structs(graph: &ModuleGraph) -> Vec<crate::ast::StructDef> {
    let mut out = Vec::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Struct(s) = item {
                out.push(s.clone());
            }
        }
    }
    out
}

pub fn graph_enums(graph: &ModuleGraph) -> Vec<crate::ast::EnumDef> {
    let mut out = Vec::new();
    for m in &graph.order {
        for item in &m.program.items {
            if let Item::Enum(e) = item {
                out.push(e.clone());
            }
        }
    }
    out
}

pub fn check_module_semantics(
    module: &LoadedModule,
    graph: &ModuleGraph,
    target: crate::target::Target,
) -> DiagResult<()> {
    let out = infer_module(module, graph, target)?;
    check_module_semantics_with_infer(module, graph, &out)
}

/// The checks of `check_module_semantics` with the types the module was inferred with before the
/// move desugaring (`drops::desugar_moves`): re-inferring the desugared body would lose the type
/// of the span an `enum_take` call reuses.
pub fn check_module_semantics_with_infer(
    module: &LoadedModule,
    graph: &ModuleGraph,
    out: &crate::infer::InferOutput,
) -> DiagResult<()> {
    let programs: Vec<&Program> = graph.order.iter().map(|m| &m.program).collect();
    let strings = crate::string_expr::StringEnv::from_program(&module.program).with_infer(out);
    crate::attrs::check_layout_structs(&module.program)?;
    crate::attrs::check_stack_lets(&module.program, &strings)?;
    crate::attrs::check_no_heap_fns(&module.program, &strings)?;
    crate::attrs::check_arena_fns(&module.program)?;
    crate::effects::check_effects_with_graph(&module.program, out, &programs)?;
    crate::borrowck::set_extern_sigs(graph_sigs(graph));
    crate::borrowck::set_extern_enums(graph_enums(graph));
    crate::borrowck::set_extern_structs(graph_structs(graph));
    crate::borrowck::check_borrows(&module.program, out)?;
    crate::device::check_devices(&module.program)?;
    Ok(())
}

/// Adds to `env` the struct and enum types named in the signature of `f` that `items` define.
fn register_signature_types(env: &mut crate::infer::TypeEnv, f: &crate::ast::FnDef, items: &[Item]) {
    let mut names: Vec<String> = f.params.iter().filter_map(|p| named_type(&p.ty)).collect();
    names.extend(named_type(&f.ret));
    for name in names {
        for item in items {
            match item {
                Item::Struct(s) if s.name == name && !env.structs.contains_key(&name) => {
                    env.structs.insert(name.clone(), s.clone());
                }
                Item::Enum(e) if e.name == name && !env.opaque_enums.contains_key(&name) => {
                    env.opaque_enums.insert(name.clone(), e.clone());
                }
                _ => {}
            }
        }
    }
}

fn named_type(ty: &crate::ast::Type) -> Option<String> {
    match ty {
        crate::ast::Type::Named { name, .. } => Some(name.clone()),
        _ => None,
    }
}
