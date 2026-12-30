//! Monomorphization (SPEC «Tipos»: genéricos → monomorfización).
//!
//! A call to a generic `fn g[T, …]` whose argument types bind every type
//! parameter to a concrete type gets its own copy `g__<tipos>` with the type
//! parameters replaced, and the call is renamed to it. Copies can call other
//! generics, so the pass iterates until no call changes. The generic original
//! is then removed: every later pass (effects, ownership, drops, lowering)
//! sees only concrete types, and no two functions share spans.
//!
//! All or nothing per generic: if some call of `g` cannot be specialized
//! (an argument of unknown type, a tensor, a call from another module) `g`
//! stays erased, as before this pass, and none of its calls is rewritten.
//!
//! Runs after `methods::resolve_methods` and before the regular inference.
use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{infer_program_with_env, TypeEnv};
use crate::span::Span;

/// (calling fn, call span start, call span end) → (callee, type arguments).
pub type GenericCalls = HashMap<(String, u32, u32), (String, Option<Vec<Type>>)>;

/// The type parameters of `f` that are types (not lifetimes).
pub fn type_params_of(f: &FnDef) -> Vec<String> {
    f.type_params.iter().filter(|p| !p.starts_with('\'')).cloned().collect()
}

/// Called by inference at each call of a user fn with its argument types.
/// Returns the call's result type with the bound type parameters substituted
/// (unbound ones are `Unknown`), or `None` when `callee` is not generic.
pub fn record_generic_call(types: &TypeEnv, callee: &FnDef, arg_tys: &[Type], span: Span) -> Option<Type> {
    let tps = type_params_of(callee);
    if tps.is_empty() {
        return None;
    }
    let mut binds: HashMap<String, Type> = HashMap::new();
    for (p, a) in callee.params.iter().zip(arg_tys) {
        bind(&p.ty, a, &tps, &mut binds);
    }
    let args: Option<Vec<Type>> = tps
        .iter()
        .map(|t| binds.get(t).filter(|ty| concrete_in_caller(types, ty)).cloned())
        .collect();
    let caller = types.current_fn.borrow().clone();
    types
        .generic_calls
        .borrow_mut()
        .insert((caller, span.start, span.end), (callee.name.clone(), args));
    let unknown = Type::Named { name: "Unknown".into(), args: vec![], span };
    let sub: HashMap<String, Type> = tps
        .iter()
        .map(|t| (t.clone(), binds.get(t).cloned().unwrap_or_else(|| unknown.clone())))
        .collect();
    Some(subst(&callee.ret, &sub))
}

/// Record a call whose generic arguments were supplied explicitly. Unlike
/// argument inference, this also handles zero-argument generic factories.
pub fn record_explicit_generic_call(types: &TypeEnv, callee: &FnDef, args: &[Type], span: Span) -> Type {
    let tps = type_params_of(callee);
    debug_assert_eq!(tps.len(), args.len());
    let sub: HashMap<String, Type> = tps.into_iter().zip(args.iter().cloned()).collect();
    let concrete = args.iter().all(|t| concrete_in_caller(types, t)).then(|| args.iter().map(strip_span).collect());
    let caller = types.current_fn.borrow().clone();
    types.generic_calls.borrow_mut().insert(
        (caller, span.start, span.end), (callee.name.clone(), concrete));
    subst(&callee.ret, &sub)
}

/// The concrete types `actual` gives the parameters `tps` through `decl`, in `tps` order; `None`
/// when one stays unfixed or is not concrete.
pub fn bind_all(decl: &[Type], actual: &[Type], tps: &[String]) -> Option<Vec<Type>> {
    let mut binds: HashMap<String, Type> = HashMap::new();
    for (d, a) in decl.iter().zip(actual) {
        bind(d, a, tps, &mut binds);
    }
    tps.iter().map(|t| binds.get(t).filter(|ty| is_concrete(ty)).cloned()).collect()
}

/// Validate a call before recording a specialization, including unused bounds.
pub(crate) fn validate_generic_call_bounds(
    types: &TypeEnv, callee: &FnDef, actual: &[Type], explicit: bool, span: Span, caller_name: &str,
) -> DiagResult<()> {
    if callee.generic_bounds.is_empty() { return Ok(()); }
    let params = type_params_of(callee);
    let sub: HashMap<String, Type> = if explicit {
        params.into_iter().zip(actual.iter().cloned()).collect()
    } else {
        let decl: Vec<Type> = callee.params.iter().map(|p| p.ty.clone()).collect();
        bind_partial(&decl, actual, &params)
    };
    for bound in &callee.generic_bounds {
        if !sub.contains_key(&bound.parameter) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("cannot infer type argument for constrained parameter {}", bound.parameter),
                span,
            )]);
        }
    }
    if let Some(caller) = types.fn_def(caller_name) {
        return crate::protocols::validate_bounds_in_scope(types, &callee.generic_bounds,
            &sub, &caller.type_params, &caller.generic_bounds, span);
    }
    crate::protocols::validate_concrete_bounds(types, &callee.generic_bounds, &sub, span)
}

pub(crate) fn bind_partial(decl: &[Type], actual: &[Type], tps: &[String]) -> HashMap<String, Type> {
    let mut binds = HashMap::new();
    for (d, a) in decl.iter().zip(actual) {
        bind(d, a, tps, &mut binds);
    }
    binds
}

fn bind(decl: &Type, actual: &Type, tps: &[String], out: &mut HashMap<String, Type>) {
    match (decl, actual) {
        (Type::Named { name, args, .. }, _) if args.is_empty() && tps.contains(name) => {
            if !out.contains_key(name) && !is_unknown(actual) {
                out.insert(name.clone(), strip_span(actual));
            }
        }
        (Type::Named { name: a, args: aa, .. }, Type::Named { name: b, args: ba, .. })
            if a == b && aa.len() == ba.len() =>
        {
            for (x, y) in aa.iter().zip(ba) {
                bind(x, y, tps, out);
            }
        }
        // A later graph pass can receive the already materialized struct
        // while a generic helper still declares its template application.
        // Recover the original arguments from the instance registry, never
        // by splitting a mangled name (underscores are valid identifiers).
        (Type::Named { name: a, args: aa, .. }, Type::Named { name: b, args: ba, .. })
            if !aa.is_empty() && ba.is_empty() =>
        {
            if let Some((origin, args)) = INSTANCE_ORIGINS.with(|m| m.borrow().get(b).cloned()) {
                if origin == *a && args.len() == aa.len() {
                    for (d, v) in aa.iter().zip(&args) {
                        bind(d, v, tps, out);
                    }
                }
            }
        }
        (Type::Qualified { name: a, args: aa, .. }, Type::Qualified { name: b, args: ba, .. })
            if a == b && aa.len() == ba.len() =>
        {
            for (x, y) in aa.iter().zip(ba) {
                bind(x, y, tps, out);
            }
        }
        (Type::Ref { inner: d, .. }, Type::Ref { inner: a, .. }) => bind(d, a, tps, out),
        // `&T` receiving a value (auto-reference of a receiver): bind through it.
        (Type::Ref { inner: d, .. }, a) => bind(d, a, tps, out),
        (Type::Fn { params: dp, ret: dr, .. }, Type::Fn { params: ap, ret: ar, .. }) if dp.len() == ap.len() => {
            for (d, a) in dp.iter().zip(ap) { bind(d, a, tps, out); }
            bind(dr, ar, tps, out);
        }
        _ => {}
    }
}

/// `Unknown` anywhere in `t`.
pub fn mentions_unknown(t: &Type) -> bool {
    match t {
        Type::Named { name, args, .. } => name == "Unknown" || args.iter().any(mentions_unknown),
        Type::Qualified { args, .. } => args.iter().any(mentions_unknown),
        Type::Ref { inner, .. } => mentions_unknown(inner),
        Type::Array(a) => mentions_unknown(&a.element),
        _ => false,
    }
}

fn is_unknown(t: &Type) -> bool {
    matches!(t, Type::Named { name, .. } if name == "Unknown")
}

/// A type that can name a copy: no `Unknown` anywhere, no tensor or function.
fn is_concrete(t: &Type) -> bool {
    match t {
        Type::Named { name, args, .. } => name != "Unknown" && args.iter().all(is_concrete),
        Type::Qualified { args, .. } => args.iter().all(is_concrete),
        Type::Ref { inner, .. } => is_concrete(inner),
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
    }
}

/// A named caller parameter is symbolic, even if its spelling happens to
/// match a real type. Do not generate a concrete specialization for it.
pub(crate) fn concrete_in_caller(env: &TypeEnv, ty: &Type) -> bool {
    fn mentions_parameter(t: &Type, params: &[String]) -> bool {
        match t {
            Type::Named { name, args, .. } => (args.is_empty() && params.contains(name))
                || args.iter().any(|a| mentions_parameter(a, params)),
            Type::Qualified { args, .. } => args.iter().any(|a| mentions_parameter(a, params)),
            Type::Ref { inner, .. } => mentions_parameter(inner, params),
            Type::Fn { params: ps, ret, .. } => ps.iter().any(|a| mentions_parameter(a, params))
                || mentions_parameter(ret, params),
            _ => false,
        }
    }
    let caller = env.current_fn.borrow();
    is_concrete(ty) && !env.fn_def(caller.as_str())
        .is_some_and(|f| mentions_parameter(ty, &f.type_params))
}

fn strip_span(t: &Type) -> Type {
    let s = Span::default();
    match t {
        Type::Named { name, args, .. } => {
            Type::Named { name: name.clone(), args: args.iter().map(strip_span).collect(), span: s }
        }
        Type::Qualified { qual, name, args, .. } => Type::Qualified {
            qual: qual.clone(),
            name: name.clone(),
            args: args.iter().map(strip_span).collect(),
            span: s,
        },
        Type::Ref { mutable, lifetime, inner, .. } => Type::Ref {
            mutable: *mutable,
            lifetime: lifetime.clone(),
            inner: Box::new(strip_span(inner)),
            span: s,
        },
        Type::Array(a) => Type::Array(FixedArrayTemplate { element: Box::new(strip_span(&a.element)), length: a.length.clone(), span: s }),
        other => other.clone(),
    }
}

/// `List[Int]` → `List_Int`, `&String` → `ref_String`.
fn mangle_ty(t: &Type) -> String {
    match t {
        Type::Named { name, args, .. } => {
            let mut s = name.clone();
            for a in args {
                s.push('_');
                s.push_str(&mangle_ty(a));
            }
            s
        }
        Type::Qualified { qual, name, args, .. } => {
            let mut s = format!("{qual}_{name}");
            for a in args {
                s.push('_');
                s.push_str(&mangle_ty(a));
            }
            s
        }
        Type::Ref { mutable, inner, .. } => {
            format!("{}_{}", if *mutable { "mut" } else { "ref" }, mangle_ty(inner))
        }
        Type::Array(a) => {
            let length = match &a.length {
                FixedArrayLength::Literal(n) => format!("n{n}"),
                FixedArrayLength::Parameter(p) => format!("p{}_{}", p.len(), p),
            };
            format!("Array_{}_{}", mangle_ty(&a.element), length)
        }
        Type::Tensor { .. } | Type::Fn { .. } => "x".into(),
    }
}

/// Copy name: `g__Int_String`.
pub fn mangled_name(callee: &str, args: &[Type]) -> String {
    let parts: Vec<String> = args.iter().map(mangle_ty).collect();
    format!("{callee}__{}", parts.join("_"))
}

/// A generic method on `G[K, ...]` is emitted beside its concrete receiver:
/// `G__String_Int__get`, not `G__get__String_Int`. Mapping protocol
/// lowering and ordinary method resolution use the concrete receiver name.
/// Concrete symbol for a method of a monomorphized generic receiver.
pub(crate) fn specialized_receiver_method_name(receiver: &str, method: &str, args: &[Type]) -> String {
    let receiver_args = args.iter().map(mangle_ty).collect::<Vec<_>>().join("_");
    format!("{receiver}__{receiver_args}__{method}")
}

fn specialized_name(g: &FnDef, args: &[Type], env: &TypeEnv) -> String {
    let Some((receiver, method)) = g.name.rsplit_once("__") else {
        return mangled_name(&g.name, args);
    };
    let Some(def) = env.structs.get(receiver) else {
        return mangled_name(&g.name, args);
    };
    let receiver_params: Vec<&String> = def.type_params.iter()
        .filter(|p| !p.starts_with('\'')).collect();
    let fn_params = type_params_of(g);
    let n = receiver_params.len();
    if n == 0 || args.len() < n || fn_params.len() < n
        || !receiver_params.iter().zip(fn_params.iter()).all(|(a, b)| *a == b) {
        return mangled_name(&g.name, args);
    }
    let receiver_args = args[..n].iter().map(mangle_ty).collect::<Vec<_>>().join("_");
    let mut name = format!("{receiver}__{receiver_args}__{method}");
    if args.len() > n {
        let extra = args[n..].iter().map(mangle_ty).collect::<Vec<_>>().join("_");
        name.push_str("__");
        name.push_str(&extra);
    }
    name
}

/// What one module's monomorphization sees of the rest of the graph.
#[derive(Default)]
pub struct MonoCtx {
    /// Generic fns of the other modules that this one can call, by final name.
    pub externals: HashMap<String, FnDef>,
    /// Copies already made in the module that defines their generic (so visible wherever the
    /// generic is): (generic, mangled types) → copy name. A call that needs one of them calls it.
    pub existing: HashMap<(String, Vec<String>), String>,
    /// Every fn name of the graph, copies included: a new copy takes a free one.
    pub taken: HashSet<String>,
    /// Remove the generic originals at the end (a single file); a graph sweeps them later
    /// (`sweep_generics`), once every module had its calls renamed.
    pub remove_originals: bool,
}

/// Single-file entry (`methods::prepare_program`).
pub fn monomorphize_program(prog: &mut Program) -> DiagResult<()> {
    let mut ctx = MonoCtx { remove_originals: true, ..Default::default() };
    monomorphize(prog, &mut ctx, &|p: &Program| {
        let mut env = crate::infer::type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    Ok(())
}

/// First single-file pass: keep generic originals until struct monomorphization
/// has emitted concrete receiver methods whose bodies may call generic helpers.
pub fn monomorphize_program_preserving(prog: &mut Program) -> DiagResult<()> {
    let mut ctx = MonoCtx { remove_originals: false, ..Default::default() };
    monomorphize(prog, &mut ctx, &|p: &Program| {
        let mut env = crate::infer::type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    Ok(())
}

/// Final single-file pass after struct monomorphization. It specializes calls
/// newly exposed by concrete receiver methods and only then removes templates.
pub fn finish_monomorphize_program(prog: &mut Program) -> DiagResult<()> {
    let mut ctx = MonoCtx { remove_originals: true, ..Default::default() };
    monomorphize(prog, &mut ctx, &|p: &Program| {
        let mut env = crate::infer::type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    Ok(())
}

/// Specializes the generic calls of `prog` (its own generics and `ctx.externals`). Returns the
/// copies made of its own generics, for `ctx.existing` of the modules that import it.
pub fn monomorphize(
    prog: &mut Program,
    ctx: &mut MonoCtx,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<Vec<((String, Vec<String>), String)>> {
    let has_generic = prog
        .items
        .iter()
        .any(|i| matches!(i, Item::Fn(f) if !type_params_of(f).is_empty()));
    let names = called_names(prog);
    let calls_external = ctx.externals.keys().any(|g| names.contains(g));
    if !has_generic && !calls_external {
        return Ok(Vec::new());
    }
    // A program that does not type-check as written keeps its errors for the
    // regular inference, which reports them in order.
    let Some(mut env) = make_env(prog) else { return Ok(Vec::new()) };
    env.defer_generic_dict_keys = true;
    if infer_program_with_env(prog, &env).is_err() {
        return Ok(Vec::new());
    }
    let mut erased: HashSet<String> = HashSet::new();
    loop {
        let mut p = prog.clone();
        let mut taken = ctx.taken.clone();
        match run(&mut p, &erased, ctx, &mut taken, make_env)? {
            Outcome::Done(made) => {
                *prog = p;
                ctx.taken = taken;
                return Ok(made);
            }
            Outcome::Erase(g) => {
                if !erased.insert(g) {
                    return Ok(Vec::new());
                }
            }
            Outcome::Abort => return Ok(Vec::new()),
        }
    }
}

/// Lift callbacks passed to `fn(…)` parameters and make one callee copy per lambda.
/// The pass runs after generic instantiation, while the AST still carries lambdas.
pub fn specialize_lambdas_program(
    prog: &mut Program,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<()> {
    specialize_lambdas_inner(prog, make_env, false)
}

pub(crate) fn specialize_lambdas_graph(
    prog: &mut Program,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<()> {
    specialize_lambdas_inner(prog, make_env, true)
}

fn specialize_lambdas_inner(
    prog: &mut Program,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
    preserve_originals: bool,
) -> DiagResult<()> {
    let Some(env) = make_env(prog) else { return Ok(()) };
    let Ok(inferred) = infer_program_with_env(prog, &env) else { return Ok(()) };
    let entries: HashMap<String, Vec<crate::typed::ExprTypeEntry>> = inferred
        .expr_types_by_fn
        .into_iter()
        .map(|(f, es)| (f.name, es))
        .collect();
    let defs = env.fn_defs.clone();
    let mut calls = Vec::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            let mut local_lambdas = HashMap::new();
            let mut body = f.body.clone();
            walk_block(&mut body, &mut |_| {}, &mut |st| match st {
                Stmt::Let { name, init, .. } if matches!(init, Expr::Lambda { .. }) => {
                    local_lambdas.insert(name.clone(), init.clone());
                }
                Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } if matches!(value, Expr::Lambda { .. }) => {
                    local_lambdas.insert(name.clone(), value.clone());
                }
                _ => {}
            });
            let mut body = f.body.clone();
            walk_block(&mut body, &mut |e| {
                let Expr::Call { func, args, span, .. } = e else { return };
                let Expr::Ident { name, .. } = func.as_ref() else { return };
                let Some(def) = defs.get(name) else { return };
                for (i, (arg, param)) in args.iter().zip(&def.params).enumerate() {
                    let callback = match arg {
                        Expr::Lambda { .. } => Some(arg.clone()),
                        Expr::Ident { name, .. } => local_lambdas.get(name).cloned(),
                        _ => None,
                    };
                    if let (Some(callback), Type::Fn { .. }) = (callback, &param.ty) {
                        calls.push((f.name.clone(), *span, name.clone(), i, callback));
                    }
                }
            }, &mut |_| {});
        }
    }
    let callback_fns: HashSet<String> = defs.iter().filter_map(|(name, f)| {
        f.params.iter().any(|p| matches!(p.ty, Type::Fn { .. })).then(|| name.clone())
    }).collect();
    if calls.is_empty() {
        if !preserve_originals {
            prog.items.retain(|item| !matches!(item, Item::Fn(f) if callback_fns.contains(&f.name)));
        }
        return Ok(())
    }

    // The call order is the source order, with a per-callee suffix just like generic copies.
    let mut used: HashSet<String> = prog.items.iter().filter_map(|i| match i {
        Item::Fn(f) => Some(f.name.clone()), _ => None,
    }).collect();
    let mut serials: HashMap<String, usize> = HashMap::new();
    let mut generated = Vec::new();
    let mut rewrites = Vec::new();
    for (caller, at, callee, callback_i, lambda) in calls {
        let Some(def) = defs.get(&callee) else { continue };
        let Some(Type::Fn { params: lambda_params, ret: lambda_ret, effects: declared_fx, .. }) =
            def.params.get(callback_i).map(|p| &p.ty) else { continue };
        let Expr::Lambda { params, body, span: lambda_span } = lambda else { continue };
        if params.len() != lambda_params.len() { continue }
        let local_entries = entries.get(&caller).cloned().unwrap_or_default();
        let captures = lambda_captures(&body, &params, &local_entries, &env);
        if let Some(at) = lambda_writes_capture(&body, &captures) {
            return Err(vec![crate::diag::Diagnostic::new(
                crate::diag::ErrorCode::EBorrow,
                "cannot assign to a captured value while it is shared-borrowed",
                at,
            )]);
        }
        let n = serials.entry(callee.clone()).or_default();
        let copy_name = fresh_specialized_name(&format!("{callee}__s{n}"), &mut used);
        *n += 1;
        let caller_n = serials.entry(format!("{caller}__lam")).or_default();
        let lambda_name = fresh_specialized_name(&format!("{caller}__lam{caller_n}"), &mut used);
        *caller_n += 1;

        let cap_params: Vec<Param> = captures.iter().map(|c| Param {
            name: c.param.clone(), ty: c.param_ty.clone(), mode: ParamMode::Inferred, span: c.span,
        }).collect();
        let mut lifted_body = (*body).clone();
        rename_captured_names(&mut lifted_body, &captures);
        let lambda_block = match lifted_body {
            Expr::Block(b) => b,
            e => Block { stmts: Vec::new(), tail: Some(Box::new(e)), span: lambda_span },
        };
        let helper_fx = if declared_fx.is_empty() {
            let mut effect_program = prog.clone();
            let mut effect_names: HashSet<String> = effect_program.items.iter().filter_map(|i| match i {
                Item::Fn(f) => Some(f.name.clone()), _ => None,
            }).collect();
            for f in env.fn_defs.values() {
                if effect_names.insert(f.name.clone()) { effect_program.items.push(Item::Fn(f.clone())); }
            }
            crate::effects::required_effects_for_typed_block(&lambda_block, &[&effect_program], &local_entries)
        } else { declared_fx.clone() };
        let lifted = FnDef {
            name: lambda_name.clone(), receiver: None, self_mode: ParamMode::Inferred,
            self_ref: 0, method_kind: MethodKind::Method, type_params: Vec::new(),
            generic_bounds: Vec::new(),
            params: cap_params.iter().cloned().chain(params.iter().zip(lambda_params).map(|(name, ty)| Param {
                name: name.clone(), ty: ty.clone(), mode: ParamMode::Inferred, span: lambda_span,
            })).collect(),
            ret: (**lambda_ret).clone(), effects: helper_fx.clone(), body: lambda_block,
            no_heap: false, arena: false, deprecated: None, extern_sym: None, span: lambda_span,
        };

        let mut copy = def.clone();
        copy.name = copy_name.clone();
        let callback_name = copy.params[callback_i].name.clone();
        copy.params.remove(callback_i);
        copy.params.extend(cap_params.clone());
        replace_callback_calls(&mut copy.body, &callback_name, &lambda_name, &captures);
        for fx in &helper_fx {
            if !copy.effects.contains(fx) { copy.effects.push(fx.clone()); }
        }
        inline_forwarded_callbacks(&mut copy.body, &callback_name, &lambda_name, &captures, &defs, &mut copy.effects, &mut used, 0);

        let cap_args: Vec<Expr> = captures.iter().map(|c| {
            let id = Expr::Ident { name: c.source.clone(), span: c.span };
            if c.by_value { id } else { Expr::Unary { op: UnOp::Ref, expr: Box::new(id), span: c.span } }
        }).collect();
        rewrites.push((caller, at, callee, callback_i, copy_name, cap_args));
        generated.push((def.name.clone(), lifted));
        generated.push((def.name.clone(), copy));
    }

    for item in &mut prog.items {
        let Item::Fn(f) = item else { continue };
        let rs: Vec<_> = rewrites.iter().filter(|r| r.0 == f.name).cloned().collect();
        if rs.is_empty() { continue }
        walk_block(&mut f.body, &mut |e| {
            let Expr::Call { func, args, span, .. } = e else { return };
            let Expr::Ident { name, .. } = func.as_mut() else { return };
            if let Some((_, _, original, cb_i, specialized, captures)) = rs.iter().find(|r| r.1 == *span && r.2 == *name) {
                *name = specialized.clone();
                if *cb_i < args.len() { args.remove(*cb_i); }
                args.extend(captures.clone());
                let _ = original;
            }
        }, &mut |_| {});
    }
    // The unspecialized callback body is checked above but cannot be lowered: a function value
    // has no runtime representation in this language.
    if !preserve_originals {
        prog.items.retain(|item| !matches!(item, Item::Fn(f) if callback_fns.contains(&f.name)));
    }
    let stride = max_span_end(prog) as u64 + 1;
    for (i, (_, mut f)) in generated.into_iter().enumerate() {
        shift_spans(&mut f, span_base(stride, i as u64 + 1));
        prog.items.push(Item::Fn(f));
    }
    if let Some(final_env) = make_env(prog) {
        infer_program_with_env(prog, &final_env)?;
    }
    Ok(())
}

#[derive(Clone)]
struct LambdaCapture { source: String, param: String, param_ty: Type, by_value: bool, span: Span }

fn fresh_specialized_name(base: &str, used: &mut HashSet<String>) -> String {
    let mut name = base.to_string();
    while !used.insert(name.clone()) { name.push('_'); }
    name
}

fn lambda_captures(
    body: &Expr,
    params: &[String],
    entries: &[crate::typed::ExprTypeEntry],
    env: &TypeEnv,
) -> Vec<LambdaCapture> {
    let mut locals = HashSet::new();
    let mut callees = HashSet::new();
    let mut bound = Vec::new();
    let mut ordered = Vec::new();
    let mut copy = body.clone();
    walk_expr(&mut copy, &mut |e| {
        if let Expr::Call { func, .. } = e {
            if let Expr::Ident { name, .. } = func.as_ref() { callees.insert(name.clone()); }
        }
        // What a pattern of the body binds is the lambda's own, as in Rust.
        if let Expr::Match { arms, .. } = e {
            for arm in arms.iter() { crate::borrowck::pattern_names(&arm.pattern, &mut bound); }
        }
    }, &mut |s| {
        if let Stmt::Let { name, .. } = s { locals.insert(name.clone()); }
    });
    locals.extend(bound);
    let mut seen = HashSet::new();
    let mut copy = body.clone();
    walk_expr(&mut copy, &mut |e| {
        if let Expr::Ident { name, span } = e {
            if seen.insert(name.clone()) { ordered.push((name.clone(), *span)); }
        }
    }, &mut |_| {});
    let mut out = Vec::new();
    for (name, span) in ordered {
        if params.contains(&name) || locals.contains(&name) || callees.contains(&name)
            || env.fns.contains_key(&name) || env.consts.contains_key(&name)
            || env.structs.contains_key(&name) || env.enums.contains_key(&name)
            || env.unit_variant_uses.borrow().contains(&(span.start, span.end)) { continue }
        let Some(ty) = entries.iter().find(|e| e.span_start == span.start && e.span_end == span.end).map(|e| e.ty.clone()) else { continue };
        let by_value = is_copy_capture(&ty, &env.structs);
        let param_ty = if by_value { ty } else { Type::Ref { mutable: false, lifetime: None, inner: Box::new(ty), span } };
        let n = out.len();
        out.push(LambdaCapture { source: name, param: format!("__cap{n}"), param_ty, by_value, span });
    }
    out
}

fn is_copy_capture(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    match ty {
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => {
            if matches!(name.as_str(), "Int" | "Float" | "Bool" | "Unit" | "Symbol") { return true }
            structs.get(name).is_some_and(|s| !s.has_drop() && s.fields.iter().all(|f| is_copy_capture(&f.ty, structs))) && args.is_empty()
        }
        Type::Ref { mutable, .. } => !mutable,
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
    }
}

fn lambda_writes_capture(body: &Expr, captures: &[LambdaCapture]) -> Option<Span> {
    let names: HashSet<&str> = captures.iter().filter(|c| !c.by_value).map(|c| c.source.as_str()).collect();
    if names.is_empty() { return None }
    let mut found = None;
    let mut e = body.clone();
    walk_expr(&mut e, &mut |_| {}, &mut |st| {
        if let Stmt::Assign { target: Expr::Ident { name, span, .. }, .. } = st {
            if names.contains(name.as_str()) { found = Some(*span); }
        }
    });
    found
}

fn rename_captured_names(e: &mut Expr, captures: &[LambdaCapture]) {
    walk_expr(e, &mut |node| {
        if let Expr::Ident { name, .. } = node {
            if let Some(c) = captures.iter().find(|c| c.source == *name) { *name = c.param.clone(); }
        }
    }, &mut |_| {});
}

fn replace_callback_calls(b: &mut Block, callback: &str, lifted: &str, captures: &[LambdaCapture]) {
    walk_block(b, &mut |e| {
        let Expr::Call { func, args, span, .. } = e else { return };
        if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == callback) { return }
        let mut lifted_args: Vec<Expr> = captures.iter().map(|c| Expr::Ident { name: c.param.clone(), span: c.span }).collect();
        lifted_args.extend(args.clone());
        *e = Expr::Call { func: Box::new(Expr::Ident { name: lifted.to_string(), span: *span }), type_args: Vec::new(), args: lifted_args, span: *span };
    }, &mut |_| {});
}

fn inline_forwarded_callbacks(
    body: &mut Block,
    callback: &str,
    lifted: &str,
    captures: &[LambdaCapture],
    defs: &HashMap<String, FnDef>,
    effects: &mut Vec<Effect>,
    used: &mut HashSet<String>,
    depth: usize,
) {
    if depth > 64 { return }
    walk_block(body, &mut |e| {
        let Expr::Call { func, args, span, .. } = e else { return };
        let Expr::Ident { name: callee, .. } = func.as_ref() else { return };
        let Some(def) = defs.get(callee) else { return };
        let forwarded = def.params.iter().enumerate().find(|(i, p)| {
            matches!(p.ty, Type::Fn { .. })
                && matches!(args.get(*i), Some(Expr::Ident { name, .. }) if name == callback)
        });
        let Some((callback_i, _)) = forwarded else { return };
        let replacement = inline_forwarded_call(
            def, callback_i, args, *span, lifted, captures, defs, effects, used, depth + 1,
        );
        *e = replacement;
    }, &mut |_| {});
}

fn inline_forwarded_call(
    def: &FnDef,
    callback_i: usize,
    args: &[Expr],
    call_span: Span,
    lifted: &str,
    captures: &[LambdaCapture],
    defs: &HashMap<String, FnDef>,
    effects: &mut Vec<Effect>,
    used: &mut HashSet<String>,
    depth: usize,
) -> Expr {
    for fx in &def.effects { if !effects.contains(fx) { effects.push(fx.clone()); } }
    let callback_name = def.params[callback_i].name.clone();
    let mut names = HashMap::new();
    let mut prefix = Vec::new();
    for (i, param) in def.params.iter().enumerate() {
        if i == callback_i { continue }
        let Some(arg) = args.get(i) else { continue };
        let local = fresh_specialized_name(&format!("__forward{i}"), used);
        names.insert(param.name.clone(), local.clone());
        prefix.push(Stmt::Let {
            name: local,
            ty: None,
            init: arg.clone(),
            frozen: false,
            stack: false,
            span: call_span,
        });
    }
    let mut block = def.body.clone();
    rename_forwarded_params(&mut block, &names);
    replace_callback_calls(&mut block, &callback_name, lifted, captures);
    inline_forwarded_callbacks(&mut block, &callback_name, lifted, captures, defs, effects, used, depth);
    prefix.extend(block.stmts);
    block.stmts = prefix;
    block.span = call_span;
    Expr::Block(block)
}

fn rename_forwarded_params(block: &mut Block, names: &HashMap<String, String>) {
    walk_block(block, &mut |e| {
        if let Expr::Ident { name, .. } = e {
            if let Some(replacement) = names.get(name) { *name = replacement.clone(); }
        }
    }, &mut |_| {});
}

enum Outcome {
    /// The copies made of this module's own generics.
    Done(Vec<((String, Vec<String>), String)>),
    /// This generic has a call that cannot be specialized: start over with it erased.
    Erase(String),
    Abort,
}

fn run(
    p: &mut Program,
    erased: &HashSet<String>,
    ctx: &MonoCtx,
    taken: &mut HashSet<String>,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<Outcome> {
    let own: HashMap<String, FnDef> = p
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Fn(f) if !type_params_of(f).is_empty() && !erased.contains(&f.name) => {
                Some((f.name.clone(), f.clone()))
            }
            _ => None,
        })
        .collect();
    let mut generics = own.clone();
    for (n, f) in &ctx.externals {
        if !erased.contains(n) && !generics.contains_key(n) {
            generics.insert(n.clone(), f.clone());
        }
    }
    if generics.is_empty() {
        return Ok(Outcome::Done(Vec::new()));
    }
    let mut copies: HashMap<(String, Vec<String>), String> = HashMap::new();
    let mut made: Vec<((String, Vec<String>), String)> = Vec::new();
    for i in &p.items {
        if let Item::Fn(f) = i {
            taken.insert(f.name.clone());
        }
    }
    // Each copy gets its own `start`/`end` range above the source (line and column, which
    // locate a diagnostic, stay): passes that key facts by span see one function per range.
    // An external generic's body comes from another file: the stride covers it too.
    let ext_end = ctx.externals.values().map(max_span_end_fn).max().unwrap_or(0);
    let stride = max_span_end(p).max(ext_end) as u64 + 1;
    let mut copy_count: u64 = 0;
    for _ in 0..256 {
        let Some(mut env) = make_env(p) else { return Ok(Outcome::Abort) };
        env.defer_generic_dict_keys = true;
        env.generic_calls.borrow_mut().clear();
        env.method_calls.borrow_mut().clear();
        // A copy that does not type-check is an error of that instantiation.
        infer_program_with_env(p, &env)?;
        // New copies may contain field calls that were deliberately left
        // unresolved in the abstract body. Lower the checked concrete calls
        // before renaming generic targets: rename_call_block expects an Ident.
        let resolved = std::mem::take(&mut *env.method_calls.borrow_mut());
        let mut methods_lowered = false;
        for item in &mut p.items {
            if let Item::Fn(f) = item {
                if type_params_of(f).is_empty() && crate::methods::lower_recorded_calls(f, &resolved) {
                    methods_lowered = true;
                }
            }
        }
        let calls = std::mem::take(&mut *env.generic_calls.borrow_mut());
        let mut keys: Vec<_> = calls.into_iter().collect();
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        let mut renames: HashMap<String, Vec<(u32, u32, String, String)>> = HashMap::new();
        let mut new_fns: Vec<(String, FnDef)> = Vec::new();
        for ((caller, s, e), (callee, args)) in keys {
            let Some(g) = generics.get(&callee) else { continue };
            if own.contains_key(&caller) {
                // Inside a generic original, which goes away.
                continue;
            }
            let Some(args) = args else {
                if !g.generic_bounds.is_empty() {
                    return Err(vec![Diagnostic::new(ErrorCode::EType,
                        format!("cannot specialize constrained function `{callee}` without concrete type arguments"), g.span)]);
                }
                return Ok(Outcome::Erase(callee));
            };
            // Discharge the declaration's bounds before reusing or creating a copy.
            validate_specialization_bounds(&env, g, &args)?;
            let key = (callee.clone(), args.iter().map(mangle_ty).collect::<Vec<_>>());
            let desired = specialized_name(g, &args, &env);
            let name = if let Some(n) = copies.get(&key) {
                n.clone()
            } else if let Some(n) = ctx.existing.get(&key) {
                // A previous pass or the defining module already emitted this copy.
                copies.insert(key, n.clone());
                n.clone()
            } else if p.items.iter().any(|item| matches!(item,
                Item::Fn(f) if f.name == desired && type_params_of(f).is_empty())) {
                // Struct monomorphization may have emitted a concrete receiver method
                // after the first generic-function pass. Reuse that exact vtable symbol.
                copies.insert(key, desired.clone());
                desired
            } else {
                let mut n = desired;
                while taken.contains(&n) {
                    n.push('_');
                }
                taken.insert(n.clone());
                copies.insert(key.clone(), n.clone());
                if own.contains_key(&callee) {
                    made.push((key, n.clone()));
                }
                let mut copy = instantiate(g, &n, &args);
                copy_count += 1;
                shift_spans(&mut copy, span_base(stride, copy_count));
                new_fns.push((callee.clone(), copy));
                n
            };
            renames.entry(caller).or_default().push((s, e, callee, name));
        }
        if renames.is_empty() && new_fns.is_empty() {
            // A method call inside a just-instantiated generic body may only become a
            // concrete generic-function call after this round's method lowering. Re-infer
            // once more before declaring the fixed point, otherwise its generic callee
            // remains unspecialized and reaches IR as an unresolved field call.
            if methods_lowered {
                continue;
            }
            if ctx.remove_originals {
                p.items.retain(|i| !matches!(i, Item::Fn(f) if own.contains_key(&f.name)));
            }
            return Ok(Outcome::Done(made));
        }
        for item in &mut p.items {
            if let Item::Fn(f) = item {
                if let Some(rs) = renames.get(&f.name) {
                    for (s, e, from, to) in rs {
                        rename_call_block(&mut f.body, (*s, *e), from, to);
                    }
                }
            }
        }
        // Each copy goes right after its generic, so the output order is stable.
        for (callee, nf) in new_fns {
            let prefix = format!("{callee}__");
            let pos = p
                .items
                .iter()
                .rposition(|i| matches!(i, Item::Fn(f) if f.name == callee || f.name.starts_with(&prefix)))
                .map(|i| i + 1)
                .unwrap_or(p.items.len());
            p.items.insert(pos, Item::Fn(nf));
        }
    }
    Ok(Outcome::Abort)
}

/// `f` with its type parameters replaced by `Unknown` inside the body.
pub fn erase_body(f: &FnDef) -> FnDef {
    let unknown = Type::Named { name: "Unknown".into(), args: vec![], span: Span::default() };
    let sub: HashMap<String, Type> =
        type_params_of(f).into_iter().map(|t| (t, unknown.clone())).collect();
    let mut g = f.clone();
    subst_block(&mut g.body, &sub);
    g
}

fn validate_specialization_bounds(env: &TypeEnv, g: &FnDef, args: &[Type]) -> DiagResult<()> {
    if g.generic_bounds.is_empty() { return Ok(()); }
    let params = type_params_of(g);
    if params.len() != args.len() || !args.iter().all(is_concrete) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            format!("cannot specialize constrained function `{}` without all concrete type arguments", g.name), g.span)]);
    }
    let sub: HashMap<String, Type> = params.into_iter().zip(args.iter().cloned()).collect();
    crate::protocols::validate_concrete_bounds(env, &g.generic_bounds, &sub, g.span)
}

/// Called only after concrete specialization bounds have been discharged.
fn instantiate(g: &FnDef, name: &str, args: &[Type]) -> FnDef {
    let tps = type_params_of(g);
    let sub: HashMap<String, Type> = tps.into_iter().zip(args.iter().cloned()).collect();
    let mut f = g.clone();
    f.name = name.to_string();
    f.type_params.retain(|p| p.starts_with('\''));
    f.generic_bounds.clear();
    for p in &mut f.params {
        p.ty = subst(&p.ty, &sub);
    }
    f.ret = subst(&f.ret, &sub);
    subst_block(&mut f.body, &sub);
    f
}

/// Substitute types and constant lengths using independent environments.
    /// No default length or unresolved/dynamic value may reach layout.
pub fn instantiate_fixed_array(
    array: &FixedArrayTemplate,
    type_sub: &HashMap<String, Type>,
    const_sub: &HashMap<String, i64>,
) -> Result<FixedArrayType, crate::diag::Diagnostic> {
    use crate::diag::{Diagnostic, ErrorCode};
    let length = match &array.length {
        FixedArrayLength::Literal(n) if *n <= i64::MAX as u64 => *n,
        FixedArrayLength::Literal(_) => return Err(Diagnostic::new(ErrorCode::EType,
            "Array length exceeds Int range", array.span)),
        FixedArrayLength::Parameter(name) => match const_sub.get(name) {
            Some(n) if *n >= 0 => *n as u64,
            Some(_) => return Err(Diagnostic::new(ErrorCode::EType, "negative Array length", array.span)),
            None => return Err(Diagnostic::new(ErrorCode::EType,
                format!("unbound constant Array length `{name}`"), array.span)),
        },
    };
    let mut element = subst(&array.element, type_sub);
    resolve_nested_array_lengths(&mut element, const_sub)?;
    Ok(FixedArrayType { element: Box::new(element), length, span: array.span })
}

fn resolve_nested_array_lengths(t: &mut Type, const_sub: &HashMap<String, i64>) -> Result<(), Diagnostic> {
    match t {
        Type::Array(a) => {
            let resolved = instantiate_fixed_array(a, &HashMap::new(), const_sub)?;
            a.element = resolved.element;
            a.length = FixedArrayLength::Literal(resolved.length);
        }
        Type::Named { args, .. } | Type::Qualified { args, .. } => {
            for arg in args { resolve_nested_array_lengths(arg, const_sub)?; }
        }
        Type::Ref { inner, .. } => resolve_nested_array_lengths(inner, const_sub)?,
        Type::Fn { params, ret, .. } => {
            for p in params { resolve_nested_array_lengths(p, const_sub)?; }
            resolve_nested_array_lengths(ret, const_sub)?;
        }
        Type::Tensor { .. } => {}
    }
    Ok(())
}

/// Canonical identity for a concrete fixed-array specialization. Keep the
/// element's canonical type text and the length as separate fields until
/// the executable ABI's symbol scheme is selected.
pub fn fixed_array_specialization_key(array: &FixedArrayType) -> (String, u64) {
    (crate::fmt::type_text(&strip_span(&array.element)), array.length)
}

pub fn subst(t: &Type, sub: &HashMap<String, Type>) -> Type {
    match t {
        Type::Named { name, args, span } => {
            if args.is_empty() {
                if let Some(r) = sub.get(name) {
                    return with_span(r, *span);
                }
            }
            Type::Named { name: name.clone(), args: args.iter().map(|a| subst(a, sub)).collect(), span: *span }
        }
        Type::Qualified { qual, name, args, span } => Type::Qualified {
            qual: qual.clone(),
            name: name.clone(),
            args: args.iter().map(|a| subst(a, sub)).collect(),
            span: *span,
        },
        Type::Ref { mutable, lifetime, inner, span } => Type::Ref {
            mutable: *mutable,
            lifetime: lifetime.clone(),
            inner: Box::new(subst(inner, sub)),
            span: *span,
        },
        Type::Fn { params, ret, effects, span } => Type::Fn {
            params: params.iter().map(|p| subst(p, sub)).collect(),
            ret: Box::new(subst(ret, sub)),
            effects: effects.clone(),
            span: *span,
        },
        Type::Array(a) => Type::Array(FixedArrayTemplate { element: Box::new(subst(&a.element, sub)), length: a.length.clone(), span: a.span }),
        other => other.clone(),
    }
}

fn with_span(t: &Type, span: Span) -> Type {
    match t {
        Type::Named { name, args, .. } => Type::Named { name: name.clone(), args: args.clone(), span },
        Type::Qualified { qual, name, args, .. } => {
            Type::Qualified { qual: qual.clone(), name: name.clone(), args: args.clone(), span }
        }
        Type::Ref { mutable, lifetime, inner, .. } => {
            Type::Ref { mutable: *mutable, lifetime: lifetime.clone(), inner: inner.clone(), span }
        }
        Type::Array(a) => Type::Array(FixedArrayTemplate { element: a.element.clone(), length: a.length.clone(), span }),
        other => other.clone(),
    }
}

pub(crate) fn subst_block(b: &mut Block, sub: &HashMap<String, Type>) {
    walk_block(b, &mut |e| {
        if let Expr::Call { type_args, .. } = e {
            for ta in type_args.iter_mut() {
                if let TypeArg::Type(t) = ta {
                    *t = subst(t, sub);
                }
            }
        }
    }, &mut |st| {
        if let Stmt::Let { ty: Some(t), .. } = st {
            *t = subst(t, sub);
        }
    });
}

fn rename_call_block(b: &mut Block, at: (u32, u32), from: &str, to: &str) {
    walk_block(b, &mut |e| {
        if let Expr::Call { func, span, type_args, .. } = e {
            if (span.start, span.end) == at {
                if let Expr::Ident { name, .. } = &mut **func {
                    if name == from {
                        *name = to.to_string();
                        // The specialized callee already encodes these arguments.
                        type_args.clear();
                    }
                }
            }
        }
    }, &mut |_| {});
}

/// Visits every expression (pre-order) and statement of `b`.
pub fn walk_block(b: &mut Block, fe: &mut dyn FnMut(&mut Expr), fs: &mut dyn FnMut(&mut Stmt)) {
    for st in &mut b.stmts {
        fs(st);
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Break { .. } => {}
            Stmt::Let { init, .. } => walk_expr(init, fe, fs),
            Stmt::Expr(e) => walk_expr(e, fe, fs),
            Stmt::Assign { target, value, .. } => {
                walk_expr(target, fe, fs);
                walk_expr(value, fe, fs);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    walk_expr(v, fe, fs);
                }
            }
            Stmt::While { cond, body, .. } => {
                walk_expr(cond, fe, fs);
                walk_block(body, fe, fs);
            }
        }
    }
    if let Some(t) = &mut b.tail {
        walk_expr(t, fe, fs);
    }
}

pub fn walk_expr(e: &mut Expr, fe: &mut dyn FnMut(&mut Expr), fs: &mut dyn FnMut(&mut Stmt)) {
    fe(e);
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            walk_expr(func, fe, fs);
            for a in args {
                walk_expr(a, fe, fs);
            }
        }
        Expr::Lambda { body, .. } => walk_expr(body, fe, fs),
        Expr::Binary { left, right, .. } => {
            walk_expr(left, fe, fs);
            walk_expr(right, fe, fs);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => walk_expr(expr, fe, fs),
        Expr::Block(b) => walk_block(b, fe, fs),
        Expr::On { body, .. } => walk_block(body, fe, fs),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    walk_expr(c, fe, fs);
                }
            }
        }
        Expr::Field { base, .. } => walk_expr(base, fe, fs),
        Expr::Match { scrutinee, arms, .. } => {
            walk_expr(scrutinee, fe, fs);
            for a in arms {
                walk_expr(&mut a.body, fe, fs);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            walk_expr(cond, fe, fs);
            walk_block(then_block, fe, fs);
            for ei in elsifs {
                walk_expr(&mut ei.cond, fe, fs);
                walk_block(&mut ei.body, fe, fs);
            }
            if let Some(eb) = else_block {
                walk_block(eb, fe, fs);
            }
        }
    }
}

/// Names called directly (`f(…)`) anywhere in `prog`.
pub fn called_names(prog: &Program) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut p = prog.clone();
    for item in &mut p.items {
        if let Item::Fn(f) = item {
            walk_block(&mut f.body, &mut |e| {
                if let Expr::Call { func, .. } = e {
                    if let Expr::Ident { name, .. } = &**func {
                        out.insert(name.clone());
                    }
                }
            }, &mut |_| {});
        }
    }
    out
}

fn span_base(stride: u64, k: u64) -> u64 {
    ((1u64 << 31) + k * stride) % (1u64 << 32)
}

pub(crate) fn max_span_end(p: &Program) -> u32 {
    fn go(v: &serde_json::Value, m: &mut u64) {
        match v {
            serde_json::Value::Object(o) => {
                if is_span(o) {
                    // A span at or past 2^31 belongs to a copy `shift_spans` already moved: it is
                    // not source. Counting it gave a stride of 2^31, and `span_base` then shifted
                    // every other copy by 0 or 2^31, so two copies of one method (`T__S_Int__at_mut`
                    // and `T__S_String__at_mut`) shared spans and the span→type tables mixed them.
                    if let Some(e) = o.get("end").and_then(|x| x.as_u64()).filter(|e| *e < 1u64 << 31) {
                        *m = (*m).max(e);
                    }
                }
                for x in o.values() {
                    go(x, m);
                }
            }
            serde_json::Value::Array(a) => a.iter().for_each(|x| go(x, m)),
            _ => {}
        }
    }
    let mut m = 0u64;
    if let Ok(v) = serde_json::to_value(p) {
        go(&v, &mut m);
    }
    m.min(u32::MAX as u64 / 2) as u32
}

fn max_span_end_fn(f: &FnDef) -> u32 {
    let p = Program { schema_version: 0, items: vec![Item::Fn(f.clone())], type_defs: vec![] };
    max_span_end(&p)
}

/// Removes the generic originals that no module of the graph calls any more. Repeats until
/// nothing changes: a removed original may have been the last caller of another one.
pub fn sweep_generics(progs: &mut [&mut Program]) {
    loop {
        let mut called: HashSet<String> = HashSet::new();
        for p in progs.iter() {
            called.extend(called_names(p));
        }
        let mut removed = false;
        for p in progs.iter_mut() {
            let before = p.items.len();
            p.items.retain(|i| !matches!(i, Item::Fn(f) if !type_params_of(f).is_empty() && !called.contains(&f.name)));
            removed |= p.items.len() != before;
        }
        if !removed {
            return;
        }
    }
}

fn is_span(o: &serde_json::Map<String, serde_json::Value>) -> bool {
    o.len() == 4 && o.contains_key("start") && o.contains_key("end") && o.contains_key("line") && o.contains_key("col")
}

/// Adds `delta` to `start` and `end` of every span of `f` (modulo 2^32).
pub(crate) fn shift_spans(f: &mut FnDef, delta: u64) {
    fn go(v: &mut serde_json::Value, d: u64) {
        match v {
            serde_json::Value::Object(o) => {
                if is_span(o) {
                    for k in ["start", "end"] {
                        if let Some(x) = o.get(k).and_then(|x| x.as_u64()) {
                            o.insert(k.into(), serde_json::Value::from((x + d) % (1u64 << 32)));
                        }
                    }
                    return;
                }
                for x in o.values_mut() {
                    go(x, d);
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| go(x, d)),
            _ => {}
        }
    }
    let Ok(mut v) = serde_json::to_value(&*f) else { return };
    go(&mut v, delta);
    if let Ok(g) = serde_json::from_value(v) {
        *f = g;
    }
}

// ---- generic structs ----

thread_local! {
    /// Instances of generic structs made in this compilation: (struct, mangled types) → instance.
    /// Inference treats `G[tipos]` and its instance as one type (`canonical_instance`).
    static INSTANCES: std::cell::RefCell<HashMap<(String, Vec<String>), String>> =
        std::cell::RefCell::new(HashMap::new());
    static INSTANCE_ORIGINS: std::cell::RefCell<HashMap<String, (String, Vec<Type>)>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Forgets the instances of a previous compilation.
pub fn reset_instances() {
    INSTANCES.with(|m| m.borrow_mut().clear());
    INSTANCE_ORIGINS.with(|m| m.borrow_mut().clear());
}

fn remember_instance_origin(instance: &str, generic: &str, args: &[Type]) {
    INSTANCE_ORIGINS.with(|m| {
        m.borrow_mut().insert(instance.to_owned(),
            (generic.to_owned(), args.iter().map(strip_span).collect()));
    });
}

/// The instance type of `G[tipos]`, when one was made (`Box[String]` → `Box__String`).
pub fn canonical_instance(t: &Type) -> Option<Type> {
    let Type::Named { name, args, span } = t else { return None };
    if args.is_empty() {
        return None;
    }
    let key = (name.clone(), args.iter().map(mangle_ty).collect::<Vec<_>>());
    INSTANCES
        .with(|m| m.borrow().get(&key).cloned())
        .map(|n| Type::Named { name: n, args: vec![], span: *span })
}

/// The application an instance was made from (`Box__String` → `Box[String]`).
pub fn instance_origin(t: &Type) -> Option<Type> {
    let Type::Named { name, args, span } = t else { return None };
    if !args.is_empty() {
        return None;
    }
    let (origin, args) = INSTANCE_ORIGINS.with(|m| m.borrow().get(name).cloned())?;
    Some(Type::Named { name: origin, args, span: *span })
}

/// What one module's struct monomorphization sees of the rest of the graph (`MonoCtx` for structs).
#[derive(Clone, Default)]
pub struct StructCtx {
    /// Generic structs of the other modules, by name.
    pub externals: HashMap<String, StructDef>,
    /// Instances already made in the module that defines their generic: (struct, mangled types) →
    /// instance name.
    pub existing: HashMap<(String, Vec<String>), String>,
    /// Every type name of the graph, instances included.
    pub taken: HashSet<String>,
    /// Remove the generic structs nobody names any more (a single file); a graph sweeps later.
    pub remove_originals: bool,
}

/// Single-file entry, after `monomorphize_program`.
pub fn monomorphize_structs_program(prog: &mut Program) -> DiagResult<()> {
    reset_instances();
    let mut ctx = StructCtx { remove_originals: true, ..Default::default() };
    monomorphize_structs(prog, &mut ctx, &|p: &Program| {
        let mut env = crate::infer::type_env_of_program(p);
        env.consts = crate::consteval::eval_consts(p, &HashMap::new()).unwrap_or_default();
        Some(env)
    })?;
    Ok(())
}

/// Every `G[tipos concretos]` of a generic struct `G` becomes the struct `G__tipos` (SPEC
/// «Genéricos»), and `G(..)` built with those types calls its constructor. Runs after the
/// functions are monomorphized, so a copy's types are already concrete. Returns the instances
/// made of this module's own generic structs.
pub fn monomorphize_structs(
    prog: &mut Program,
    ctx: &mut StructCtx,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<Vec<((String, Vec<String>), String)>> {
    // Keep failed specialization from publishing partially rewritten types
    // or leaving stale names in the compilation-wide instance table.
    let mut candidate = prog.clone();
    let mut candidate_ctx = ctx.clone();
    let previous = INSTANCES.with(|m| m.borrow().clone());
    let previous_origins = INSTANCE_ORIGINS.with(|m| m.borrow().clone());
    match monomorphize_structs_inner(&mut candidate, &mut candidate_ctx, make_env) {
        Ok(made) => {
            *prog = candidate;
            *ctx = candidate_ctx;
            Ok(made)
        }
        Err(err) => {
            INSTANCES.with(|m| *m.borrow_mut() = previous);
            INSTANCE_ORIGINS.with(|m| *m.borrow_mut() = previous_origins);
            Err(err)
        }
    }
}

fn monomorphize_structs_inner(
    prog: &mut Program,
    ctx: &mut StructCtx,
    make_env: &dyn Fn(&Program) -> Option<TypeEnv>,
) -> DiagResult<Vec<((String, Vec<String>), String)>> {
    let own: HashMap<String, StructDef> = prog
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Struct(s) if !s.type_params.is_empty() => Some((s.name.clone(), s.clone())),
            _ => None,
        })
        .collect();
    let mut generics = own.clone();
    for (n, s) in &ctx.externals {
        generics.entry(n.clone()).or_insert_with(|| s.clone());
    }
    if generics.is_empty() {
        return Ok(Vec::new());
    }
    let Some(mut env) = make_env(prog) else { return Ok(Vec::new()) };
    // This is a preparatory pass over generic templates as well as concrete
    // copies. Match the function-specialization pass: only an erased generic
    // Dict key may be deferred here; concrete copies are still checked.
    env.defer_generic_dict_keys = true;
    env.generic_ctors.borrow_mut().clear();
    if infer_program_with_env(prog, &env).is_err() {
        return Ok(Vec::new());
    }
    let ctors = std::mem::take(&mut *env.generic_ctors.borrow_mut());
    for i in &prog.items {
        match i {
            Item::Struct(s) => {
                ctx.taken.insert(s.name.clone());
            }
            Item::Enum(e) => {
                ctx.taken.insert(e.name.clone());
            }
            _ => {}
        }
    }
    let ext_end = env.fn_defs.values().map(max_span_end_fn).max().unwrap_or(0);
    let span_stride = max_span_end(prog).max(ext_end) as u64 + 1;
    let mut inst = Instancer {
        generics: &generics, own: &own, env: &env, ctx,
        made: Vec::new(), new_structs: Vec::new(), new_methods: Vec::new(),
        new_struct_args: Vec::new(), names: HashMap::new(), span_stride, method_copy_count: 0,
    };
    // The constructions, in a stable order (fn, then span).
    let mut keys: Vec<_> = ctors.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    let mut renames: HashMap<String, Vec<(u32, u32, String, String)>> = HashMap::new();
    for ((caller, s, e), (g, args)) in keys {
        let Some(args) = args else { continue };
        if !generics.contains_key(&g) {
            continue;
        }
        let name = inst.instance(&g, &args)?;
        renames.entry(caller).or_default().push((s, e, g, name));
    }
    // Mirror selfhost: add methods for instances discovered from constructors
    // before rewriting the program, then process nested instances discovered
    // while rewriting the concrete method bodies.
    let initial_structs = inst.new_structs.len();
    inst.materialize_receiver_methods(0, initial_structs, false)?;
    for method in std::mem::take(&mut inst.new_methods) {
        prog.items.push(Item::Fn(method));
    }
    for item in &mut prog.items {
        match item {
            Item::Fn(f) if type_params_of(f).is_empty() => {
                for p in &mut f.params {
                    p.ty = inst.rewrite(&p.ty)?;
                }
                f.ret = inst.rewrite(&f.ret)?;
                if let Some(rs) = renames.get(&f.name) {
                    for (s, e, from, to) in rs {
                        rename_call_block(&mut f.body, (*s, *e), from, to);
                    }
                }
                let mut body = std::mem::replace(&mut f.body, Block { stmts: vec![], tail: None, span: f.span });
                rewrite_block_types(&mut body, &mut inst)?;
                f.body = body;
            }
            Item::Struct(s) if s.type_params.is_empty() => {
                for fld in &mut s.fields {
                    fld.ty = inst.rewrite(&fld.ty)?;
                }
                for claim in &mut s.protocols {
                    for arg in &mut claim.args {
                        *arg = inst.rewrite(arg)?;
                    }
                }
            }
            Item::Enum(en) if en.type_params.is_empty() => {
                for v in &mut en.variants {
                    for t in &mut v.fields {
                        *t = inst.rewrite(t)?;
                    }
                }
                for claim in &mut en.protocols {
                    for arg in &mut claim.args {
                        *arg = inst.rewrite(arg)?;
                    }
                }
            }
            Item::Const(c) => {
                if let Some(t) = &c.ty {
                    c.ty = Some(inst.rewrite(t)?);
                }
            }
            _ => {}
        }
    }
    let mut processed_structs = initial_structs;
    while processed_structs < inst.new_structs.len() {
        let end = inst.new_structs.len();
        inst.materialize_receiver_methods(processed_structs, end, true)?;
        processed_structs = end;
        for mut method in std::mem::take(&mut inst.new_methods) {
            for param in &mut method.params {
                param.ty = inst.rewrite(&param.ty)?;
            }
            method.ret = inst.rewrite(&method.ret)?;
            rewrite_block_types(&mut method.body, &mut inst)?;
            prog.items.push(Item::Fn(method));
        }
    }
    let new_structs = std::mem::take(&mut inst.new_structs);
    let made = std::mem::take(&mut inst.made);
    // Each instance goes right after its generic and the instances of it made before.
    for (g, sd) in new_structs {
        let prefix = format!("{g}__");
        let pos = prog
            .items
            .iter()
            .rposition(|i| matches!(i, Item::Struct(s) if s.name == g || s.name.starts_with(&prefix)))
            .map(|i| i + 1)
            .unwrap_or(prog.items.len());
        prog.items.insert(pos, Item::Struct(sd));
    }
    if ctx.remove_originals {
        sweep_generic_structs(&mut [prog]);
    }
    Ok(made)
}

fn receiver_type_name(ty: &Type) -> Option<&str> {
    match ty {
        Type::Named { name, .. } => Some(name),
        Type::Ref { inner, .. } => receiver_type_name(inner),
        _ => None,
    }
}

struct Instancer<'a> {
    generics: &'a HashMap<String, StructDef>,
    own: &'a HashMap<String, StructDef>,
    env: &'a TypeEnv,
    ctx: &'a mut StructCtx,
    made: Vec<((String, Vec<String>), String)>,
    new_structs: Vec<(String, StructDef)>,
    new_methods: Vec<FnDef>,
    new_struct_args: Vec<Vec<Type>>,
    names: HashMap<(String, Vec<String>), String>,
    span_stride: u64,
    method_copy_count: u64,
}

impl Instancer<'_> {
    /// The instance of `g` for `args` (concrete), made when it does not exist yet.
    fn instance(&mut self, g: &str, args: &[Type]) -> DiagResult<String> {
        let def = self.generics[g].clone();
        if !def.generic_bounds.is_empty() {
            if def.type_params.len() != args.len() || !args.iter().all(is_concrete) {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("cannot specialize constrained struct `{g}` without all concrete type arguments"), def.span)]);
            }
            let sub = def.type_params.iter().cloned().zip(args.iter().cloned()).collect();
            crate::protocols::validate_concrete_bounds(self.env, &def.generic_bounds, &sub, def.span)?;
        }
        let key = (g.to_string(), args.iter().map(mangle_ty).collect::<Vec<_>>());
        if let Some(n) = self.names.get(&key) {
            return Ok(n.clone());
        }
        // A later graph pass may revisit an instance created in the same
        // module (or a visible dependency). Reuse its identity rather than
        // treating its occupied name as a collision and inventing G__T_.
        let visible_instance = INSTANCES.with(|m| m.borrow().get(&key).cloned())
            .filter(|n| self.env.structs.contains_key(n));
        if let Some(n) = visible_instance {
            self.names.insert(key, n.clone());
            return Ok(n);
        }
        if !self.own.contains_key(g) {
            if let Some(n) = self.ctx.existing.get(&key) {
                INSTANCES.with(|m| m.borrow_mut().insert(key.clone(), n.clone()));
                remember_instance_origin(n, g, args);
                self.names.insert(key, n.clone());
                return Ok(n.clone());
            }
        }
        let mut n = mangled_name(g, args);
        while self.ctx.taken.contains(&n) {
            n.push('_');
        }
        self.ctx.taken.insert(n.clone());
        self.names.insert(key.clone(), n.clone());
        INSTANCES.with(|m| m.borrow_mut().insert(key.clone(), n.clone()));
        remember_instance_origin(&n, g, args);
        if self.own.contains_key(g) {
            self.made.push((key, n.clone()));
        }
        let sub: HashMap<String, Type> = def.type_params.iter().cloned().zip(args.iter().cloned()).collect();
        let mut sd = def.clone();
        sd.name = n.clone();
        sd.type_params.clear();
        sd.generic_bounds.clear();
        let fields: Vec<Type> = def.fields.iter().map(|f| subst(&f.ty, &sub)).collect();
        for (fld, t) in sd.fields.iter_mut().zip(fields) {
            fld.ty = self.rewrite(&t)?;
        }
        // Protocol arguments belong to the concrete instance, just like
        // fields. Leaving K/V in an instance would make mapping dispatch
        // see an unresolved key or value type.
        for claim in &mut sd.protocols {
            for arg in &mut claim.args {
                *arg = self.rewrite(&subst(arg, &sub))?;
            }
        }
        self.new_structs.push((g.to_string(), sd));
        self.new_struct_args.push(args.to_vec());
        Ok(n)
    }

    /// Materialize receiver methods for a stable range of newly created structs.
    /// The caller processes structs discovered by method bodies in a later round.
    fn materialize_receiver_methods(&mut self, start: usize, end: usize, rewrite_now: bool) -> DiagResult<()> {
        for i in start..end {
            let (receiver, sd) = self.new_structs[i].clone();
            let args = self.new_struct_args[i].clone();
            let def = self.generics[&receiver].clone();
            self.specialize_receiver_methods(&receiver, &sd.name, &def, &args, rewrite_now)?;
        }
        Ok(())
    }

    /// Materialize all receiver methods of a used generic struct. Protocol
    /// vtables name every non-generic slot, not only methods called directly.
    fn specialize_receiver_methods(
        &mut self, receiver: &str, instance: &str, def: &StructDef, args: &[Type], rewrite_now: bool,
    ) -> DiagResult<()> {
        let params: Vec<String> = def.type_params.iter()
            .filter(|p| !p.starts_with('\'')).cloned().collect();
        let prefix = format!("{receiver}__");
        let mut methods: Vec<FnDef> = self.env.fn_defs.values()
            .filter(|f| f.name.starts_with(&prefix) && type_params_of(f) == params)
            .filter(|f| {
                f.method_kind == MethodKind::Static
                    || f.params.first().is_some_and(|p| receiver_type_name(&p.ty) == Some(receiver))
            })
            .cloned().collect();
        methods.sort_by(|a, b| a.name.cmp(&b.name));
        for method in methods {
            let suffix = method.name.strip_prefix(&prefix).unwrap();
            let name = format!("{instance}__{suffix}");
            if self.env.fn_defs.contains_key(&name)
                || self.new_methods.iter().any(|f| f.name == name) {
                continue;
            }
            validate_specialization_bounds(self.env, &method, args)?;
            let mut copy = instantiate(&method, &name, args);
            self.method_copy_count += 1;
            shift_spans(&mut copy, span_base(self.span_stride, self.method_copy_count));
            if rewrite_now {
                for param in &mut copy.params {
                    param.ty = self.rewrite(&param.ty)?;
                }
                copy.ret = self.rewrite(&copy.ret)?;
                let copy_span = copy.span;
                let mut body = std::mem::replace(&mut copy.body, Block {
                    stmts: Vec::new(), tail: None, span: copy_span,
                });
                rewrite_block_types(&mut body, self)?;
                copy.body = body;
            }
            self.new_methods.push(copy);
        }
        Ok(())
    }

    /// `t` with every `G[tipos concretos]` replaced by its instance.
    fn rewrite(&mut self, t: &Type) -> DiagResult<Type> {
        Ok(match t {
            Type::Named { name, args, span } => {
                if !args.is_empty() && self.generics.contains_key(name) && args.iter().all(is_concrete) {
                    let n = self.instance(name, args)?;
                    return Ok(Type::Named { name: n, args: vec![], span: *span });
                }
                Type::Named { name: name.clone(), args: args.iter().map(|a| self.rewrite(a)).collect::<DiagResult<Vec<_>>>()?, span: *span }
            }
            Type::Qualified { qual, name, args, span } => Type::Qualified {
                qual: qual.clone(),
                name: name.clone(),
                args: args.iter().map(|a| self.rewrite(a)).collect::<DiagResult<Vec<_>>>()?,
                span: *span,
            },
            Type::Ref { mutable, lifetime, inner, span } => Type::Ref {
                mutable: *mutable,
                lifetime: lifetime.clone(),
                inner: Box::new(self.rewrite(inner)?),
                span: *span,
            },
            Type::Fn { params, ret, effects, span } => Type::Fn {
                params: params.iter().map(|p| self.rewrite(p)).collect::<DiagResult<Vec<_>>>()?,
                ret: Box::new(self.rewrite(ret)?),
                effects: effects.clone(),
                span: *span,
            },
            Type::Array(a) => Type::Array(FixedArrayTemplate { element: Box::new(self.rewrite(&a.element)?), length: a.length.clone(), span: a.span }),
            other => other.clone(),
        })
    }
}

fn rewrite_block_types(b: &mut Block, inst: &mut Instancer<'_>) -> DiagResult<()> {
    let cell = std::cell::RefCell::new(inst);
    let status = std::cell::RefCell::new(Ok(()));
    let rewrite = |t: &mut Type| {
        if status.borrow().is_err() { return; }
        match cell.borrow_mut().rewrite(t) {
            Ok(ty) => *t = ty,
            Err(err) => *status.borrow_mut() = Err(err),
        }
    };
    walk_block(
        b,
        &mut |e| {
            if let Expr::Call { type_args, .. } = e {
                for ta in type_args.iter_mut() {
                    if let TypeArg::Type(t) = ta {
                        rewrite(t);
                    }
                }
            }
        },
        &mut |st| {
            if let Stmt::Let { ty: Some(t), .. } = st {
                rewrite(t);
            }
        },
    );
    status.into_inner()
}

/// Removes the generic structs that no type of the graph names any more.
pub fn sweep_generic_structs(progs: &mut [&mut Program]) {
    let mut named: HashSet<String> = HashSet::new();
    for p in progs.iter() {
        if let Ok(v) = serde_json::to_value(&**p) {
            collect_type_names(&v, &mut named);
        }
    }
    for p in progs.iter_mut() {
        p.items.retain(|i| !matches!(i, Item::Struct(s) if !s.type_params.is_empty() && !named.contains(&s.name)));
    }
}

/// Every name a `Named` or `Qualified` type mentions, outside the generic struct definitions
/// themselves, plus every called name (a constructor names its struct).
fn collect_type_names(v: &serde_json::Value, out: &mut HashSet<String>) {
    match v {
        serde_json::Value::Object(o) => {
            // A generic struct's own definition does not keep it alive.
            if let Some(serde_json::Value::Object(s)) = o.get("Struct") {
                if s.get("type_params").and_then(|t| t.as_array()).is_some_and(|a| !a.is_empty()) {
                    return;
                }
            }
            for key in ["Named", "Qualified"] {
                if let Some(serde_json::Value::Object(n)) = o.get(key) {
                    if let Some(name) = n.get("name").and_then(|x| x.as_str()) {
                        out.insert(name.to_string());
                    }
                }
            }
            if let Some(serde_json::Value::Object(c)) = o.get("Call") {
                if let Some(serde_json::Value::Object(f)) = c.get("func") {
                    if let Some(serde_json::Value::Object(id)) = f.get("Ident") {
                        if let Some(name) = id.get("name").and_then(|x| x.as_str()) {
                            out.insert(name.to_string());
                        }
                    }
                }
            }
            for x in o.values() {
                collect_type_names(x, out);
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| collect_type_names(x, out)),
        _ => {}
    }
}

#[cfg(test)]
mod generic_claim_tests {
    use super::*;

    #[test]
    fn struct_instance_substitutes_protocol_arguments() {
        reset_instances();
        // Build the AST directly: generic claims will be exposed by the
        // parser only once their conformance checks are ready.
        let mut p = crate::parser::parse("struct Store[K, V]\n    key: K\n    value: V\n").unwrap();
        let claim_program = crate::parser::parse("struct Dummy impl Mapping[K, V]\n    dummy: Int\n").unwrap();
        let claims = match &claim_program.items[0] {
            Item::Struct(s) => s.protocols.clone(),
            _ => panic!("expected struct"),
        };
        let Item::Struct(store) = &mut p.items[0] else { panic!("expected struct") };
        store.protocols = claims;
        let defs = HashMap::from([(store.name.clone(), store.clone())]);
        let mut ctx = StructCtx::default();
        let env = crate::infer::type_env_of_program(&p);
        let mut inst = Instancer { generics: &defs, own: &defs, env: &env, ctx: &mut ctx,
            made: vec![], new_structs: vec![], new_methods: vec![], new_struct_args: vec![],
            names: HashMap::new(), span_stride: 1, method_copy_count: 0 };
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: Span::default() };
        let instance = inst.instance("Store", &[named("String"), named("Int")]).unwrap();
        assert_eq!(instance, "Store__String_Int");
        let s = &inst.new_structs[0].1;
        assert!(s.type_params.is_empty());
        assert_eq!(s.protocols[0].name, "Mapping");
        assert_eq!(s.protocols[0].args.iter().map(mangle_ty).collect::<Vec<_>>(),
            vec!["String".to_string(), "Int".to_string()]);
        reset_instances();
    }
}

#[cfg(test)]
mod explicit_generic_factory_tests {
    use super::*;

    #[test]
    fn specialization_removes_explicit_arguments_from_call() {
        let mut p = crate::parser::parse("fn main() -> Int\n    make[Int]()\n").unwrap();
        let Item::Fn(f) = &mut p.items[0] else { panic!("expected function") };
        let at = f.body.tail.as_ref().unwrap().span();
        rename_call_block(&mut f.body, (at.start, at.end), "make", "make__Int");
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, type_args, .. })
            if type_args.is_empty() && matches!(func.as_ref(), Expr::Ident { name, .. } if name == "make__Int")));
    }
}

#[cfg(test)]
mod generic_call_bound_tests {
    use super::*;
    #[test]
    fn checks_explicit_and_inferred_arguments_even_for_unused_bounds() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nfn check[T: Ord](x: T) -> Int\n    42\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let f = &env.fn_defs["check"];
        for explicit in [false, true] {
            for (name, expected) in [("Int", true), ("String", false), ("Unknown", false)] {
                let t = Type::Named { name: name.into(), args: vec![], span: f.span };
                assert_eq!(validate_generic_call_bounds(&env, f, &[t], explicit, f.span, "check").is_ok(), expected);
            }
            assert!(validate_generic_call_bounds(&env, f, &[], explicit, f.span, "check").is_err());
        }
    }


    #[test]
    fn rejects_forwarding_an_unbounded_caller_parameter_to_a_bounded_callee() {
        let p = crate::parser::parse_with_generic_bounds(
            "protocol Comparable\n    method compare(&self, other: &Self) -> Int\n\nfn inner[T: Comparable](x: T) -> Int\n    x.compare(&x)\n\nfn outer[K](x: K) -> Int\n    inner(x)\n\nfn main() -> Int\n    0\n"
        ).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        assert!(crate::infer::infer_program_with_env(&p, &env).is_err());
    }
}

#[cfg(test)]
mod symbolic_specialization_tests {
    use super::*;
    #[test]
    fn symbolic_arguments_are_not_concrete_specializations() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nfn target[T: Ord](x: T) -> T\n    x\nfn caller[K: Ord](x: K) -> K\n    x\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let target = &env.fn_defs["target"];
        *env.current_fn.borrow_mut() = "caller".into();
        let k = Type::Named { name: "K".into(), args: vec![], span: target.span };
        let nested = Type::Named { name: "List".into(), args: vec![k.clone()], span: target.span };
        assert!(!concrete_in_caller(&env, &nested));
        assert!(record_generic_call(&env, target, &[k.clone()], target.span).is_some());
        assert!(env.generic_calls.borrow().values().all(|(_, args)| args.is_none()));
        record_explicit_generic_call(&env, target, &[k], target.span);
        assert!(env.generic_calls.borrow().values().all(|(_, args)| args.is_none()));
        let int = Type::Named { name: "Int".into(), args: vec![], span: target.span };
        record_explicit_generic_call(&env, target, &[int], target.span);
        assert!(env.generic_calls.borrow().values().all(|(_, args)| args.is_some()));
    }
}

#[cfg(test)]
mod concrete_specialization_bound_tests {
    use super::*;

    #[test]
    fn concrete_copy_discharges_bounds_before_erasing_them() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nfn check[T: Ord](x: T) -> T\n    x\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let f = &env.fn_defs["check"];
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: f.span };
        let int = named("Int");
        assert!(validate_specialization_bounds(&env, f, &[int.clone()]).is_ok());
        assert!(validate_specialization_bounds(&env, f, &[named("String")]).is_err());
        assert!(validate_specialization_bounds(&env, f, &[named("Unknown")]).is_err());
        assert!(validate_specialization_bounds(&env, f, &[]).is_err());
        let copy = instantiate(f, "check__Int", &[int]);
        assert!(copy.generic_bounds.is_empty());
        assert!(type_params_of(&copy).is_empty());
        assert_eq!(mangle_ty(&copy.params[0].ty), "Int");
        assert_eq!(mangle_ty(&copy.ret), "Int");
        assert!(!f.generic_bounds.is_empty());
    }
}

#[cfg(test)]
mod concrete_struct_specialization_bound_tests {
    use super::*;
    #[test]
    fn binds_generic_helper_from_materialized_receiver() {
        reset_instances();
        let named = |name: &str, args: Vec<Type>| Type::Named {
            name: name.into(), args, span: Span::default()
        };
        let int = named("Int", vec![]);
        let value = named("Payload_with_underscore", vec![]);
        remember_instance_origin("Arena__Int_Payload_with_underscore_", "Arena",
            &[int.clone(), value.clone()]);
        let decl = named("Arena", vec![named("K", vec![]), named("V", vec![])]);
        let actual = named("Arena__Int_Payload_with_underscore_", vec![]);
        let params = vec!["K".into(), "V".into()];
        let bound = bind_all(&[decl.clone()], &[actual.clone()], &params).unwrap();
        assert_eq!(bound.iter().map(mangle_ty).collect::<Vec<_>>(),
            vec!["Int", "Payload_with_underscore"]);
        assert!(bind_all(&[named("Other", vec![named("K", vec![]), named("V", vec![])])],
            &[actual.clone()], &params).is_none());
        reset_instances();
        assert!(bind_all(&[decl], &[actual], &params).is_none());
    }

    #[test]
    fn checks_bounds_before_registering_an_instance() {
        reset_instances();
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nstruct Store[K: Ord]\n    key: K\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let defs = HashMap::from([("Store".into(), env.structs["Store"].clone())]);
        let mut ctx = StructCtx::default();
        let mut inst = Instancer { generics: &defs, own: &defs, env: &env, ctx: &mut ctx,
            made: vec![], new_structs: vec![], new_methods: vec![], new_struct_args: vec![],
            names: HashMap::new(), span_stride: 1, method_copy_count: 0 };
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: Span::default() };
        assert!(inst.instance("Store", &[named("String")]).is_err());
        assert!(inst.instance("Store", &[]).is_err());
        assert!(inst.names.is_empty());
        assert!(inst.new_structs.is_empty());
        assert!(INSTANCES.with(|m| m.borrow().is_empty()));
        assert_eq!(inst.instance("Store", &[named("Int")]).unwrap(), "Store__Int");
        assert!(inst.new_structs[0].1.generic_bounds.is_empty());
        assert!(inst.new_structs[0].1.type_params.is_empty());
        assert!(!defs["Store"].generic_bounds.is_empty());
        reset_instances();
    }
}

#[cfg(test)]
mod concrete_bound_dispatch_tests {
    use super::*;

    #[test]
    fn discharged_copy_resolves_protocol_method_to_direct_call() {
        let src = "protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nmethod Int.compare(&self, other: &Int) -> Int\n    0\nfn check[T: Ord](a: &T, b: &T) -> Int\n    a.compare(b)\n";
        let mut p = crate::parser::parse_with_generic_bounds(src).unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let original = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "check" => Some(f.clone()), _ => None,
        }).unwrap();
        let int = Type::Named { name: "Int".into(), args: vec![], span: original.span };
        validate_specialization_bounds(&env, &original, &[int.clone()]).unwrap();
        let copy = instantiate(&original, "check__Int", &[int]);
        p.items.retain(|i| !matches!(i, Item::Fn(f) if f.name == "check"));
        p.items.push(Item::Fn(copy));
        let env = crate::infer::type_env_of_program(&p);
        crate::protocols::check_program_protocols(&p, &env).unwrap();
        infer_program_with_env(&p, &env).unwrap();
        let resolved = env.method_calls.borrow();
        assert!(env.protocol_calls.borrow().is_empty());
        let Item::Fn(copy) = p.items.last_mut().unwrap() else { panic!("copy") };
        crate::methods::lower_recorded_calls(copy, &resolved);
        assert!(matches!(copy.body.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "Int__compare")
                && args.len() == 2));
        let env = crate::infer::type_env_of_program(&p);
        infer_program_with_env(&p, &env).unwrap();
    }
}

#[cfg(test)]
mod generic_dict_factory_regressions {
    use super::*;
    #[test]
    fn generic_static_factory_specializes_before_validating_dict_key() {
        let src = "struct Store[K, V]\n    entries: Dict[K, V]\nstatic Store.build_empty() -> Store[K, V] ! alloc\n    Store(Dict.new[K, V]())\nfn main() -> Int ! alloc\n    store = Store.build_empty[String, Int]()\n    store.entries.len()\n";
        let mut p = crate::parser::parse(src).unwrap();
        crate::methods::prepare_program(&mut p).unwrap();
        assert!(p.items.iter().any(|i| matches!(i, Item::Fn(f) if f.name == "Store__String_Int__build_empty" && type_params_of(f).is_empty())));
        assert!(p.items.iter().any(|i| matches!(i, Item::Struct(s) if s.name == "Store__String_Int")));
        crate::infer::infer_program(&p).unwrap();
        let bad = src.replace("build_empty[String, Int]", "build_empty[Bool, Int]");
        let mut p = crate::parser::parse(&bad).unwrap();
        assert!(crate::methods::prepare_program(&mut p).is_err() || crate::infer::infer_program(&p).is_err());
    }

    #[test]
    fn consuming_generic_receiver_mutates_a_local_and_returns_concrete_self() {
        let src = "struct Box[T]\n    value: T\nmethod Box.set(&mut self, value: T) -> Unit\n    self.value = value\nmethod Box.with_value(self, value: T) -> Box[T]\n    built = self\n    built.set(value)\n    built\nfn main() -> Int\n    b = Box(1)\n    c = b.with_value(42)\n    c.value\n";
        let mut p = crate::parser::parse(src).unwrap();
        crate::methods::prepare_program(&mut p).unwrap();
        assert!(p.items.iter().any(|i| matches!(i, Item::Fn(f)
            if f.name == "Box__Int__with_value" && type_params_of(f).is_empty())));
        crate::infer::infer_program(&p).unwrap();
    }

    #[test]
    fn ordinary_inference_does_not_accept_unknown_dict_keys() {
        let p = crate::parser::parse("fn main() -> Int ! alloc\n    d = Dict.new[Unknown, Int]()\n    0\n").unwrap();
        assert!(crate::infer::infer_program(&p).is_err());
    }

    #[test]
    fn generic_instance_method_uses_concrete_receiver_symbol() {
        let src = "fn identity_ref[T](value: &T) -> &T\n    value\nstruct Box[T]\n    value: T\nmethod Box.peek(&self) -> &T\n    identity_ref[T](&self.value)\nfn main() -> Int ! alloc\n    b = Box(1)\n    b.peek()\n    0\n";
        let mut p = crate::parser::parse(src).unwrap();
        crate::methods::prepare_program(&mut p).unwrap();
        assert!(p.items.iter().any(|i| matches!(i, Item::Fn(f)
            if f.name == "Box__Int__peek" && type_params_of(f).is_empty())));
        assert!(p.items.iter().any(|i| matches!(i, Item::Fn(f)
            if f.name == "identity_ref__Int" && type_params_of(f).is_empty())));
        crate::infer::infer_program(&p).unwrap();
    }

    #[test]
    fn free_generic_function_keeps_callee_first_symbol() {
        let p = crate::parser::parse("fn identity[T](value: T) -> T\n    value\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let f = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "identity" => Some(f), _ => None,
        }).unwrap();
        let int = Type::Named { name: "Int".into(), args: vec![], span: f.span };
        assert_eq!(specialized_name(f, &[int], &env), "identity__Int");
    }

    #[test]
    fn qualified_generic_receiver_keeps_its_full_name() {
        let mut p = crate::parser::parse("struct Box[T]\n    value: T\nmethod Box.peek(&self) -> Int\n    42\n").unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        let mut env = crate::infer::type_env_of_program(&p);
        let mut f = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "Box__peek" => Some(f.clone()),
            _ => None,
        }).unwrap();
        let def = env.structs.get("Box").unwrap().clone();
        env.structs.insert("pkg__Box".into(), def);
        f.name = "pkg__Box__peek".into();
        let int = Type::Named { name: "Int".into(), args: vec![], span: f.span };
        assert_eq!(specialized_name(&f, &[int], &env), "pkg__Box__Int__peek");
    }

    #[test]
    fn generic_struct_materializes_all_receiver_methods_for_vtables() {
        let src = "struct Box[K, V]\n    key: K\n    value: V\nmethod Box.at(&self) -> &V\n    &self.value\nmethod Box.len(&self) -> Int\n    1\nfn main() -> Int ! alloc\n    b = Box(1, \"one\")\n    b.len()\n";
        let mut p = crate::parser::parse(src).unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        monomorphize_structs_program(&mut p).unwrap();
        let names: HashSet<String> = p.items.iter().filter_map(|item| match item {
            Item::Fn(f) => Some(f.name.clone()), _ => None,
        }).collect();
        assert!(names.contains("Box__Int_String__at"));
        assert!(names.contains("Box__Int_String__len"));
        for name in ["Box__Int_String__at", "Box__Int_String__len"] {
            let method = p.items.iter().find_map(|item| match item {
                Item::Fn(f) if f.name == name => Some(f),
                _ => None,
            }).expect("specialized method");
            assert!(method.body.tail.is_some(), "{name} lost its return expression");
        }
    }
}

#[cfg(test)]
mod fixed_array_substitution_tests {
    use super::*;
    use crate::parser::{parse_fixed_array_template, parse_fixed_array_type};

    #[test]
    fn separate_type_and_const_namespaces_and_identity() {
        let t = parse_fixed_array_template("Array[List[T], N]", &["N".into()]).unwrap();
        assert_eq!(t.to_source(), "Array[List[T], N]");
        let int = *parse_fixed_array_type("Array[Int, 0]").unwrap().element;
        let types = HashMap::from([("T".into(), int.clone()), ("N".into(), int)]);
        assert!(instantiate_fixed_array(&t, &types, &HashMap::new()).is_err());
        let a = instantiate_fixed_array(&t, &types, &HashMap::from([("N".into(), 4)])).unwrap();
        let b = instantiate_fixed_array(&t, &types, &HashMap::from([("N".into(), 8)])).unwrap();
        assert_eq!(a.to_source(), "Array[List[Int], 4]");
        assert_ne!(fixed_array_specialization_key(&a), fixed_array_specialization_key(&b));
        assert_eq!(fixed_array_specialization_key(&a),
            fixed_array_specialization_key(&parse_fixed_array_type("Array[List[Int], 4]").unwrap()));
        assert!(a.check_literal_count(4).is_ok());
        assert!(a.check_literal_count(8).is_err());
        assert!(instantiate_fixed_array(&t, &types, &HashMap::from([("N".into(), -1)])).is_err());
        assert!(parse_fixed_array_template("Array[T, M]", &["N".into()]).is_err());
        assert!(parse_fixed_array_template("Array[T, N[Int]]", &["N".into()]).is_err());
    }

    #[test]
    fn zero_is_a_real_binding_not_an_unbound_default() {
        let t = parse_fixed_array_template("Array[Int, N]", &["N".into()]).unwrap();
        let a = instantiate_fixed_array(&t, &HashMap::new(), &HashMap::from([("N".into(), 0)])).unwrap();
        assert_eq!(a.length, 0);
        assert!(a.check_literal_count(0).is_ok());
    }
}
