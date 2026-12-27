//! Methods: `method T.name(params)` is sugar for `fn T__name(self: &T, params)`
//! and `p.name(args)` for `T__name(p, args)`, `T` being the inferred type of `p`.
//! `static T.name(params)` is `fn T__name(params)`, called as `T.name(args)`;
//! `init T(params)` is `fn T__new(params) -> T`, called as `T.new(args)`.
//!
//! Two passes, both before ownership, effects, drops and lowering (which only
//! ever see direct calls):
//! - `desugar_method_defs` renames each `method` to `T__name` and prepends
//!   `self: T`. It runs after `qualify`, so `T` is already the final name.
//! - `resolve_method_calls` rewrites the calls `infer` resolved (the side
//!   channel is `TypeEnv::method_calls`, keyed by the span of the call).
use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{infer_program_with_env, type_env_of_program, TypeEnv};
use crate::span::Span;

/// Methods of the built-in types: `(type, method)` → the builtin they call with
/// the receiver as first argument. `xs.push(v)` is exactly `list_push(xs, v)`,
/// so every pass that knows the builtin by name keeps working.
pub fn builtin_method(ty: &str, method: &str) -> Option<&'static str> {
    Some(match (ty, method) {
        ("String", "len") => "str_len",
        ("String", "eq") => "str_eq",
        ("String", "contains") => "str_contains",
        ("String", "slice") => "str_slice",
        ("String", "char") => "str_char",
        ("String", "hash") => "str_hash",
        ("String", "concat") => "str_concat",
        ("String", "skip") => "str_skip",
        ("String", "to_int") => "str_as_int",
        ("String", "into_raw") => "str_into_raw",
        ("String", "index_of") => "str_index_of",
        ("String", "index_from") => "str_index_from",
        ("String", "dup") => "strdup",
        ("String", "clone") => "strdup",
        ("List", "clone") => "list_clone",
        ("Dict", "clone") => "dict_clone",
        ("Bytes", "clone") => "bytes_clone",
        ("Int", "clone") => "clone_copy",
        ("Float", "clone") => "clone_copy",
        ("Bool", "clone") => "clone_copy",
        ("Symbol", "clone") => "clone_copy",
        ("Symbol", "to_str") => "symbol_name",
        ("List", "len") => "list_len",
        ("List", "push") => "list_push",
        ("List", "get") => "list_get",
        ("List", "get_mut") => "list_get_mut",
        ("List", "set") => "list_set",
        ("List", "pop") => "list_pop",
        ("Dict", "get") => "dict_get",
        ("Dict", "at") => "dict_at",
        ("Dict", "at_mut") => "dict_at_mut",
        ("Dict", "put") => "dict_put",
        ("Dict", "has") => "dict_has",
        ("Dict", "len") => "dict_len",
        ("Dict", "remove") => "dict_remove",
        ("Dict", "clear") => "dict_clear",
        ("Dict", "keys") => "dict_keys",
        ("Dict", "values") => "dict_values",
        ("Dict", "copy") => "dict_clone",
        ("Dict", "pop") => "dict_pop",
        ("Dict", "setdefault") => "dict_setdefault",
        ("Dict", "update") => "dict_update",
        ("Bytes", "len") => "bytes_len",
        ("Bytes", "get_u8") => "bytes_get_u8",
        ("Bytes", "get_u16") => "bytes_get_u16",
        ("Bytes", "get_u32") => "bytes_get_u32",
        ("Bytes", "get_i64") => "bytes_get_i64",
        ("Bytes", "set_u8") => "bytes_set_u8",
        ("Bytes", "set_u16") => "bytes_set_u16",
        ("Bytes", "set_u32") => "bytes_set_u32",
        ("Bytes", "set_i64") => "bytes_set_i64",
        ("Bytes", "fill") => "bytes_fill",
        ("Bytes", "copy") => "bytes_copy",
        ("Bytes", "ptr") => "bytes_ptr",
        ("Bytes", "leak") => "bytes_leak",
        ("Bytes", "to_str") => "bytes_to_str",
        ("Bytes", "write_str") => "str_bytes_copy",
        ("Int", "to_str") => "int_to_str",
        ("Int", "to_float") => "int_to_float",
        ("Float", "to_int") => "float_to_int",
        ("Float", "to_str") => "f64_bits_to_str",
        ("Float", "sqrt") => "float_sqrt",
        ("Float", "abs") => "float_abs",
        ("Float", "floor") => "float_floor",
        ("Float", "ceil") => "float_ceil",
        ("Float", "sin") => "float_sin",
        ("Float", "cos") => "float_cos",
        ("Float", "tan") => "float_tan",
        ("Float", "exp") => "float_exp",
        ("Float", "log") => "float_log",
        ("Float", "pow") => "float_pow",
        // SPEC «Hilos».
        ("Thread", "join") => "thread_join",
        ("Semaphore", "acquire") => "sem_acquire",
        ("Semaphore", "try_acquire") => "sem_try_acquire",
        ("Semaphore", "release") => "sem_release",
        ("Channel", "send") => "chan_send",
        ("Channel", "recv") => "chan_recv",
        ("Channel", "close") => "chan_close",
        ("Mutex", "enter") => "mutex_enter",
        ("Mutex", "leave") => "mutex_leave",
        _ => return None,
    })
}

/// `builtin_method` for a call with `nargs` arguments (receiver excluded): `d.get(k, v)` and
/// `d.pop(k, v)` take a default (subplan python-dictionaries P6).
pub fn builtin_method_n(ty: &str, method: &str, nargs: usize) -> Option<&'static str> {
    match (ty, method, nargs) {
        ("Dict", "get", 2) => Some("dict_get_or"),
        ("Dict", "pop", 2) => Some("dict_pop_or"),
        _ => builtin_method(ty, method),
    }
}

/// Does the program contain a call of the form `expr.name(…)`? Those are the
/// only calls that need resolving, whether the method is user-defined or a
/// built-in one (`xs.push(v)`).
/// Constructors of the built-in types, `Type.name(args)`: the builtin they
/// call and how many type arguments they take (`List.new[Int]()`).
pub fn builtin_static(ty: &str, name: &str) -> Option<(&'static str, usize)> {
    Some(match (ty, name) {
        ("List", "new") => ("list_new", 1),
        ("Dict", "new") => ("dict_new", 2),
        ("Bytes", "new") => ("bytes_new", 0),
        ("String", "from_char") => ("char_to_str", 0),
        ("Bytes", "view_mem") => ("bytes_view_mem", 0),
        ("Semaphore", "new") => ("sem_new", 0),
        ("Channel", "new") => ("chan_new", 1),
        ("Mutex", "new") => ("mutex_new", 0),
        ("Symbol", "from") => ("symbol_from", 0),
        _ => return None,
    })
}

pub fn has_field_calls(prog: &Program) -> bool {
    fn blk(b: &Block) -> bool {
        b.stmts.iter().any(|st| match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Break { .. } => false,
            Stmt::Let { init, .. } => ex(init),
            Stmt::Expr(e) => ex(e),
            Stmt::Assign { target, value, .. } => ex(target) || ex(value),
            Stmt::Return { value, .. } => value.as_ref().is_some_and(ex),
            Stmt::While { cond, body, .. } => ex(cond) || blk(body),
        }) || b.tail.as_deref().is_some_and(ex)
    }
    fn ex(e: &Expr) -> bool {
        match e {
            Expr::Call { func, args, .. } => {
                matches!(**func, Expr::Field { .. }) || ex(func) || args.iter().any(ex)
            }
            Expr::Field { base, .. } => ex(base),
            Expr::Binary { left, right, .. } => ex(left) || ex(right),
            Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => ex(expr),
            Expr::Block(b) => blk(b),
            Expr::On { body, .. } => blk(body),
            Expr::TensorLit { rows, .. } => rows.iter().flatten().any(ex),
            Expr::Match { scrutinee, arms, .. } => ex(scrutinee) || arms.iter().any(|a| ex(&a.body)),
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                ex(cond)
                    || blk(then_block)
                    || elsifs.iter().any(|a| ex(&a.cond) || blk(&a.body))
                    || else_block.as_ref().is_some_and(blk)
            }
            Expr::Lambda { body, .. } => ex(body),
            _ => false,
        }
    }
    prog.items.iter().any(|i| matches!(i, Item::Fn(f) if blk(&f.body)))
}

pub fn has_methods(prog: &Program) -> bool {
    prog.items
        .iter()
        .any(|i| matches!(i, Item::Fn(f) if f.receiver.is_some()))
}

/// `method T.m` → `fn T__m(self: &T, …)` by default; `static T.m` → `fn T__m(…)`;
/// `init T` → `fn T__new(…) -> T`. Generic struct instance and static methods
/// inherit the receiver's type parameters; init still requires a non-generic receiver.
pub(crate) fn primitive_protocol_receiver(name: &str) -> bool {
    matches!(name, "Int" | "String" | "Bool" | "Float" | "Symbol" | "Bytes")
}

pub fn desugar_method_defs(prog: &mut Program) -> DiagResult<()> {
    // Primitive extensions must be required by a protocol defined in this
    // module and explicitly claimed here. Do not permit arbitrary extensions.
    let mut primitive_methods = HashSet::new();
    for item in &prog.items {
        let Item::Impl(imp) = item else { continue };
        let Type::Named { name, args, .. } = &imp.target else { continue };
        if !args.is_empty() || !primitive_protocol_receiver(name) { continue; }
        for claim in &imp.protocols {
            for item in &prog.items {
                let Item::Protocol(protocol) = item else { continue };
                if protocol.name != claim.name { continue; }
                for method in &protocol.methods {
                    if !method.is_static && method.body.is_none() {
                        primitive_methods.insert((name.clone(), method.name.clone()));
                    }
                }
            }
        }
    }
    let mut types: HashSet<String> = HashSet::new();
    let mut generic_structs: HashMap<String, (Vec<String>, Vec<GenericBound>)> = HashMap::new();
    let mut fn_names: HashSet<String> = HashSet::new();
    for item in &prog.items {
        match item {
            Item::Struct(s) if s.type_params.is_empty() => {
                types.insert(s.name.clone());
            }
            Item::Struct(s) => {
                generic_structs.insert(s.name.clone(), (s.type_params.clone(), s.generic_bounds.clone()));
            }
            Item::Enum(e) if e.type_params.is_empty() => {
                types.insert(e.name.clone());
            }
            Item::Frame(f) if f.type_params.is_empty() => {
                types.insert(f.name.clone());
            }
            Item::Fn(f) if f.receiver.is_none() => {
                fn_names.insert(f.name.clone());
            }
            _ => {}
        }
    }
    let err = |msg: String, span: Span| Err(vec![Diagnostic::new(ErrorCode::EType, msg, span)]);
    let mut seen: HashSet<String> = HashSet::new();
    for item in &mut prog.items {
        let Item::Fn(f) = item else { continue };
        let Some(recv) = f.receiver.take() else { continue };
        let generic_params = generic_structs.get(&recv);
        let primitive = primitive_protocol_receiver(&recv);
        if primitive && (f.method_kind != MethodKind::Method
            || !primitive_methods.contains(&(recv.clone(), f.name.clone()))
            || builtin_method(&recv, &f.name).is_some()) {
            return err(format!("primitive method `{recv}.{}` must implement a local protocol requirement and cannot replace a builtin", f.name), f.span);
        }
        if !primitive && !types.contains(&recv) && !(generic_params.is_some() && matches!(f.method_kind, MethodKind::Method | MethodKind::Static)) {
            return err(
                format!(
                    "method receiver `{recv}` must be a local struct (generic for instance/static methods), non-generic enum or frame"
                ),
                f.span,
            );
        }
        if recv.contains("__") || f.name.contains("__") {
            return err(
                format!("`__` is reserved: method `{recv}.{}`", f.name),
                f.span,
            );
        }
        let mangled = format!("{recv}__{}", f.name);
        if fn_names.contains(&mangled) || !seen.insert(mangled.clone()) {
            return err(format!("method `{recv}.{}` is already defined", f.name), f.span);
        }
        let receiver_args = if let Some((params, bounds)) = generic_params {
                if params.iter().any(|p| f.type_params.contains(p)) {
                    return err(format!("method type parameter shadows a receiver parameter of `{recv}`"), f.span);
                }
                let mut all = params.clone();
                all.append(&mut f.type_params);
                f.type_params = all;
                let mut inherited = bounds.clone();
                inherited.append(&mut f.generic_bounds);
                f.generic_bounds = inherited;
                params.iter().map(|name| Type::Named {
                    name: name.clone(), args: vec![], span: f.span,
                }).collect()
            } else {
                vec![]
        };
        if f.method_kind == MethodKind::Method {
            let named = Type::Named { name: recv, args: receiver_args, span: f.span };
            let ty = match f.self_ref {
                1 => Type::Ref {
                    mutable: false,
                    lifetime: None,
                    inner: Box::new(named),
                    span: f.span,
                },
                2 => Type::Ref {
                    mutable: true,
                    lifetime: None,
                    inner: Box::new(named),
                    span: f.span,
                },
                _ => named,
            };
            f.params.insert(
                0,
                Param {
                    name: "self".into(),
                    ty,
                    mode: f.self_mode,
                    span: f.span,
                },
            );
        }
        f.name = mangled;
    }
    Ok(())
}

/// Infer `prog` once and rewrite every `p.m(args)` it resolved into
/// `T__m(p, args)`. Errors are left to the regular inference that follows:
/// what resolved before an error is rewritten, the rest keeps its `Call{Field}`
/// and fails there with the real diagnostic.
pub fn resolve_methods(prog: &mut Program, env: &TypeEnv) {
    // Method resolution precedes concrete specialization.
    let mut preliminary = env.clone();
    preliminary.defer_generic_dict_keys = true;
    preliminary.method_calls.borrow_mut().clear();
    let _ = infer_program_with_env(prog, &preliminary);
    let resolved = std::mem::take(&mut *preliminary.method_calls.borrow_mut());
    if resolved.is_empty() {
        return;
    }
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            let _ = block(&mut f.body, &resolved);
        }
    }
}

/// Lower only method calls already checked by inference in this body.
/// Returns true when a method call was rewritten, so specialization can
/// re-infer the newly exposed generic function call in its next round.
pub(crate) fn lower_recorded_calls(f: &mut FnDef, resolved: &Resolved) -> bool {
    block(&mut f.body, resolved)
}

/// Single-file entry: desugar the definitions, then resolve the calls.
pub fn prepare_program(prog: &mut Program) -> DiagResult<()> {
    let protocols = type_env_of_program(prog).protocols;
    crate::protocols::lower_implicit_protocol_parameters(prog, &protocols)?;
    crate::protocols::reject_unenabled_implicit_bounds(prog)?;
    if !has_methods(prog) && !has_field_calls(prog) && !crate::protocols::has_protocols(prog)
        && !crate::mapping_literals::has_literals(prog) && !crate::mapping_literals::has_unions(prog)
        && !crate::mapping_access::has_candidates(prog) {
        crate::specialize::monomorphize_program_preserving(prog)?;
        crate::specialize::specialize_lambdas_program(prog, &|p: &Program| {
            let mut env = type_env_of_program(p);
            env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
            Some(env)
        })?;
        crate::specialize::monomorphize_structs_program(prog)?;
        crate::specialize::finish_monomorphize_program(prog)?;
        crate::specialize::specialize_lambdas_program(prog, &|p: &Program| {
            let mut env = type_env_of_program(p);
            env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
            Some(env)
        })?;
        crate::for_loops::resolve_by_value(prog, &type_env_of_program(prog));
        return Ok(());
    }
    desugar_method_defs(prog)?;
    if crate::protocols::has_protocols(prog) {
        crate::protocols::instantiate_provided(prog);
        let types = type_env_of_program(prog);
        crate::protocols::check_program_protocols(prog, &types)?;
    }
    if crate::mapping_literals::has_literals(prog) || crate::mapping_literals::has_unions(prog) {
        let mut env = type_env_of_program(prog);
        env.consts = crate::consteval::eval_consts(prog, &HashMap::new()).unwrap_or_default();
        crate::mapping_literals::lower(prog, &env)?;
    }
    if crate::mapping_access::has_candidates(prog) {
        let mut env = type_env_of_program(prog);
        env.consts = crate::consteval::eval_consts(prog, &HashMap::new()).unwrap_or_default();
        crate::mapping_access::lower(prog, &env)?;
    }
    if crate::for_loops::has_map_walks(prog) {
        crate::for_loops::lower_map_walks(prog, &type_env_of_program(prog));
    }
    if has_methods(prog) || has_field_calls(prog) {
        resolve_methods(prog, &type_env_of_program(prog));
    }
    crate::specialize::monomorphize_program_preserving(prog)?;
    resolve_methods(prog, &type_env_of_program(prog));
    crate::specialize::specialize_lambdas_program(prog, &|p: &Program| {
        let mut env = type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    crate::specialize::monomorphize_structs_program(prog)?;
    resolve_methods(prog, &type_env_of_program(prog));
    crate::specialize::finish_monomorphize_program(prog)?;
    crate::specialize::specialize_lambdas_program(prog, &|p: &Program| {
        let mut env = type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    crate::for_loops::resolve_by_value(prog, &type_env_of_program(prog));
    Ok(())
}

/// Call span → (`T__m`, whether it was a static call `T.m(…)`).
pub type Resolved = HashMap<(u32, u32), (String, bool)>;

fn block(b: &mut Block, r: &Resolved) -> bool {
    let mut changed = false;
    for st in &mut b.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("inline for is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("for is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("parallel is rewritten before this pass"),
            Stmt::Break { .. } => {}
            Stmt::Let { init, .. } => changed |= expr(init, r),
            Stmt::Expr(e) => changed |= expr(e, r),
            Stmt::Assign { target, value, .. } => {
                changed |= expr(target, r);
                changed |= expr(value, r);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    changed |= expr(v, r);
                }
            }
            Stmt::While { cond, body, .. } => {
                changed |= expr(cond, r);
                changed |= block(body, r);
            }
        }
    }
    if let Some(t) = &mut b.tail {
        changed |= expr(t, r);
    }
    changed
}

fn expr(e: &mut Expr, r: &Resolved) -> bool {
    match e {
        Expr::Call { func, args, span, .. } => {
            let mut changed = expr(func, r);
            for a in args.iter_mut() {
                changed |= expr(a, r);
            }
            if let (Expr::Field { base, .. }, Some((name, is_static))) =
                (&mut **func, r.get(&(span.start, span.end)))
            {
                let mut name = name.clone();
                if !*is_static {
                    let mut recv = std::mem::replace(
                        &mut **base,
                        Expr::Bool { value: false, span: *span },
                    );
                    // A mutable List.get is represented by list_get with a mutable borrow.
                    if name == "list_get_mut" {
                        name = "list_get".to_string();
                        if !matches!(recv, Expr::Unary { op: UnOp::RefMut, .. }) {
                            let sp = recv.span();
                            recv = Expr::Unary { op: UnOp::RefMut, expr: Box::new(recv), span: sp };
                        }
                    }
                    args.insert(0, recv);
                }
                **func = Expr::Ident { name, span: *span };
                changed = true;
            }
            changed
        }
        Expr::Field { base, .. } => expr(base, r),
        Expr::Binary { left, right, .. } => expr(left, r) | expr(right, r),
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. } => expr(inner, r),
        Expr::Block(b) => block(b, r),
        Expr::Lambda { body, .. } => expr(body, r),
        Expr::On { body, .. } => block(body, r),
        Expr::TensorLit { rows, .. } => {
            let mut changed = false;
            for row in rows {
                for c in row {
                    changed |= expr(c, r);
                }
            }
            changed
        }
        Expr::Match { scrutinee, arms, .. } => {
            let mut changed = expr(scrutinee, r);
            for arm in arms {
                changed |= expr(&mut arm.body, r);
            }
            changed
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            let mut changed = expr(cond, r) | block(then_block, r);
            for arm in elsifs {
                changed |= expr(&mut arm.cond, r);
                changed |= block(&mut arm.body, r);
            }
            if let Some(b) = else_block {
                changed |= block(b, r);
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
mod generic_receiver_tests {
    use super::*;

    #[test]
    fn generic_instance_method_inherits_receiver_parameters() {
        let mut p = crate::parser::parse("struct Store[K, V]\n    key: K\n    value: V\nmethod Store.read(&self) -> &V\n    &self.value\n").unwrap();
        desugar_method_defs(&mut p).unwrap();
        let method = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "Store__read" => Some(f),
            _ => None,
        }).unwrap();
        assert_eq!(method.type_params, vec!["K".to_string(), "V".to_string()]);
        assert!(matches!(&method.params[0].ty, Type::Ref { mutable: false, inner, .. }
            if matches!(inner.as_ref(), Type::Named { name, args, .. }
                if name == "Store" && args.len() == 2)));
    }

    #[test]
    fn generic_static_inherits_parameters_without_receiver() {
        let mut p = crate::parser::parse("struct Store[V]\n    value: V\nstatic Store.zero() -> Int\n    0\n").unwrap();
        desugar_method_defs(&mut p).unwrap();
        let method = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "Store__zero" => Some(f),
            _ => None,
        }).unwrap();
        assert_eq!(method.type_params, vec!["V".to_string()]);
        assert!(method.params.is_empty());
        assert_eq!(method.method_kind, MethodKind::Static);
    }
}

#[cfg(test)]
mod generic_receiver_bound_tests {
    use super::*;
    #[test]
    fn instance_and_static_methods_inherit_receiver_bounds() {
        let mut p = crate::parser::parse_with_generic_bounds("struct Store[K: Ord, V]\n    key: K\n    value: V\nmethod Store.read(&self) -> Int\n    42\nstatic Store.zero() -> Int\n    0\n").unwrap();
        desugar_method_defs(&mut p).unwrap();
        for item in &p.items {
            if let Item::Fn(f) = item {
                assert_eq!(f.type_params, vec!["K", "V"]);
                assert_eq!(f.generic_bounds.len(), 1);
                assert_eq!(f.generic_bounds[0].parameter, "K");
                assert_eq!(f.generic_bounds[0].protocols[0].name, "Ord");
            }
        }
    }
}
