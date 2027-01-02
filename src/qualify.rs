use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::ast::*;
use crate::diag::{Diagnostic, ErrorCode};
use crate::modules::{path_key, resolve_import_path_with_manifest, LoadedModule, ModuleGraph};
use crate::span::Span;

/// Last path segment (without `.sal`) used as an implicit qualifier for `import path`.
pub fn implicit_qualifier(import_path: &str) -> Option<String> {
    let base = import_path.strip_suffix(".sal").unwrap_or(import_path);
    let seg = base.rsplit('/').next().unwrap_or(base);
    let seg = seg.rsplit('.').next().unwrap_or(seg);
    if seg.is_empty() || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    if seg.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(seg.to_string())
}

pub fn qualify_module_graph(graph: &mut ModuleGraph) -> Result<(), Vec<Diagnostic>> {
    if !needs_qualify(graph) {
        return Ok(());
    }

    let clashes = compute_clashing_names(graph);
    let variant_clashes = compute_clashing_variant_names(graph);
    let modids = module_modids(graph);
    let export_links = build_export_links(graph, &clashes, &modids);
    let variant_links = build_variant_links(graph, &variant_clashes, &modids);

    for m in &graph.order {
        check_flat_import_export_clashes(m, graph)?;
    }

    let scopes = call_scopes(graph, &export_links);
    // Compute against the original graph, before any definition is renamed.
    let protocol_links = graph.order.iter().map(|m| visible_protocol_links(m, graph, &export_links))
        .collect::<Result<Vec<_>, _>>()?;
    let known_protocols: HashSet<String> = graph.order.iter().flat_map(|m| m.program.items.iter())
        .filter_map(|i| match i { Item::Protocol(p) => Some(p.name.clone()), _ => None }).collect();
    let mut type_links = graph.order.iter().map(|m| visible_type_links(m, graph, &export_links))
        .collect::<Result<Vec<_>, _>>()?;
    // Qualified protocol names are also legal in type positions, e.g. P[T].
    for (types, protocols) in type_links.iter_mut().zip(&protocol_links) {
        for (name, link) in protocols {
            types.entry(name.clone()).or_insert_with(|| link.clone());
        }
    }
    let known_types: HashSet<String> = graph.order.iter()
        .flat_map(|m| export_type_names(&m.program)).collect();
    let n = graph.order.len();
    for i in 0..n {
        let qualifiers = module_qualifiers(&graph.order[i], graph)?;
        let path = graph.order[i].path.clone();
        let scope = &scopes[i];
        check_protocol_reference_scope(&graph.order[i].program, &protocol_links[i], &known_protocols)?;
        check_type_reference_scope(&graph.order[i].program, &type_links[i], &known_types)?;
        rename_visible_protocol_refs(&mut graph.order[i].program, &protocol_links[i]);
        rename_visible_type_refs(&mut graph.order[i].program, &type_links[i]);
        qualify_program(
            &mut graph.order[i].program,
            &qualifiers,
            &export_links,
            &variant_links,
            scope,
        )?;
        rename_clashing_defs(&mut graph.order[i].program, &clashes, &modids, &path);
    }
    Ok(())
}

fn needs_qualify(graph: &ModuleGraph) -> bool {
    // Any import: the bare calls must be checked against what each module can see.
    if graph.order.iter().any(|m| m.program.items.iter().any(|i| matches!(i, Item::Import(_)))) {
        return true;
    }
    !compute_clashing_names(graph).is_empty()
}

/// The builtins a program or the compiler calls by name. `is_internal_name` in
/// `selfhost/ast/internal_names.sal` has the same text (`internal_names_match_the_selfhost`).
const INTERNAL_NAMES: &str = " \
    any_free argc argmax argv attention bytes_clone bytes_copy bytes_fill bytes_fill_u32 \
    bytes_free bytes_get_i64 bytes_get_u16 bytes_get_u32 bytes_get_u8 bytes_leak bytes_len \
    bytes_new bytes_ptr bytes_set_i64 bytes_set_u16 bytes_set_u32 bytes_set_u8 bytes_to_str \
    bytes_view bytes_view_mem chan_close chan_free chan_new chan_recv chan_send char_to_str \
    clang clang_obj clone_copy copy_file copy_self dict_at dict_at_mut dict_borrow_raw \
    dict_borrow_slot dict_clear dict_clear_entries dict_clone dict_contains_key dict_free \
    dict_free_values dict_get dict_get_or dict_has dict_index dict_iter_end dict_iter_key \
    dict_iter_next dict_iter_value dict_keys dict_last_key dict_len dict_nested_at \
    dict_nested_index dict_nested_put dict_new dict_pop dict_pop_or dict_put dict_remove \
    dict_setdefault dict_update dict_values enum_box_id enum_copy enum_free enum_free_shell \
    enum_owns enum_set enum_take eprint_str exec_capture exec_compile f64_bits_to_str float_abs \
    float_ceil float_cos float_exp float_floor float_log float_pow float_sin float_sqrt \
    float_tan float_to_int free gated_copy_self gated_exec_compile gated_print_str getenv \
    image_new index int_to_float int_to_str ir_text lex_src link_objs list_box_id list_clone \
    list_free list_free_shell list_free_strings list_get list_get_mut list_len list_new \
    list_new_owned list_option_get_mut list_option_get_ref list_pop list_pop_drop list_push \
    list_push_share list_reverse list_set load map map_free map_free_owned map_get map_new \
    map_put matmul mkdir_p mutex_enter mutex_free mutex_leave mutex_new now_ns panic \
    path_readable place_launches print print_str qmatmul read_file realpath reduce regex_valid \
    relu reshape rms_norm rope select_str sem_acquire sem_free sem_new sem_release \
    sem_try_acquire silu softmax str_append str_append_n str_as_int str_bytes str_bytes_copy \
    str_char str_concat str_concat_n str_contains str_eq str_from_int str_hash str_index_from \
    str_index_of str_into_raw str_len str_share str_skip str_slice str_to_f64_bits strdup \
    struct_clone struct_free struct_free_box symbol_from symbol_name syscall tensor_append \
    tensor_free thread_free thread_join thread_spawn tmp_path transpose vec_free vec_get vec_len \
    vec_new vec_push vec_set where write_file write_png ";

/// The name of a builtin, or of a runtime symbol (`sal_…`): the compiler itself writes calls to
/// it (a method `xs.len()`, a release) after this pass. A fn called so gets a link name of its
/// own, as a clash between modules does.
fn is_internal_name(name: &str) -> bool {
    name.starts_with("sal_") || INTERNAL_NAMES.contains(&format!(" {name} "))
}

/// The prelude declares the builtins under their own names: those declarations are the builtins.
/// `key` is the canonical path: a module may import it as `../prelude.sal`.
fn is_prelude(key: &Path) -> bool {
    key.ends_with("std/prelude.sal")
}

/// A fn of `module` that takes the place of a builtin for the modules that see it.
fn is_internal_fn(f: &FnDef, module: &LoadedModule) -> bool {
    !f.is_extern() && is_internal_name(&f.name) && !is_prelude(&path_key(&module.path))
}

/// The call a rewrite before this pass writes (`for`, `parallel`, `Thread.spawn`): it is the
/// builtin's whatever the module defines. The rewrites name their locals `__for…` and `__par…`.
fn is_rewrite_call(name: &str, args: &[Expr]) -> bool {
    match (name, args.first()) {
        ("list_len" | "list_get", Some(Expr::Ident { name, .. })) => name.starts_with("__for"),
        ("thread_join", Some(Expr::Ident { name, .. })) => name.starts_with("__par"),
        ("thread_spawn", Some(Expr::Call { .. })) => args.len() == 1,
        _ => false,
    }
}

fn compute_clashing_names(graph: &ModuleGraph) -> HashSet<String> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    // The type table's `Option`/`Result` are one type however many modules carry a copy.
    let mut table_counted: HashSet<String> = HashSet::new();
    for module in &graph.order {
        let table = table_enum_names(&module.program);
        for name in export_item_names(&module.program) {
            if table.contains(&name) && !table_counted.insert(name.clone()) {
                continue;
            }
            *counts.entry(name).or_default() += 1;
        }
    }
    let mut clashes: HashSet<String> = counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(n, _)| n)
        .collect();
    for module in &graph.order {
        clashes.extend(module.program.items.iter().filter_map(|i| match i {
            Item::Fn(f) if is_internal_fn(f, module) => Some(f.name.clone()),
            _ => None,
        }));
    }
    // A method `T__m` follows its type: if `T` is renamed `modid__T`, the
    // method has to become `modid__T__m` so that `p.m()` still finds it.
    for module in &graph.order {
        for name in export_item_names(&module.program) {
            if let Some((ty, _)) = name.split_once("__") {
                if clashes.contains(ty) {
                    clashes.insert(name);
                }
            }
        }
    }
    clashes
}

fn compute_clashing_variant_names(graph: &ModuleGraph) -> HashSet<String> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    let mut table_counted: HashSet<String> = HashSet::new();
    for module in &graph.order {
        for item in &module.program.items {
            if let Item::Enum(e) = item {
                if crate::interp::is_table_enum(e) && !table_counted.insert(e.name.clone()) {
                    continue;
                }
                for v in &e.variants {
                    *counts.entry(v.name.clone()).or_default() += 1;
                }
            }
        }
    }
    counts
        .into_iter()
        .filter(|(_, c)| *c > 1)
        .map(|(n, _)| n)
        .collect()
}

/// The enums of `prog` that are the type table's `Option`/`Result` (`interp::is_table_enum`).
fn table_enum_names(prog: &Program) -> HashSet<String> {
    prog.items
        .iter()
        .filter_map(|i| match i {
            Item::Enum(e) if crate::interp::is_table_enum(e) => Some(e.name.clone()),
            _ => None,
        })
        .collect()
}

fn export_item_names(prog: &Program) -> Vec<String> {
    let mut out = Vec::new();
    for item in &prog.items {
        match item {
            Item::Fn(f) => out.push(f.name.clone()),
            Item::Struct(s) => out.push(s.name.clone()),
            Item::Enum(e) => out.push(e.name.clone()),
            Item::Frame(f) => out.push(f.name.clone()),
            Item::Const(c) => out.push(c.name.clone()),
            Item::Protocol(p) => out.push(p.name.clone()),
            _ => {}
        }
    }
    out
}

fn export_type_names(prog: &Program) -> Vec<String> {
    let mut out = Vec::new();
    for item in &prog.items {
        match item {
            Item::Struct(s) => out.push(s.name.clone()),
            Item::Enum(e) => out.push(e.name.clone()),
            Item::Frame(f) => out.push(f.name.clone()),
            _ => {}
        }
    }
    out
}

/// Resolve bare protocol names using only the declaring module and its flat
/// imports. Aliased imports do not introduce a bare protocol name.
fn visible_protocol_links(
    module: &LoadedModule, graph: &ModuleGraph,
    links: &HashMap<PathBuf, HashMap<String, String>>,
) -> Result<HashMap<String, String>, Vec<Diagnostic>> {
    let mut visible = HashMap::new();
    let mut modules = crate::modules::flat_transitive_import_modules(module, graph)?;
    modules.push(module);
    for m in modules {
        for item in &m.program.items {
            let Item::Protocol(p) = item else { continue };
            // Drop remains a compiler-reserved protocol, not a module export.
            if p.name == "Drop" { continue; }
            let Some(link) = links.get(&path_key(&m.path)).and_then(|l| l.get(&p.name)) else { continue };
            if let Some(previous) = visible.insert(p.name.clone(), link.clone()) {
                if previous != *link {
                    return Err(vec![Diagnostic::new(ErrorCode::EType,
                        format!("ambiguous imported protocol `{}`", p.name), p.span)]);
                }
            }
        }
    }
    let qualifiers = module_qualifiers(module, graph)?;
    for (alias, key) in qualifiers.explicit.iter().chain(
        qualifiers.implicit.iter().filter(|(alias, _)| !qualifiers.explicit.contains_key(*alias))) {
        let Some(dep) = graph.order.iter().find(|m| path_key(&m.path) == *key) else { continue };
        for item in &dep.program.items {
            let Item::Protocol(p) = item else { continue };
            if p.name == "Drop" { continue; }
            if let Some(link) = links.get(key).and_then(|l| l.get(&p.name)) {
                visible.insert(format!("{alias}.{}", p.name), link.clone());
            }
        }
    }
    Ok(visible)
}

/// Resolve bare and alias-qualified type names with the same visibility rules
/// as protocol names. Alias-only imports expose only `alias.Type`.
fn visible_type_links(
    module: &LoadedModule,
    graph: &ModuleGraph,
    links: &HashMap<PathBuf, HashMap<String, String>>,
) -> Result<HashMap<String, String>, Vec<Diagnostic>> {
    let mut visible = HashMap::new();
    let mut modules = crate::modules::flat_transitive_import_modules(module, graph)?;
    modules.push(module);
    for m in modules {
        for name in export_type_names(&m.program) {
            let Some(link) = links.get(&path_key(&m.path)).and_then(|l| l.get(&name)) else { continue };
            visible.insert(name, link.clone());
        }
    }
    let qualifiers = module_qualifiers(module, graph)?;
    for (alias, key) in qualifiers.explicit.iter().chain(
        qualifiers.implicit.iter().filter(|(alias, _)| !qualifiers.explicit.contains_key(*alias))
    ) {
        let Some(dep) = graph.order.iter().find(|m| path_key(&m.path) == *key) else { continue };
        for name in export_type_names(&dep.program) {
            if let Some(link) = links.get(key).and_then(|l| l.get(&name)) {
                visible.insert(format!("{alias}.{name}"), link.clone());
            }
        }
    }
    Ok(visible)
}

// The type environment contains imported type declarations required by aliases.
// Source references must still obey the import namespace.
fn check_protocol_reference_scope(
    prog: &Program, visible: &HashMap<String, String>, known: &HashSet<String>,
) -> Result<(), Vec<Diagnostic>> {
    fn claims(cs: &[ProtocolClaim], visible: &HashMap<String, String>, known: &HashSet<String>) -> Result<(), Vec<Diagnostic>> {
        for c in cs {
            if (c.name.contains('.') || (known.contains(&c.name) && c.name != "Drop"))
                && !visible.contains_key(&c.name) {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("protocol `{}` is not visible in this module", c.name), c.span)]);
            }
        }
        Ok(())
    }
    fn ty(t: &Type, params: &[String], visible: &HashMap<String, String>, known: &HashSet<String>) -> Result<(), Vec<Diagnostic>> {
        match t {
            Type::Named { name, args, span } => {
                if known.contains(name) && !params.contains(name) && !visible.contains_key(name) {
                    return Err(vec![Diagnostic::new(ErrorCode::EType,
                        format!("protocol `{name}` requires an import qualifier"), *span)]);
                }
                for a in args { ty(a, params, visible, known)?; }
            }
            Type::Qualified { args, .. } => { for a in args { ty(a, params, visible, known)?; } }
            Type::Array(a) => ty(&a.element, params, visible, known)?,
            Type::Ref { inner, .. } => ty(inner, params, visible, known)?,
            Type::Fn { params: ps, ret, .. } => {
                for p in ps { ty(p, params, visible, known)?; }
                ty(ret, params, visible, known)?;
            }
            _ => {}
        }
        Ok(())
    }
    for item in &prog.items {
        match item {
            Item::Fn(f) => {
                for b in &f.generic_bounds { claims(&b.protocols, visible, known)?; }
                for p in &f.params { ty(&p.ty, &f.type_params, visible, known)?; }
                ty(&f.ret, &f.type_params, visible, known)?;
            }
            Item::Struct(s) => {
                for b in &s.generic_bounds { claims(&b.protocols, visible, known)?; }
                claims(&s.protocols, visible, known)?;
                for f in &s.fields { ty(&f.ty, &s.type_params, visible, known)?; }
            }
            Item::Enum(e) => {
                claims(&e.protocols, visible, known)?;
                for v in &e.variants { for t in &v.fields { ty(t, &e.type_params, visible, known)?; } }
            }
            Item::Impl(i) => claims(&i.protocols, visible, known)?,
            _ => {}
        }
    }
    Ok(())
}

/// Reject unqualified references to types that are visible only through an
/// alias. Qualified references are resolved by qualify_type immediately after.
fn check_type_reference_scope(
    prog: &Program,
    visible: &HashMap<String, String>,
    known: &HashSet<String>,
) -> Result<(), Vec<Diagnostic>> {
    fn ty(
        t: &Type,
        params: &[String],
        visible: &HashMap<String, String>,
        known: &HashSet<String>,
    ) -> Result<(), Vec<Diagnostic>> {
        match t {
            Type::Named { name, args, span } => {
                if known.contains(name) && !params.contains(name) && !visible.contains_key(name) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("type `{name}` requires an import qualifier"),
                        *span,
                    )]);
                }
                for arg in args {
                    ty(arg, params, visible, known)?;
                }
            }
            Type::Qualified { qual, name, args, span } => {
                if !visible.contains_key(&format!("{qual}.{name}")) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("type `{qual}.{name}` is not visible in this module"),
                        *span,
                    )]);
                }
                for arg in args {
                    ty(arg, params, visible, known)?;
                }
            }
            Type::Ref { inner, .. } => ty(inner, params, visible, known)?,
            Type::Fn { params: ps, ret, .. } => {
                for p in ps {
                    ty(p, params, visible, known)?;
                }
                ty(ret, params, visible, known)?;
            }
            Type::Array(a) => ty(&a.element, params, visible, known)?,
            Type::Tensor { .. } => {}
        }
        Ok(())
    }
    fn claims(
        cs: &[ProtocolClaim],
        params: &[String],
        visible: &HashMap<String, String>,
        known: &HashSet<String>,
    ) -> Result<(), Vec<Diagnostic>> {
        for claim in cs {
            for arg in &claim.args {
                ty(arg, params, visible, known)?;
            }
        }
        Ok(())
    }
    for item in &prog.items {
        match item {
            Item::Fn(f) => {
                for bound in &f.generic_bounds {
                    claims(&bound.protocols, &f.type_params, visible, known)?;
                }
                for param in &f.params {
                    ty(&param.ty, &f.type_params, visible, known)?;
                }
                ty(&f.ret, &f.type_params, visible, known)?;
            }
            Item::Struct(s) => {
                for bound in &s.generic_bounds {
                    claims(&bound.protocols, &s.type_params, visible, known)?;
                }
                claims(&s.protocols, &s.type_params, visible, known)?;
                for field in &s.fields {
                    ty(&field.ty, &s.type_params, visible, known)?;
                }
            }
            Item::Enum(e) => {
                claims(&e.protocols, &e.type_params, visible, known)?;
                for variant in &e.variants {
                    for field in &variant.fields {
                        ty(field, &e.type_params, visible, known)?;
                    }
                }
            }
            Item::Protocol(p) => {
                for method in &p.methods {
                    let mut params = p.type_params.clone();
                    params.extend(method.type_params.iter().cloned());
                    for param in &method.params {
                        ty(&param.ty, &params, visible, known)?;
                    }
                    ty(&method.ret, &params, visible, known)?;
                }
            }
            Item::Const(c) => {
                if let Some(t) = &c.ty {
                    ty(t, &[], visible, known)?;
                }
            }
            Item::Impl(i) => claims(&i.protocols, &[], visible, known)?,
            _ => {}
        }
    }
    Ok(())
}

fn rename_protocol_claim_names(claims: &mut [ProtocolClaim], links: &HashMap<String, String>) {
    for claim in claims {
        if let Some(link) = links.get(&claim.name) { claim.name = link.clone(); }
    }
}

fn rename_visible_type_refs(prog: &mut Program, links: &HashMap<String, String>) {
    fn rename_claim_args(claims: &mut [ProtocolClaim], links: &HashMap<String, String>) {
        for claim in claims {
            for arg in &mut claim.args {
                rename_type_refs(arg, links);
            }
        }
    }
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                let mut visible = links.clone();
                for param in &f.type_params {
                    visible.remove(param);
                }
                for bound in &mut f.generic_bounds {
                    rename_claim_args(&mut bound.protocols, &visible);
                }
                for param in &mut f.params {
                    rename_type_refs(&mut param.ty, &visible);
                }
                rename_type_refs(&mut f.ret, &visible);
            }
            Item::Struct(s) => {
                let mut visible = links.clone();
                for param in &s.type_params {
                    visible.remove(param);
                }
                for bound in &mut s.generic_bounds {
                    rename_claim_args(&mut bound.protocols, &visible);
                }
                rename_claim_args(&mut s.protocols, &visible);
                for field in &mut s.fields {
                    rename_type_refs(&mut field.ty, &visible);
                }
            }
            Item::Enum(e) => {
                let mut visible = links.clone();
                for param in &e.type_params {
                    visible.remove(param);
                }
                rename_claim_args(&mut e.protocols, &visible);
                for variant in &mut e.variants {
                    for field in &mut variant.fields {
                        rename_type_refs(field, &visible);
                    }
                }
            }
            Item::Protocol(p) => {
                for method in &mut p.methods {
                    let mut visible = links.clone();
                    for param in &p.type_params {
                        visible.remove(param);
                    }
                    for param in &method.type_params {
                        visible.remove(param);
                    }
                    for param in &mut method.params {
                        rename_type_refs(&mut param.ty, &visible);
                    }
                    rename_type_refs(&mut method.ret, &visible);
                }
            }
            Item::Impl(imp) => {
                rename_type_refs(&mut imp.target, links);
                rename_claim_args(&mut imp.protocols, links);
            }
            Item::Const(c) => {
                if let Some(t) = &mut c.ty {
                    rename_type_refs(t, links);
                }
            }
            Item::Frame(_) | Item::Import(_) => {}
        }
    }
}

fn rename_visible_protocol_refs(prog: &mut Program, links: &HashMap<String, String>) {
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                for b in &mut f.generic_bounds { rename_protocol_claim_names(&mut b.protocols, links); }
                // Bare protocol shorthand and any[P] appear in parameter types.
                let mut visible = links.clone();
                for p in &f.type_params { visible.remove(p); }
                for p in &mut f.params { rename_type_refs(&mut p.ty, &visible); }
                rename_type_refs(&mut f.ret, &visible);
            }
            Item::Struct(s) => {
                for b in &mut s.generic_bounds { rename_protocol_claim_names(&mut b.protocols, links); }
                rename_protocol_claim_names(&mut s.protocols, links);
            }
            Item::Enum(e) => rename_protocol_claim_names(&mut e.protocols, links),
            Item::Impl(i) => rename_protocol_claim_names(&mut i.protocols, links),
            _ => {}
        }
    }
}

fn check_flat_import_export_clashes(
    module: &LoadedModule,
    graph: &ModuleGraph,
) -> Result<(), Vec<Diagnostic>> {
    let mut seen: HashMap<String, Span> = HashMap::new();
    let mut seen_table: HashSet<String> = HashSet::new();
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
            continue;
        };
        let dep_key = path_key(&dep_path);
        let Some(dep) = graph
            .order
            .iter()
            .find(|m| path_key(&m.path) == dep_key)
        else {
            continue;
        };
        let table = table_enum_names(&dep.program);
        for name in export_item_names(&dep.program) {
            if table.contains(&name) {
                if !seen_table.insert(name.clone()) {
                    continue;
                }
            } else if seen_table.contains(&name) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("name `{name}` defined in more than one imported module"),
                    imp.span,
                )]);
            }
            if let Some(_prev) = seen.get(&name) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("name `{name}` defined in more than one imported module"),
                    imp.span,
                )]);
            }
            seen.insert(name, imp.span);
        }
    }
    Ok(())
}

fn module_modids(graph: &ModuleGraph) -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();
    for m in &graph.order {
        out.insert(path_key(&m.path), modid_from_path(&m.path, &graph.project_root));
    }
    out
}

fn modid_from_path(path: &Path, project_root: &Path) -> String {
    // A Windows graph may contain canonical (verbatim) paths while its
    // project root retains ordinary DOS spelling. Strip either spelling.
    let canonical_root;
    let relative = match path.strip_prefix(project_root) {
        Ok(rel) => rel,
        Err(_) if cfg!(windows) => {
            canonical_root = path_key(project_root);
            path.strip_prefix(&canonical_root).unwrap_or(path)
        }
        Err(_) => path,
    };
    let rel = relative.to_string_lossy();
    // Use native path separators, not a byte replacement for '/' alone.
    // Backslash remains an ordinary filename byte on Unix.
    let mut s = rel.replace(std::path::is_separator, "__");
    if s.ends_with(".sal") {
        s.truncate(s.len() - 4);
    }
    // A link name is an identifier (the C of the selfhost): any other byte of the path is `_`.
    s = s.bytes().map(|b| if b.is_ascii_alphanumeric() { b as char } else { '_' }).collect();
    if s.is_empty() {
        "root".to_string()
    } else {
        s
    }
}


fn fn_link_name(key: &Path, modid: &str, name: &str, clashing: bool) -> String {
    link_name(modid, name, clashing && !(is_prelude(key) && is_internal_name(name)))
}

fn link_name(modid: &str, name: &str, clashing: bool) -> String {
    if clashing {
        format!("{modid}__{name}")
    } else {
        name.to_string()
    }
}

// The standard mapping contracts need stable module identities. Dict has
// compiler-provided evidence only for Mapping and MutableMapping; MappingBuilder
// (literals) and IterableMapping (`for`, `|`, `...m`) remain opt-in contracts.
fn is_std_mapping_protocol(modid: &str, name: &str) -> bool {
    (modid == "std__collections__mapping" || modid.ends_with("__std__collections__mapping"))
        && matches!(name, "Mapping" | "MutableMapping" | "MappingBuilder" | "IterableMapping")
}

fn protocol_link_name(modid: &str, name: &str, clashing: bool) -> String {
    if is_std_mapping_protocol(modid, name) {
        format!("std__collections__mapping__{name}")
    } else {
        link_name(modid, name, clashing)
    }
}

fn build_export_links(
    graph: &ModuleGraph,
    clashes: &HashSet<String>,
    modids: &HashMap<PathBuf, String>,
) -> HashMap<PathBuf, HashMap<String, String>> {
    let _ = graph;
    let mut out = HashMap::new();
    for module in &graph.order {
        let key = path_key(&module.path);
        let modid = modids.get(&key).cloned().unwrap_or_else(|| "mod".into());
        let mut links = HashMap::new();
        for item in &module.program.items {
            let (name, link) = match item {
                Item::Struct(s) => (s.name.clone(), link_name(&modid, &s.name, clashes.contains(&s.name))),
                Item::Enum(e) => (e.name.clone(), link_name(&modid, &e.name, clashes.contains(&e.name))),
                Item::Frame(f) => (f.name.clone(), link_name(&modid, &f.name, clashes.contains(&f.name))),
                Item::Protocol(p) => (p.name.clone(), protocol_link_name(&modid, &p.name, clashes.contains(&p.name))),
                Item::Fn(f) => (f.name.clone(), fn_link_name(&key, &modid, &f.name, clashes.contains(&f.name))),
                Item::Const(c) => (c.name.clone(), link_name(&modid, &c.name, clashes.contains(&c.name))),
                Item::Import(_) | Item::Impl(_) => continue,
            };
            links.insert(name, link);
        }
        out.insert(key, links);
    }
    out
}

fn build_variant_links(
    graph: &ModuleGraph,
    variant_clashes: &HashSet<String>,
    modids: &HashMap<PathBuf, String>,
) -> HashMap<PathBuf, HashMap<String, String>> {
    let mut out = HashMap::new();
    for module in &graph.order {
        let key = path_key(&module.path);
        let modid = modids.get(&key).cloned().unwrap_or_else(|| "mod".into());
        let mut links = HashMap::new();
        for item in &module.program.items {
            if let Item::Enum(e) = item {
                for v in &e.variants {
                    links.insert(
                        v.name.clone(),
                        link_name(&modid, &v.name, variant_clashes.contains(&v.name)),
                    );
                }
            }
        }
        out.insert(key, links);
    }
    out
}

pub(crate) struct ModuleQualifiers {
    explicit: HashMap<String, PathBuf>,
    implicit: HashMap<String, PathBuf>,
}

fn module_qualifiers(
    module: &LoadedModule,
    graph: &ModuleGraph,
) -> Result<ModuleQualifiers, Vec<Diagnostic>> {
    let mut explicit = HashMap::new();
    let mut implicit = HashMap::new();
    let local_names = local_item_names(&module.program);

    for item in &module.program.items {
        let Item::Import(imp) = item else { continue };
        let Some(dep_path) = resolve_import_path_with_manifest(
            &imp.path,
            &module.path,
            &graph.project_root,
        ) else {
            continue;
        };
        let dep_key = path_key(&dep_path);

        if let Some(alias) = &imp.alias {
            if local_names.contains(alias) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("import alias `{alias}` conflicts with a local item"),
                    imp.span,
                )]);
            }
            if explicit.contains_key(alias) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("duplicate import alias `{alias}`"),
                    imp.span,
                )]);
            }
            explicit.insert(alias.clone(), dep_key);
        } else if let Some(iq) = implicit_qualifier(&imp.path) {
            if local_names.contains(&iq) {
                continue;
            }
            if implicit.contains_key(&iq) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("ambiguous implicit qualifier `{iq}`"),
                    imp.span,
                )]);
            }
            implicit.insert(iq, dep_key);
        }
    }
    Ok(ModuleQualifiers {
        explicit,
        implicit,
    })
}

fn local_item_names(prog: &Program) -> HashSet<String> {
    export_item_names(prog).into_iter().collect()
}

pub(crate) struct QualifyCtx<'a> {
    pub qualifiers: &'a ModuleQualifiers,
    pub export_links: &'a HashMap<PathBuf, HashMap<String, String>>,
    pub variant_links: &'a HashMap<PathBuf, HashMap<String, String>>,
    pub scope: &'a CallScope,
}

/// What an unqualified call in one module may name (SPEC «Módulos»: a flat import brings the
/// fns of the imported module and of its own flat imports into the importer's environment).
pub(crate) struct CallScope {
    /// Fns this module can call by their bare name: its own and those flat-imported.
    pub visible: HashSet<String>,
    /// Fns defined by any module of the graph.
    pub known: HashSet<String>,
    /// Names bound locally in this module (params, lets, lambda params): a call to one is a value.
    pub bound: HashSet<String>,
    /// Link name of each flat-imported fn that has an internal name (`is_internal_name`).
    pub internal: HashMap<String, String>,
}

fn resolve_export_link(
    ctx: &QualifyCtx<'_>,
    dep_key: &PathBuf,
    item: &str,
    span: Span,
) -> Result<String, Vec<Diagnostic>> {
    let links = ctx.export_links.get(dep_key).ok_or_else(|| {
        vec![Diagnostic::new(
            ErrorCode::EType,
            format!("unknown module for `{item}`"),
            span,
        )]
    })?;
    links.get(item).cloned().ok_or_else(|| {
        vec![Diagnostic::new(
            ErrorCode::EType,
            format!("`{item}` is not exported from that module"),
            span,
        )]
    })
}

/// `alias.nombre` in an expression: an export, or else a variant of the module (`alias.Variante(..)`).
fn resolve_export_or_variant(
    ctx: &QualifyCtx<'_>,
    dep_key: &PathBuf,
    item: &str,
    span: Span,
) -> Result<String, Vec<Diagnostic>> {
    match resolve_export_link(ctx, dep_key, item, span) {
        Ok(link) => Ok(link),
        Err(export_err) => resolve_variant_link(ctx, dep_key, item, span).or(Err(export_err)),
    }
}

fn resolve_variant_link(
    ctx: &QualifyCtx<'_>,
    dep_key: &PathBuf,
    variant: &str,
    span: Span,
) -> Result<String, Vec<Diagnostic>> {
    let links = ctx.variant_links.get(dep_key).ok_or_else(|| {
        vec![Diagnostic::new(
            ErrorCode::EType,
            format!("unknown module for variant `{variant}`"),
            span,
        )]
    })?;
    links.get(variant).cloned().ok_or_else(|| {
        vec![Diagnostic::new(
            ErrorCode::EType,
            format!("no variant `{variant}` in that module"),
            span,
        )]
    })
}

fn qualifier_dep(ctx: &QualifyCtx<'_>, qual: &str) -> Option<PathBuf> {
    ctx.qualifiers
        .explicit
        .get(qual)
        .or_else(|| ctx.qualifiers.implicit.get(qual))
        .cloned()
}

// Preserve the parameter identity; only protocol argument types are
// qualified here. Canonical protocol-name resolution is a separate gate.
fn qualify_generic_bounds(bounds: &mut [GenericBound], ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    for bound in bounds {
        for claim in &mut bound.protocols {
            for arg in &mut claim.args {
                qualify_type(arg, ctx)?;
            }
        }
    }
    Ok(())
}

fn rename_generic_bound_arguments(bounds: &mut [GenericBound], params: &[String], renames: &HashMap<String, String>) {
    let mut visible = renames.clone();
    for param in params { visible.remove(param); }
    for bound in bounds {
        rename_protocol_claim_names(&mut bound.protocols, renames);
        for claim in &mut bound.protocols {
            for arg in &mut claim.args {
                rename_type_refs(arg, &visible);
            }
        }
    }
}

fn qualify_program(
    prog: &mut Program,
    qualifiers: &ModuleQualifiers,
    export_links: &HashMap<PathBuf, HashMap<String, String>>,
    variant_links: &HashMap<PathBuf, HashMap<String, String>>,
    scope: &CallScope,
) -> Result<(), Vec<Diagnostic>> {
    let ctx = QualifyCtx {
        qualifiers,
        export_links,
        variant_links,
        scope,
    };
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                qualify_generic_bounds(&mut f.generic_bounds, &ctx)?;
                qualify_type(&mut f.ret, &ctx)?;
                for p in &mut f.params {
                    qualify_type(&mut p.ty, &ctx)?;
                }
                qualify_block(&mut f.body, &ctx)?;
            }
            Item::Struct(s) => {
                qualify_generic_bounds(&mut s.generic_bounds, &ctx)?;
                for field in &mut s.fields {
                    qualify_type(&mut field.ty, &ctx)?;
                }
                for claim in &mut s.protocols {
                    for arg in &mut claim.args {
                        qualify_type(arg, &ctx)?;
                    }
                }
            }
            Item::Enum(e) => {
                for v in &mut e.variants {
                    for t in &mut v.fields {
                        qualify_type(t, &ctx)?;
                    }
                }
                for claim in &mut e.protocols {
                    for arg in &mut claim.args {
                        qualify_type(arg, &ctx)?;
                    }
                }
            }
            Item::Const(c) => {
                if let Some(t) = &mut c.ty {
                    qualify_type(t, &ctx)?;
                }
                qualify_expr(&mut c.value, &ctx)?;
            }
            Item::Protocol(protocol) => {
                for method in &mut protocol.methods {
                    qualify_type(&mut method.ret, &ctx)?;
                    for param in &mut method.params {
                        qualify_type(&mut param.ty, &ctx)?;
                    }
                    if let Some(body) = &mut method.body {
                        qualify_block(body, &ctx)?;
                    }
                }
            }
            Item::Impl(imp) => {
                qualify_type(&mut imp.target, &ctx)?;
                for claim in &mut imp.protocols {
                    for arg in &mut claim.args { qualify_type(arg, &ctx)?; }
                }
            }
            Item::Frame(_) | Item::Import(_) => {}
        }
    }
    Ok(())
}

fn rename_clashing_defs(
    prog: &mut Program,
    clashes: &HashSet<String>,
    modids: &HashMap<PathBuf, String>,
    path: &Path,
) {
    let modid = modids
        .get(&path_key(path))
        .cloned()
        .unwrap_or_else(|| "mod".into());
    let mut renames: HashMap<String, String> = HashMap::new();
    for item in &mut prog.items {
        match item {
            Item::Fn(f) if clashes.contains(&f.name) && !(is_prelude(&path_key(path)) && is_internal_name(&f.name)) => {
                let new = link_name(&modid, &f.name, true);
                renames.insert(f.name.clone(), new.clone());
                f.name = new;
            }
            Item::Struct(s) if clashes.contains(&s.name) => {
                let new = link_name(&modid, &s.name, true);
                renames.insert(s.name.clone(), new.clone());
                s.name = new;
            }
            Item::Enum(e) if clashes.contains(&e.name) => {
                let new = link_name(&modid, &e.name, true);
                renames.insert(e.name.clone(), new.clone());
                e.name = new;
            }
            Item::Frame(f) if clashes.contains(&f.name) => {
                let new = link_name(&modid, &f.name, true);
                renames.insert(f.name.clone(), new.clone());
                f.name = new;
            }
            Item::Protocol(p) if p.name != "Drop"
                && (clashes.contains(&p.name) || is_std_mapping_protocol(&modid, &p.name)) => {
                let new = protocol_link_name(&modid, &p.name, true);
                renames.insert(p.name.clone(), new.clone());
                p.name = new;
            }
            Item::Const(c) if clashes.contains(&c.name) => {
                let new = link_name(&modid, &c.name, true);
                renames.insert(c.name.clone(), new.clone());
                c.name = new;
            }
            _ => {}
        }
    }
    if renames.is_empty() {
        return;
    }
    // References inside this module to a definition that was just renamed.
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                rename_generic_bound_arguments(&mut f.generic_bounds, &f.type_params, &renames);
                rename_type_refs(&mut f.ret, &renames);
                let mut bound = HashSet::new();
                for p in &mut f.params {
                    rename_type_refs(&mut p.ty, &renames);
                    bound.insert(p.name.clone());
                }
                rename_block_refs(&mut f.body, &renames, &mut bound);
            }
            Item::Struct(s) => {
                rename_generic_bound_arguments(&mut s.generic_bounds, &s.type_params, &renames);
                for field in &mut s.fields {
                    rename_type_refs(&mut field.ty, &renames);
                }
                rename_protocol_claim_names(&mut s.protocols, &renames);
                for claim in &mut s.protocols {
                    // A receiver parameter is not the module's homonymous type.
                    let mut visible = renames.clone();
                    for param in &s.type_params { visible.remove(param); }
                    for arg in &mut claim.args {
                        rename_type_refs(arg, &visible);
                    }
                }
            }
            Item::Enum(e) => {
                for v in &mut e.variants {
                    for t in &mut v.fields {
                        rename_type_refs(t, &renames);
                    }
                }
                rename_protocol_claim_names(&mut e.protocols, &renames);
                for claim in &mut e.protocols {
                    let mut visible = renames.clone();
                    for param in &e.type_params { visible.remove(param); }
                    for arg in &mut claim.args {
                        rename_type_refs(arg, &visible);
                    }
                }
            }
            Item::Const(c) => {
                if let Some(t) = &mut c.ty {
                    rename_type_refs(t, &renames);
                }
                rename_expr_refs(&mut c.value, &renames, &mut HashSet::new());
            }
            Item::Protocol(protocol) => {
                for method in &mut protocol.methods {
                    rename_type_refs(&mut method.ret, &renames);
                    let mut bound = HashSet::from(["self".to_string()]);
                    for param in &mut method.params {
                        rename_type_refs(&mut param.ty, &renames);
                        bound.insert(param.name.clone());
                    }
                    if let Some(body) = &mut method.body {
                        rename_block_refs(body, &renames, &mut bound);
                    }
                }
            }
            Item::Impl(imp) => {
                rename_type_refs(&mut imp.target, &renames);
                rename_protocol_claim_names(&mut imp.protocols, &renames);
                for claim in &mut imp.protocols {
                    for arg in &mut claim.args { rename_type_refs(arg, &renames); }
                }
            }
            Item::Frame(_) | Item::Import(_) => {}
        }
    }
}

fn rename_type_refs(ty: &mut Type, renames: &HashMap<String, String>) {
    match ty {
        Type::Named { name, args, .. } => {
            if let Some(n) = renames.get(name.as_str()) {
                *name = n.clone();
            }
            for a in args {
                rename_type_refs(a, renames);
            }
        }
        Type::Qualified { args, .. } => {
            for a in args {
                rename_type_refs(a, renames);
            }
        }
        Type::Fn { params, ret, .. } => {
            for p in params {
                rename_type_refs(p, renames);
            }
            rename_type_refs(ret, renames);
        }
        Type::Array(a) => rename_type_refs(&mut a.element, renames),
        Type::Tensor { .. } => {}
        Type::Ref { inner, .. } => rename_type_refs(inner, renames),
    }
}

fn rename_block_refs(
    block: &mut Block,
    renames: &HashMap<String, String>,
    bound: &mut HashSet<String>,
) {
    let mut added = Vec::new();
    for st in &mut block.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Break { .. } => {}
            Stmt::Let { name, ty, init, .. } => {
                if let Some(t) = ty {
                    rename_type_refs(t, renames);
                }
                rename_expr_refs(init, renames, bound);
                if bound.insert(name.clone()) {
                    added.push(name.clone());
                }
            }
            Stmt::Expr(e) => rename_expr_refs(e, renames, bound),
            Stmt::Assign { target, value, .. } => {
                rename_expr_refs(target, renames, bound);
                rename_expr_refs(value, renames, bound);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    rename_expr_refs(v, renames, bound);
                }
            }
            Stmt::While { cond, body, .. } => {
                rename_expr_refs(cond, renames, bound);
                rename_block_refs(body, renames, bound);
            }
        }
    }
    if let Some(t) = &mut block.tail {
        rename_expr_refs(t, renames, bound);
    }
    for name in added {
        bound.remove(&name);
    }
}

fn bind_pattern(pat: &Pattern, bound: &mut HashSet<String>, added: &mut Vec<String>) {
    match pat {
        Pattern::Ident(name, _) => {
            if bound.insert(name.clone()) {
                added.push(name.clone());
            }
        }
        Pattern::Variant { args, .. } => {
            for a in args {
                bind_pattern(a, bound, added);
            }
        }
        _ => {}
    }
}

fn rename_expr_refs(expr: &mut Expr, renames: &HashMap<String, String>, bound: &mut HashSet<String>) {
    match expr {
        Expr::Ident { name, .. } => {
            if !bound.contains(name) {
                if let Some(n) = renames.get(name.as_str()) {
                    *name = n.clone();
                }
            }
        }
        Expr::Call { func, type_args, args, .. } => {
            if let Expr::Ident { name, .. } = &mut **func {
                if let Some(n) = renames.get(name.as_str()).filter(|_| !is_rewrite_call(name, args)) {
                    *name = n.clone();
                }
            } else {
                rename_expr_refs(func, renames, bound);
            }
            for a in type_args {
                if let TypeArg::Type(t) = a {
                    rename_type_refs(t, renames);
                }
            }
            for a in args {
                rename_expr_refs(a, renames, bound);
            }
        }
        // `T.name(…)`: a renamed type used as the base of a static call.
        Expr::Field { base, .. } => match &mut **base {
            Expr::Ident { name, .. } => {
                if let Some(n) = renames.get(name.as_str()) {
                    *name = n.clone();
                }
            }
            other => rename_expr_refs(other, renames, bound),
        },
        Expr::Binary { left, right, .. } => {
            rename_expr_refs(left, renames, bound);
            rename_expr_refs(right, renames, bound);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. } => rename_expr_refs(inner, renames, bound),
        Expr::Block(b) => rename_block_refs(b, renames, bound),
        Expr::On { body, .. } => rename_block_refs(body, renames, bound),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    rename_expr_refs(c, renames, bound);
                }
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            rename_expr_refs(scrutinee, renames, bound);
            for arm in arms {
                let mut added = Vec::new();
                bind_pattern(&arm.pattern, bound, &mut added);
                rename_expr_refs(&mut arm.body, renames, bound);
                for name in added {
                    bound.remove(&name);
                }
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            rename_expr_refs(cond, renames, bound);
            rename_block_refs(then_block, renames, bound);
            for e in elsifs {
                rename_expr_refs(&mut e.cond, renames, bound);
                rename_block_refs(&mut e.body, renames, bound);
            }
            if let Some(b) = else_block {
                rename_block_refs(b, renames, bound);
            }
        }
        Expr::Lambda { params, body, .. } => {
            let mut added = Vec::new();
            for p in params {
                if bound.insert(p.clone()) {
                    added.push(p.clone());
                }
            }
            rename_expr_refs(body, renames, bound);
            for name in added {
                bound.remove(&name);
            }
        }
        _ => {}
    }
}

fn qualify_block(block: &mut Block, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    for st in &mut block.stmts {
        qualify_stmt(st, ctx)?;
    }
    if let Some(t) = &mut block.tail {
        qualify_expr(t, ctx)?;
    }
    Ok(())
}

fn qualify_stmt(st: &mut Stmt, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    match st {
        Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
        Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
        Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
        Stmt::Break { .. } => {}
        Stmt::Let { ty, init, .. } => {
            if let Some(t) = ty {
                qualify_type(t, ctx)?;
            }
            qualify_expr(init, ctx)?;
        }
        Stmt::Expr(e) => qualify_expr(e, ctx)?,
        Stmt::Assign { target, value, .. } => {
            qualify_expr(target, ctx)?;
            qualify_expr(value, ctx)?;
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                qualify_expr(v, ctx)?;
            }
        }
        Stmt::While { cond, body, .. } => {
            qualify_expr(cond, ctx)?;
            qualify_block(body, ctx)?;
        }
    }
    Ok(())
}

/// A bare call to a fn of another module must be visible from this one: defined here or
/// flat-imported (transitively). Otherwise it is `E_TYPE` at the call. A builtin (`list_len`,
/// which the `for` rewrite also writes) is always visible: the prelude's wrappers of the same
/// name do not hide it.
fn check_call_visible(name: &str, span: Span, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    let scope = ctx.scope;
    if scope.known.contains(name)
        && !scope.visible.contains(name)
        && !scope.bound.contains(name)
        && !crate::infer::is_runtime_builtin(name)
    {
        return Err(vec![Diagnostic::new(
            ErrorCode::EType,
            format!("unknown function `{name}`: it is defined in a module this one does not import"),
            span,
        )]);
    }
    Ok(())
}

fn qualify_expr(expr: &mut Expr, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    match expr {
        Expr::Call {
            func,
            type_args,
            args,
            ..
        } => {
            if let Expr::Ident { name, span } = &mut **func {
                check_call_visible(name, *span, ctx)?;
                if let Some(link) = ctx.scope.internal.get(name)
                    .filter(|_| !ctx.scope.bound.contains(name) && !is_rewrite_call(name, args))
                {
                    *name = link.clone();
                }
            }
            qualify_expr(func, ctx)?;
            for a in type_args {
                if let TypeArg::Type(t) = a {
                    qualify_type(t, ctx)?;
                }
            }
            for a in args {
                qualify_expr(a, ctx)?;
            }
        }
        Expr::Field { base, field, span } => {
            if let Expr::Ident { name: qual, .. } = &**base {
                if let Some(dep) = qualifier_dep(ctx, qual) {
                    let link = resolve_export_or_variant(ctx, &dep, field, *span)?;
                    *expr = Expr::Ident {
                        name: link,
                        span: *span,
                    };
                    return Ok(());
                }
            }
            qualify_expr(base, ctx)?;
        }
        Expr::Binary { left, right, .. } => {
            qualify_expr(left, ctx)?;
            qualify_expr(right, ctx)?;
        }
        Expr::Unary { expr: inner, .. } => qualify_expr(inner, ctx)?,
        Expr::Block(b) => qualify_block(b, ctx)?,
        Expr::On { body, .. } => qualify_block(body, ctx)?,
        Expr::To { expr: inner, .. } => qualify_expr(inner, ctx)?,
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    qualify_expr(c, ctx)?;
                }
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            qualify_expr(scrutinee, ctx)?;
            for arm in arms {
                qualify_pattern(&mut arm.pattern, ctx)?;
                qualify_expr(&mut arm.body, ctx)?;
            }
        }
        Expr::If {
            cond,
            then_block,
            elsifs,
            else_block,
            ..
        } => {
            qualify_expr(cond, ctx)?;
            qualify_block(then_block, ctx)?;
            for e in elsifs {
                qualify_expr(&mut e.cond, ctx)?;
                qualify_block(&mut e.body, ctx)?;
            }
            if let Some(b) = else_block {
                qualify_block(b, ctx)?;
            }
        }
        Expr::Lambda { body, .. } => qualify_expr(body, ctx)?,
        Expr::Try { expr: inner, .. } => qualify_expr(inner, ctx)?,
        _ => {}
    }
    Ok(())
}

fn qualify_type(ty: &mut Type, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    match ty {
        Type::Qualified {
            qual,
            name,
            args,
            span,
        } => {
            let dep = qualifier_dep(ctx, qual).ok_or_else(|| {
                vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("unknown qualifier `{qual}`"),
                    *span,
                )]
            })?;
            let link = resolve_export_link(ctx, &dep, name, *span)?;
            for a in args.iter_mut() {
                qualify_type(a, ctx)?;
            }
            let resolved_args = std::mem::take(args);
            *ty = Type::Named {
                name: link,
                args: resolved_args,
                span: *span,
            };
        }
        Type::Named { args, .. } => {
            for a in args {
                qualify_type(a, ctx)?;
            }
        }
        Type::Fn { params, ret, .. } => {
            for p in params {
                qualify_type(p, ctx)?;
            }
            qualify_type(ret, ctx)?;
        }
        Type::Array(a) => qualify_type(&mut a.element, ctx)?,
        Type::Tensor { .. } => {}
        Type::Ref { inner, .. } => qualify_type(inner, ctx)?,
    }
    Ok(())
}

fn qualify_pattern(pat: &mut Pattern, ctx: &QualifyCtx<'_>) -> Result<(), Vec<Diagnostic>> {
    match pat {
        Pattern::Variant {
            qual,
            name,
            args,
            span,
        } => {
            if let Some(q) = qual.clone() {
                let dep = qualifier_dep(ctx, &q).ok_or_else(|| {
                    vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("unknown qualifier `{q}`"),
                        *span,
                    )]
                })?;
                // `alias.Variante` names a variant of the module (SPEC: `import … as alias`
                // gives `alias.nombre` for calls, types and variant patterns); enums are not exports.
                // The qualifier stays on the pattern: the type check reads it.
                let vlink = resolve_variant_link(ctx, &dep, name, *span)?;
                *name = vlink;
            }
            for a in args {
                qualify_pattern(a, ctx)?;
            }
        }
        Pattern::Ident(_, _) | Pattern::Wild(_) | Pattern::Int(_, _) | Pattern::Str(_, _) | Pattern::Regex(_, _) | Pattern::Symbol(_, _) => {}
    }
    Ok(())
}

/// The call scope of every module of the graph (in `graph.order`), computed before any rename.
fn call_scopes(graph: &ModuleGraph, export_links: &HashMap<PathBuf, HashMap<String, String>>) -> Vec<CallScope> {
    let internal: HashSet<String> = graph
        .order
        .iter()
        .flat_map(|m| m.program.items.iter().map(move |i| (m, i)))
        .filter_map(|(m, i)| match i {
            Item::Fn(f) if is_internal_fn(f, m) => Some(f.name.clone()),
            _ => None,
        })
        .collect();
    let own: HashMap<PathBuf, HashSet<String>> = graph
        .order
        .iter()
        .map(|m| {
            let names = m
                .program
                .items
                .iter()
                .filter_map(|i| match i {
                    Item::Fn(f) => Some(f.name.clone()),
                    _ => None,
                })
                .collect();
            (path_key(&m.path), names)
        })
        .collect();
    let known: HashSet<String> = own.values().flatten().cloned().collect();
    graph
        .order
        .iter()
        .map(|m| {
            let mut visible = HashSet::new();
            let mut seen = Vec::new();
            flat_visible(graph, &path_key(&m.path), &own, &mut seen, &mut visible);
            CallScope {
                visible,
                known: known.clone(),
                bound: bound_names_of(&m.program),
                internal: internal
                    .iter()
                    .filter(|n| !own[&path_key(&m.path)].contains(*n))
                    .filter_map(|n| {
                        // The first module in import order; the prelude's own link is the builtin.
                        let link = seen.iter().filter_map(|k| export_links.get(k)?.get(n)).find(|l| *l != n)?;
                        Some((n.clone(), link.clone()))
                    })
                    .collect(),
            }
        })
        .collect()
}

/// The fns of module `key` and of its flat imports, transitively (aliased imports do not count).
fn flat_visible(
    graph: &ModuleGraph,
    key: &PathBuf,
    own: &HashMap<PathBuf, HashSet<String>>,
    seen: &mut Vec<PathBuf>,
    out: &mut HashSet<String>,
) {
    if seen.contains(key) {
        return;
    }
    seen.push(key.clone());
    if let Some(names) = own.get(key) {
        out.extend(names.iter().cloned());
    }
    let Some(m) = graph.order.iter().find(|m| &path_key(&m.path) == key) else {
        return;
    };
    for item in &m.program.items {
        let Item::Import(imp) = item else { continue };
        if imp.alias.is_some() {
            continue;
        }
        if let Some(dep) = resolve_import_path_with_manifest(&imp.path, &m.path, &graph.project_root) {
            flat_visible(graph, &path_key(&dep), own, seen, out);
        }
    }
}

/// Names a module binds locally: fn params, `let`s, assignments and lambda params.
fn bound_names_of(prog: &Program) -> HashSet<String> {
    fn block(b: &Block, out: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, init, .. } => {
                    out.insert(name.clone());
                    expr(init, out);
                }
                Stmt::Assign { target, value, .. } => {
                    if let Expr::Ident { name, .. } = target {
                        out.insert(name.clone());
                    }
                    expr(value, out);
                }
                Stmt::Expr(e) => expr(e, out),
                Stmt::Return { value: Some(v), .. } => expr(v, out),
                Stmt::While { cond, body, .. } => {
                    expr(cond, out);
                    block(body, out);
                }
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            expr(t, out);
        }
    }
    fn expr(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::Lambda { params, body, .. } => {
                out.extend(params.iter().cloned());
                expr(body, out);
            }
            Expr::Call { func, args, .. } => {
                expr(func, out);
                for a in args {
                    expr(a, out);
                }
            }
            Expr::Binary { left, right, .. } => {
                expr(left, out);
                expr(right, out);
            }
            Expr::Unary { expr: inner, .. } | Expr::Try { expr: inner, .. } | Expr::To { expr: inner, .. } => {
                expr(inner, out)
            }
            Expr::Block(b) | Expr::On { body: b, .. } => block(b, out),
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                expr(cond, out);
                block(then_block, out);
                for a in elsifs {
                    expr(&a.cond, out);
                    block(&a.body, out);
                }
                if let Some(b) = else_block {
                    block(b, out);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                expr(scrutinee, out);
                for a in arms {
                    expr(&a.body, out);
                }
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            out.extend(f.params.iter().map(|p| p.name.clone()));
            block(&f.body, &mut out);
        }
    }
    out
}

#[cfg(test)]
mod generic_bound_argument_tests {
    use super::*;

    /// Both compilers give a link name of its own to a fn with one of the same names.
    #[test]
    fn internal_names_match_the_selfhost() {
        let sal = include_str!("../selfhost/ast/internal_names.sal");
        let body = sal.split_once("fn is_internal_name(").expect("is_internal_name").1;
        let text = body.split_once("\" any_free").expect("the names").1;
        assert_eq!(format!(" any_free{}", text.split_once('"').expect("closing quote").0), INTERNAL_NAMES);
    }

    #[test]
    fn renaming_preserves_parameters_and_updates_concrete_arguments() {
        let mut p = crate::parser::parse_with_generic_bounds("fn f[T: Mapping[T, Value]](x: T) -> Int\n    0\n").unwrap();
        let Item::Fn(f) = &mut p.items[0] else { panic!("function") };
        let renames = HashMap::from([("T".into(), "other_T".into()), ("Value".into(), "other_Value".into())]);
        rename_generic_bound_arguments(&mut f.generic_bounds, &f.type_params, &renames);
        let claim = &f.generic_bounds[0].protocols[0];
        assert_eq!(claim.name, "Mapping");
        assert!(matches!(&claim.args[0], Type::Named { name, .. } if name == "T"));
        assert!(matches!(&claim.args[1], Type::Named { name, .. } if name == "other_Value"));
    }
}

#[cfg(test)]
mod protocol_identity_tests {
    use super::*;
    #[test]
    fn homonymous_protocols_get_distinct_local_links_and_claims() {
        let src = "protocol P\n    method len(&self) -> Int\nstruct Store impl P\n    value: Int\nfn check[T: P](x: T) -> Int\n    42\n";
        let mut a = crate::parser::parse_with_generic_bounds(src).unwrap();
        let mut b = a.clone();
        let pa = PathBuf::from("a.sal");
        let pb = PathBuf::from("b.sal");
        let modids = HashMap::from([(path_key(&pa), "a".into()), (path_key(&pb), "b".into())]);
        let clashes = HashSet::from(["P".into()]);
        rename_clashing_defs(&mut a, &clashes, &modids, &pa);
        rename_clashing_defs(&mut b, &clashes, &modids, &pb);
        for (p, expected) in [(&a, "a__P"), (&b, "b__P")] {
            assert!(matches!(&p.items[0], Item::Protocol(d) if d.name == expected));
            assert!(matches!(&p.items[1], Item::Struct(d) if d.protocols[0].name == expected));
            assert!(matches!(&p.items[2], Item::Fn(f) if f.generic_bounds[0].protocols[0].name == expected));
        }
    }

    #[test]
    fn flat_protocol_link_preserves_generic_parameter_shadowing() {
        let mut p = crate::parser::parse_with_generic_bounds("fn check[T: P](x: T, y: &P) -> Int\n    0\nfn shadow[P](x: P) -> Int\n    0\n").unwrap();
        rename_visible_protocol_refs(&mut p, &HashMap::from([("P".into(), "lib__P".into())]));
        let Item::Fn(f) = &p.items[0] else { panic!("function") };
        assert_eq!(f.generic_bounds[0].protocols[0].name, "lib__P");
        assert!(matches!(&f.params[1].ty, Type::Ref { inner, .. }
            if matches!(inner.as_ref(), Type::Named { name, .. } if name == "lib__P")));
        let Item::Fn(f) = &p.items[1] else { panic!("function") };
        assert!(matches!(&f.params[0].ty, Type::Named { name, .. } if name == "P"));
    }
}

#[cfg(test)]
mod alias_protocol_scope_tests {
    use super::*;
    #[test]
    fn qualified_bounds_resolve_and_bare_alias_names_do_not_leak() {
        let links = HashMap::from([("lib.P".into(), "lib__P".into())]);
        let known = HashSet::from(["P".into()]);
        let mut p = crate::parser::parse_with_generic_bounds("fn check[T: lib.P](x: &T) -> Int\n    0\n").unwrap();
        check_protocol_reference_scope(&p, &links, &known).unwrap();
        rename_visible_protocol_refs(&mut p, &links);
        assert!(matches!(&p.items[0], Item::Fn(f) if f.generic_bounds[0].protocols[0].name == "lib__P"));
        for source in ["fn check[T: P](x: T) -> Int\n    0\n", "fn check(x: &P) -> Int\n    0\n", "fn check[T: missing.P](x: T) -> Int\n    0\n"] {
            let bad = crate::parser::parse_with_generic_bounds(source).unwrap();
            assert!(check_protocol_reference_scope(&bad, &links, &known).is_err());
        }
    }
}


#[cfg(test)]
mod builtin_mapping_link_tests {
    use super::*;

    #[test]
    fn standard_mapping_module_path_has_stable_identity() {
        let root = Path::new("workspace");
        let path = root.join("std").join("collections").join("mapping.sal");
        let id = modid_from_path(&path, root);
        assert_eq!(id, "std__collections__mapping");
        assert_eq!(protocol_link_name(&id, "Mapping", false),
                   "std__collections__mapping__Mapping");
        #[cfg(windows)]
        {
            let mixed = Path::new(r"workspace\std/collections\mapping.sal");
            assert_eq!(modid_from_path(mixed, root), id);
            let dir = tempfile::tempdir().unwrap();
            let module = dir.path().join("std/collections/mapping.sal");
            std::fs::create_dir_all(module.parent().unwrap()).unwrap();
            std::fs::write(&module, "").unwrap();
            let canonical = std::fs::canonicalize(&module).unwrap();
            assert_eq!(modid_from_path(&canonical, dir.path()), id);
        }
        #[cfg(not(windows))]
        assert_eq!(modid_from_path(Path::new(r"workspace/std\collections/mapping.sal"), root),
                   "std_collections__mapping");
    }

    #[test]
    fn standard_mapping_contracts_have_stable_links_without_collisions() {
        assert_eq!(
            protocol_link_name("std__collections__mapping", "Mapping", false),
            "std__collections__mapping__Mapping",
        );
        assert_eq!(
            protocol_link_name("std__collections__mapping", "MappingBuilder", false),
            "std__collections__mapping__MappingBuilder",
        );
        assert_eq!(
            protocol_link_name("std__collections__mapping", "IterableMapping", false),
            "std__collections__mapping__IterableMapping",
        );
        assert_eq!(protocol_link_name("foreign__mapping", "Mapping", false), "Mapping");
    }
}
