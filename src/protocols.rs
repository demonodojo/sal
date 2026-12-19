//! Protocol contracts (`protocol P`) and header claims (`struct T impl P`).
//! Dynamic dispatch only through `any[P]`.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diag::{Diagnostic, ErrorCode, DiagResult};
use crate::infer::{infer_program_with_env, TypeEnv};
use crate::span::Span;

/// Lower a protocol used directly as a function parameter type to a fresh
/// independent generic parameter. A borrow stays a borrow, and any[P] is
/// never rewritten. Run after resolving the visible protocol namespace.
pub(crate) fn lower_implicit_protocol_parameters(
    prog: &mut Program, protocols: &HashMap<String, ProtocolDef>,
) -> DiagResult<()> {
    for item in &mut prog.items {
        let Item::Fn(f) = item else { continue };
        let is_extern = f.is_extern();
        let mut next = 0usize;
        for param in &mut f.params {
            let ty = match &mut param.ty {
                Type::Ref { inner, .. } => inner.as_mut(),
                other => other,
            };
            let Type::Named { name, args, span } = ty else { continue };
            if name == "any" || f.type_params.contains(name) { continue; }
            let Some(protocol) = protocols.get(name) else { continue };
            if is_extern {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "extern functions cannot use implicit protocol parameters", *span)]);
            }
            if protocol.type_params.len() != args.len() {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("protocol `{name}` expects {} type argument(s)", protocol.type_params.len()), *span)]);
            }
            // '
    prog.items.iter().any(|i| {
        matches!(i, Item::Protocol(_))
            || matches!(i, Item::Impl(_))
            || matches!(i, Item::Struct(s) if !s.protocols.is_empty())
            || matches!(i, Item::Enum(e) if !e.protocols.is_empty())
    })
}

/// The compiler's `drop(x)` (subplan 20, D4): a generic fn that takes `x` by value and returns,
/// so `x` moves into it and its release runs there, as `std::mem::drop`.
pub const DROP_FN: &str = "__sal_drop";

/// Rewrites each call `drop(x)` to `__sal_drop(x)` and adds that fn, unless the module defines
/// its own `drop`. Runs right after parsing, before methods and generics.
pub fn desugar_drop_calls(prog: &mut Program) {
    if prog.items.iter().any(|i| matches!(i, Item::Fn(f) if f.receiver.is_none() && (f.name == "drop" || f.name == DROP_FN))) {
        return;
    }
    let mut used = false;
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            crate::specialize::walk_block(
                &mut f.body,
                &mut |e| {
                    if let Expr::Call { func, args, .. } = e {
                        if let (Expr::Ident { name, .. }, 1) = (func.as_mut(), args.len()) {
                            if name == "drop" {
                                *name = DROP_FN.into();
                                used = true;
                            }
                        }
                    }
                },
                &mut |_| {},
            );
        }
    }
    if !used {
        return;
    }
    let src = format!("fn {DROP_FN}[T](x: T) -> Unit\n    ()\n");
    let Ok(parsed) = crate::parser::parse(&src) else { return };
    for item in parsed.items {
        if let Item::Fn(mut f) = item {
            // Its spans must not meet the module's in the span-keyed type tables.
            crate::specialize::shift_spans(&mut f, 1u64 << 31);
            prog.items.push(Item::Fn(f));
        }
    }
}

/// After `desugar_method_defs`, verify every `impl P` against existing `method T.m`.
pub fn check_program_protocols(prog: &Program, types: &TypeEnv) -> DiagResult<()> {
    check_protocol_bodies(prog, types)?;
    let protocols = &types.protocols;
    if let Some(p) = prog.items.iter().find_map(|i| match i {
        Item::Protocol(p) if p.name == DROP_PROTOCOL => Some(p),
        _ => None,
    }) {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "`Drop` is the compiler's protocol: it cannot be declared", p.span)]);
    }
    for item in &prog.items {
        match item {
            Item::Struct(s) => check_type_protocols(&s.name, &s.protocols, &s.type_params, s.span, types, &protocols)?,
            Item::Enum(e) => check_type_protocols(&e.name, &e.protocols, &e.type_params, e.span, types, &protocols)?,
            Item::Impl(i) => check_impl(prog, i, types, protocols)?,
            _ => {}
        }
    }
    Ok(())
}

/// Validate provided bodies against the protocol's abstract receiver before expanding them for
/// implementing types. Giving `self` type `any[P]` makes method lookup see only P's vtable.
/// `Self` is read as `any[P]` too, and `Self.s(…)` calls a stub with the signature of P's
/// static `s` (its body calls itself, so it has the declared type and effects and nothing else).
fn check_protocol_bodies(prog: &Program, types: &TypeEnv) -> DiagResult<()> {
    let mut checked = prog.clone();
    let mut env = types.clone();
    let mut synthetic = Vec::new();
    for item in &prog.items {
        let Item::Protocol(protocol) = item else { continue };
        // A pure required contract has no body to check. In particular a
        // generic factory with no parameters cannot infer its type arguments
        // from the synthetic recursive stub used for provided bodies.
        if !protocol.methods.iter().any(|m| m.body.is_some()) {
            continue;
        }
        let pspan = protocol.span;
        let any_p = Type::Named {
            name: "any".into(),
            args: vec![Type::Named { name: protocol.name.clone(), args: vec![], span: pspan }],
            span: pspan,
        };
        let sub = HashMap::from([("Self".to_string(), any_p.clone())]);
        let mut seen = protocol.clone();
        for m in &mut seen.methods {
            for p in &mut m.params {
                p.ty = crate::specialize::subst(&p.ty, &sub);
            }
            m.ret = crate::specialize::subst(&m.ret, &sub);
        }
        env.protocols.insert(protocol.name.clone(), seen.clone());
        let stub_prefix = format!("__protocol_static_{}", protocol.name);
        for m in seen.methods.iter().filter(|m| m.is_static) {
            let name = format!("{stub_prefix}__{}", m.name);
            let span = m.span;
            let call = Expr::Call {
                func: Box::new(Expr::Ident { name: name.clone(), span }),
                type_args: vec![],
                args: m.params.iter().map(|p| Expr::Ident { name: p.name.clone(), span }).collect(),
                span,
            };
            let stub = FnDef {
                name,
                receiver: None,
                self_mode: m.self_mode,
                self_ref: 0,
                method_kind: MethodKind::Method,
                type_params: protocol.type_params.clone(),
                generic_bounds: Vec::new(),
                params: m.params.clone(),
                ret: m.ret.clone(),
                effects: m.effects.clone(),
                body: Block { stmts: vec![], tail: Some(Box::new(call)), span },
                no_heap: false,
                arena: false,
                deprecated: None, extern_sym: None,
                span,
            };
            crate::infer::register_fn(&mut env, &stub);
            synthetic.push(Item::Fn(stub));
        }
        for method in &seen.methods {
            let Some(body) = &method.body else { continue };
            let span = method.span;
            let mut params = Vec::new();
            if !method.is_static {
                params.push(Param {
                    name: "self".into(),
                    ty: any_p.clone(),
                    mode: method.self_mode,
                    span,
                });
            }
            params.extend(method.params.iter().cloned());
            let mut body = body.clone();
            crate::specialize::subst_block(&mut body, &sub);
            resolve_self_statics(&mut body, protocol, &stub_prefix)?;
            synthetic.push(Item::Fn(FnDef {
                name: format!("__protocol_body_{}_{}", protocol.name, method.name),
                receiver: None,
                self_mode: method.self_mode,
                self_ref: method.self_ref,
                method_kind: MethodKind::Method,
                type_params: protocol.type_params.iter().chain(&method.type_params).cloned().collect(),
                generic_bounds: Vec::new(),
                params,
                ret: method.ret.clone(),
                effects: method.effects.clone(),
                body,
                no_heap: false,
                arena: false,
                deprecated: None, extern_sym: None,
                span,
            }));
        }
    }
    if synthetic.is_empty() {
        return Ok(());
    }
    checked.items.extend(synthetic);
    let inferred = infer_program_with_env(&checked, &env)?;
    crate::effects::check_effects_with_infer(&checked, &inferred)?;
    for ((start, end), (protocol, method, _)) in inferred.protocol_calls {
        let Some(pm) = env.protocols.get(&protocol).and_then(|p| p.methods.iter().find(|m| m.name == method)) else {
            continue;
        };
        for effect in &pm.effects {
            if let Some(f) = checked.items.iter().find_map(|item| match item {
                Item::Fn(f) if f.name.starts_with("__protocol_body_") && f.body.span.start <= start && end <= f.body.span.end => Some(f),
                _ => None,
            }) {
                if !f.effects.contains(effect) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EEffect,
                        format!("protocol method `{}` requires effect `{:?}`", method, effect),
                        Span { start, end, line: f.span.line, col: f.span.col },
                    )]);
                }
            }
        }
    }
    Ok(())
}

/// `Self.s(…)` in a protocol body: `s` must be a static of the protocol. In the abstract check
/// the call goes to the stub `{prefix}__s`; anything else on `Self` is `E_TYPE`.
fn resolve_self_statics(body: &mut Block, protocol: &ProtocolDef, prefix: &str) -> DiagResult<()> {
    let mut bad: Option<Diagnostic> = None;
    crate::specialize::walk_block(body, &mut |e| {
        let Expr::Call { func, type_args, span, .. } = e else { return };
        let Expr::Field { base, field, .. } = func.as_ref() else { return };
        let Expr::Ident { name, .. } = base.as_ref() else { return };
        if name != "Self" {
            return;
        }
        match protocol.methods.iter().find(|m| m.name == *field) {
            Some(m) if m.is_static && type_args.is_empty() => {
                **func = Expr::Ident { name: format!("{prefix}__{field}"), span: *span };
            }
            Some(m) if !m.is_static => {
                bad.get_or_insert(Diagnostic::new(
                    ErrorCode::EType,
                    format!("`Self.{field}` is an instance method of protocol `{}`: call it on a value", protocol.name),
                    *span,
                ));
            }
            _ => {
                bad.get_or_insert(Diagnostic::new(
                    ErrorCode::EType,
                    format!("protocol `{}` has no static `{field}`", protocol.name),
                    *span,
                ));
            }
        }
    }, &mut |_| {});
    match bad {
        Some(d) => Err(vec![d]),
        None => Ok(()),
    }
}

/// `Self` names the implementing type in a copy: `Self.s(…)` becomes `T.s(…)`.
fn rename_self(body: &mut Block, type_name: &str) {
    crate::specialize::walk_block(body, &mut |e| {
        if let Expr::Ident { name, .. } = e {
            if name == "Self" {
                *name = type_name.to_string();
            }
        }
    }, &mut |_| {});
}

/// Whether the signature of `m` names `Self` (such a method is not called through `any[P]`).
pub fn mentions_self(m: &ProtocolMethod) -> bool {
    fn ty(t: &Type) -> bool {
        match t {
            Type::Named { name, args, .. } => name == "Self" || args.iter().any(ty),
            Type::Ref { inner, .. } => ty(inner),
            Type::Fn { params, ret, .. } => params.iter().any(ty) || ty(ret),
            _ => false,
        }
    }
    ty(&m.ret) || m.params.iter().any(|p| ty(&p.ty))
}

/// Copy provided methods into each claimed type unless that type supplies an override.
pub fn instantiate_provided(prog: &mut Program) {
    let protocols = collect_protocols(prog);
    instantiate_provided_with_protocols(prog, &protocols);
}

/// Record standalone claims on types owned by this module for `any` coercions and vtables.
pub fn attach_local_impl_claims(prog: &mut Program) {
    let claims: Vec<(String, Vec<ProtocolClaim>)> = prog.items.iter().filter_map(|item| {
        let Item::Impl(imp) = item else { return None };
        let Type::Named { name, args, .. } = &imp.target else { return None };
        if !args.is_empty() { return None; }
        Some((name.clone(), imp.protocols.clone()))
    }).collect();
    for (name, added) in claims {
        for item in &mut prog.items {
            let protocols = match item {
                Item::Struct(s) if s.name == name => &mut s.protocols,
                Item::Enum(e) if e.name == name => &mut e.protocols,
                _ => continue,
            };
            protocols.extend(added.iter().cloned());
        }
    }
}

pub fn instantiate_provided_with_protocols(prog: &mut Program, protocols: &HashMap<String, ProtocolDef>) {
    let own_methods: HashSet<String> = prog.items.iter().filter_map(|item| match item {
        Item::Fn(f) => Some(f.name.clone()),
        _ => None,
    }).collect();
    let mut generated = Vec::new();
    for item in &prog.items {
        let (type_name, claims): (&str, &[ProtocolClaim]) = match item {
            // Generic claims initially support required methods and statics only.
            // Do not generate a provided method with an unparameterized self.
            Item::Struct(s) if s.type_params.is_empty() => (&s.name, &s.protocols),
            Item::Enum(e) => (&e.name, &e.protocols),
            Item::Impl(imp) => {
                if impl_type_params(&imp.target).is_some() {
                    instantiate_builtin_provided(imp, protocols, &own_methods, &mut generated);
                    continue;
                }
                let Type::Named { name, args, .. } = &imp.target else { continue };
                if !args.is_empty() { continue; }
                (name, &imp.protocols)
            }
            _ => continue,
        };
        for claim in claims {
            let Some(protocol) = protocols.get(&claim.name) else { continue };
            if protocol.type_params.len() != claim.args.len() {
                continue;
            }
            let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
            sub.insert("Self".into(), Type::Named { name: type_name.into(), args: vec![], span: claim.span });
            for method in &protocol.methods {
                let Some(body) = &method.body else { continue };
                let name = format!("{type_name}__{}", method.name);
                if own_methods.contains(&name) {
                    continue;
                }
                let span = method.span;
                let named = Type::Named { name: type_name.into(), args: vec![], span };
                let self_ty = match method.self_ref {
                    1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(named), span },
                    2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(named), span },
                    _ => named,
                };
                let mut params = Vec::new();
                if !method.is_static {
                    params.push(Param { name: "self".into(), ty: self_ty, mode: method.self_mode, span });
                }
                params.extend(method.params.iter().cloned().map(|mut p| {
                    p.ty = crate::specialize::subst(&p.ty, &sub);
                    p
                }));
                let mut body = body.clone();
                crate::specialize::subst_block(&mut body, &sub);
                rename_self(&mut body, type_name);
                generated.push(Item::Fn(FnDef {
                    name,
                    receiver: None,
                    self_mode: method.self_mode,
                    self_ref: if method.is_static { 0 } else { method.self_ref },
                    method_kind: if method.is_static { MethodKind::Static } else { MethodKind::Method },
                    type_params: method.type_params.clone(),
                    generic_bounds: Vec::new(),
                    params,
                    ret: crate::specialize::subst(&method.ret, &sub),
                    effects: method.effects.clone(),
                    body,
                    no_heap: false,
                    arena: false,
                    deprecated: None, extern_sym: None,
                    span,
                }));
            }
        }
    }
    // Each copy gets spans of its own: the inferred types are kept per span, so two types of
    // one module that share a provided body would otherwise overwrite each other's `self`.
    let stride = crate::specialize::max_span_end(prog) as u64 + 1;
    for (k, item) in generated.iter_mut().enumerate() {
        if let Item::Fn(f) = item {
            crate::specialize::shift_spans(f, (k as u64 + 1) * stride);
        }
    }
    prog.items.extend(generated);
}

fn impl_type_params(target: &Type) -> Option<Vec<String>> {
    let Type::Named { name, args, .. } = target else { return None };
    // Generic builtin impls carry all container parameters, including both
    // key and value for Dict. The parameters must be distinct.
    let arity = match name.as_str() {
        "List" | "Mutex" => 1,
        "Dict" => 2,
        _ => return None,
    };
    if args.len() != arity { return None; }
    let params: Vec<String> = args.iter().map(|arg| match arg {
        Type::Named { name, args, .. } if args.is_empty() => Some(name.clone()),
        _ => None,
    }).collect::<Option<_>>()?;
    if params.iter().collect::<HashSet<_>>().len() != params.len() { return None; }
    Some(params)
}

fn check_impl(prog: &Program, imp: &ImplDef, types: &TypeEnv, protocols: &HashMap<String, ProtocolDef>) -> DiagResult<()> {
    if impl_type_params(&imp.target).is_some() {
        return check_builtin_impl(prog, imp, protocols);
    }
    let Type::Named { name, args, .. } = &imp.target else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    };
    if !args.is_empty() {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    }
    if crate::methods::primitive_protocol_receiver(name) {
        for claim in &imp.protocols {
            let Some(protocol) = prog.items.iter().find_map(|item| match item {
                Item::Protocol(p) if p.name == claim.name => Some(p),
                _ => None,
            }) else {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "primitive impl must be in the protocol module", imp.span)]);
            };
            // Initial support is for explicit required instance methods.
            // Provided bodies and statics need separate dispatch auditing.
            if protocol.methods.iter().any(|m| m.is_static || m.body.is_some()
                || crate::methods::builtin_method(name, &m.name).is_some()) {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "primitive impl requires explicit non-builtin instance methods", imp.span)]);
            }
        }
        return check_type_protocols(name, &imp.protocols, &[], imp.span, types, protocols);
    }
    let type_params = if let Some(s) = types.structs.get(name) {
        &s.type_params
    } else if let Some(e) = types.enums.get(name) {
        &e.type_params
    } else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unknown impl target", imp.span)]);
    };
    let owns_type = prog.items.iter().any(|item| match item {
        Item::Struct(s) => s.name == *name,
        Item::Enum(e) => e.name == *name,
        _ => false,
    });
    for claim in &imp.protocols {
        let owns_protocol = prog.items.iter().any(|item| matches!(item, Item::Protocol(p) if p.name == claim.name));
        if !owns_type && !owns_protocol {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "impl must be in the type or protocol module", imp.span)]);
        }
    }
    check_type_protocols(name, &imp.protocols, type_params, imp.span, types, protocols)
}

fn check_builtin_impl(prog: &Program, imp: &ImplDef, protocols: &HashMap<String, ProtocolDef>) -> DiagResult<()> {
    let Some(_) = impl_type_params(&imp.target) else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    };
    let Type::Named { name: target_name, args, .. } = &imp.target else { unreachable!() };
    let elem = args[0].clone();
    for claim in &imp.protocols {
        let Some(p) = protocols.get(&claim.name) else {
            return Err(vec![Diagnostic::new(ErrorCode::EType, format!("`{}` is not a protocol", claim.name), claim.span)]);
        };
        if !prog.items.iter().any(|i| matches!(i, Item::Protocol(own) if own.name == claim.name)) {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "builtin impl must be in the protocol module", imp.span)]);
        }
        if p.type_params.len() != claim.args.len() {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "protocol type argument count mismatch", claim.span)]);
        }
        let sub: HashMap<String, Type> = p.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        for method in &p.methods {
            if method.is_static {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("protocol `{}` has a static `{}`: a builtin type cannot implement it", claim.name, method.name), imp.span)]);
            }
            if method.body.is_some() { continue; }
            let span = method.span;
            let int = Type::Named { name: "Int".into(), args: vec![], span };
            let unit = Type::Named { name: "Unit".into(), args: vec![], span };
            let boolean = Type::Named { name: "Bool".into(), args: vec![], span };
            let key_ref = Type::Ref { mutable: false, lifetime: None, inner: Box::new(elem.clone()), span };
            let (self_ref, params, ret) = match (target_name.as_str(), method.name.as_str()) {
                ("List", "len") => (1, vec![], int.clone()),
                ("List", "get") => (1, vec![int.clone()], Type::Ref { mutable: false, lifetime: None, inner: Box::new(elem.clone()), span }),
                ("List", "set") => (2, vec![int, elem.clone()], unit.clone()),
                ("List", "push") => (2, vec![elem.clone()], unit),
                ("List", "pop") => (2, vec![], elem.clone()),
                // Existing Dict methods only. Borrowed slots and builder
                // statics must be implemented before the full Mapping claim.
                ("Dict", "len") => (1, vec![], int.clone()),
                ("Dict", "has") => (1, vec![key_ref.clone()], boolean.clone()),
                ("Dict", "remove") => (2, vec![key_ref], boolean),
                ("Dict", "clear") => (2, vec![], unit.clone()),
                ("Mutex", "enter") => (1, vec![], Type::Ref { mutable: true, lifetime: None, inner: Box::new(elem.clone()), span }),
                ("Mutex", "leave") => (1, vec![], unit),
                _ => return Err(vec![Diagnostic::new(ErrorCode::EType, format!("{target_name} has no builtin method `{}`", method.name), span)]),
            };
            let actual: Vec<Type> = method.params.iter().map(|p| crate::specialize::subst(&p.ty, &sub)).collect();
            if method.self_ref != self_ref || !method.type_params.is_empty() || !method.effects.is_empty()
                || actual.len() != params.len() || !actual.iter().zip(&params).all(|(a,b)| types_equal_modulo_span(a,b))
                || !types_equal_modulo_span(&crate::specialize::subst(&method.ret, &sub), &ret)
            {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("builtin {target_name} method `{}` does not match protocol signature", method.name), span)]);
            }
        }
    }
    Ok(())
}

fn instantiate_builtin_provided(imp: &ImplDef, protocols: &HashMap<String, ProtocolDef>, own: &HashSet<String>, generated: &mut Vec<Item>) {
    let Some(type_params) = impl_type_params(&imp.target) else { return };
    let Type::Named { name: target_name, .. } = &imp.target else { return };
    for claim in &imp.protocols {
        let Some(protocol) = protocols.get(&claim.name) else { continue };
        if protocol.type_params.len() != claim.args.len() { continue; }
        let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        sub.insert("Self".into(), imp.target.clone());
        for method in &protocol.methods {
            let Some(body) = &method.body else { continue };
            let name = format!("{target_name}__{}", method.name);
            if own.contains(&name) { continue; }
            let span = method.span;
            let self_ty = match method.self_ref {
                1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(imp.target.clone()), span },
                2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(imp.target.clone()), span },
                _ => imp.target.clone(),
            };
            let mut params = vec![Param { name: "self".into(), ty: self_ty, mode: method.self_mode, span }];
            params.extend(method.params.iter().cloned().map(|mut p| { p.ty = crate::specialize::subst(&p.ty, &sub); p }));
            let mut body = body.clone();
            crate::specialize::subst_block(&mut body, &sub);
            generated.push(Item::Fn(FnDef {
                name, receiver: None, self_mode: method.self_mode, self_ref: method.self_ref,
                method_kind: MethodKind::Method,
                type_params: type_params.iter().chain(&method.type_params).cloned().collect(),
                generic_bounds: Vec::new(),
                params, ret: crate::specialize::subst(&method.ret, &sub), effects: method.effects.clone(),
                body, no_heap: false, arena: false, deprecated: None, extern_sym: None, span,
            }));
        }
    }
}

fn collect_protocols(prog: &Program) -> HashMap<String, ProtocolDef> {
    let mut out = HashMap::new();
    for item in &prog.items {
        if let Item::Protocol(p) = item {
            out.insert(p.name.clone(), p.clone());
        }
    }
    out
}

fn check_type_protocols(
    type_name: &str,
    claims: &[ProtocolClaim],
    type_params: &[String],
    type_span: Span,
    types: &TypeEnv,
    protocols: &HashMap<String, ProtocolDef>,
) -> DiagResult<()> {
    if claims.is_empty() {
        return Ok(());
    }
    let generic = !type_params.is_empty();
    let mut seen = HashSet::new();
    for claim in claims {
        if !seen.insert(claim.name.clone()) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("protocol `{}` repeated in impl clause", claim.name),
                claim.span,
            )]);
        }
        if claim.name == DROP_PROTOCOL {
            if generic {
                return Err(vec![Diagnostic::new(ErrorCode::EParse, "generic type cannot implement Drop", claim.span)]);
            }
            check_drop_impl(type_name, claim, types)?;
            continue;
        }
        let Some(pdef) = protocols.get(&claim.name) else {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("`{}` is not a protocol", claim.name),
                claim.span,
            )]);
        };
        if pdef.type_params.len() != claim.args.len() {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("protocol `{}` expects {} type arguments, found {}", claim.name, pdef.type_params.len(), claim.args.len()),
                claim.span,
            )]);
        }
        // Generic claims use explicit type arguments for required statics.
        // Provided bodies and method-local generics still need specialization.
        if generic && (pdef.type_params.is_empty() || pdef.methods.iter().any(|m| m.body.is_some() || !m.type_params.is_empty())) {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "generic impl currently requires a parameterized protocol with required methods and statics", claim.span)]);
        }
        let receiver_args: Vec<Type> = type_params.iter().map(|name| Type::Named {
            name: name.clone(), args: vec![], span: claim.span,
        }).collect();
        let mut sub: HashMap<String, Type> = pdef.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        sub.insert("Self".into(), Type::Named { name: type_name.into(), args: receiver_args.clone(), span: claim.span });
        for pm in &pdef.methods {
            let mangled = format!("{type_name}__{}", pm.name);
            if pm.is_static != types.statics.contains(&mangled) && types.fns.contains_key(&mangled) {
                let (want, got) = if pm.is_static { ("static", "method") } else { ("method", "static") };
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("`{type_name}.{}` must be a {want} for protocol `{}`, found a {got}", pm.name, claim.name),
                    claim.span,
                )]);
            }
            let Some((fparams, fret)) = types.fns.get(&mangled) else {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!(
                        "type `{type_name}` missing method `{}` required by protocol `{}`",
                        pm.name, claim.name
                    ),
                    claim.span,
                )]);
            };
            let mut instantiated = pm.clone();
            for param in &mut instantiated.params {
                param.ty = crate::specialize::subst(&param.ty, &sub);
            }
            instantiated.ret = crate::specialize::subst(&instantiated.ret, &sub);
            let (raw_params, raw_ret) = if generic {
                let Some(f) = types.fn_defs.get(&mangled) else {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, "generic impl needs a declared method", pm.span)]);
                };
                if crate::specialize::type_params_of(f) != type_params {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("method `{mangled}` must inherit its receiver type parameters"), pm.span)]);
                }
                (f.params.iter().map(|p| p.ty.clone()).collect(), f.ret.clone())
            } else if !pm.type_params.is_empty() {
                let Some(f) = types.fn_defs.get(&mangled) else { unreachable!() };
                if f.type_params.len() != pm.type_params.len() {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("method `{mangled}` type parameter count mismatch"), pm.span)]);
                }
                let rename: HashMap<String, Type> = f.type_params.iter().cloned().zip(pm.type_params.iter().map(|name| Type::Named { name: name.clone(), args: vec![], span: pm.span })).collect();
                (f.params.iter().map(|p| crate::specialize::subst(&p.ty, &rename)).collect(), crate::specialize::subst(&f.ret, &rename))
            } else {
                (fparams.clone(), fret.clone())
            };
            if let Err(d) = method_matches_protocol(type_name, &receiver_args, &instantiated, &raw_params, &raw_ret, types, &mangled) {
                return Err(vec![d]);
            }
        }
    }
    let _ = type_span;
    Ok(())
}

/// `impl Drop` (subplan 20, D1): a struct (not an enum) with `method T.drop(&mut self) -> Unit`.
/// Its effects are free here, but not `gpu`/`tpu` (D6): whoever holds the value needs them.
fn check_drop_impl(type_name: &str, claim: &ProtocolClaim, types: &TypeEnv) -> DiagResult<()> {
    let err = |code: ErrorCode, msg: String| Err(vec![Diagnostic::new(code, msg, claim.span)]);
    if !claim.args.is_empty() {
        return err(ErrorCode::EType, "protocol `Drop` takes no type arguments".into());
    }
    if !types.structs.contains_key(type_name) {
        return err(ErrorCode::EType, format!("`impl Drop` needs a struct; `{type_name}` is not one"));
    }
    let mangled = format!("{type_name}__drop");
    let Some((params, ret)) = types.fns.get(&mangled) else {
        return err(ErrorCode::EType, format!("type `{type_name}` missing method `drop` required by protocol `Drop`"));
    };
    let self_ok = types.fn_defs.get(&mangled).is_some_and(|f| f.self_ref == 2)
        && params.len() == 1
        && matches!(&params[0], Type::Ref { mutable: true, inner, .. }
            if matches!(inner.as_ref(), Type::Named { name, args, .. } if name == type_name && args.is_empty()));
    if types.statics.contains(&mangled) || !self_ok {
        return err(ErrorCode::EType, format!("`{type_name}.drop` must be `method {type_name}.drop(&mut self) -> Unit`"));
    }
    if !matches!(ret, Type::Named { name, args, .. } if name == "Unit" && args.is_empty()) {
        return err(ErrorCode::EType, format!("`{type_name}.drop` must return `Unit`"));
    }
    if let Some(f) = types.fn_defs.get(&mangled) {
        if f.effects.iter().any(|e| matches!(e, Effect::Gpu | Effect::Tpu)) {
            return err(ErrorCode::EEffect, format!("`{type_name}.drop` cannot declare `gpu` or `tpu`"));
        }
    }
    Ok(())
}

fn method_matches_protocol(
    type_name: &str,
    receiver_args: &[Type],
    pm: &ProtocolMethod,
    fparams: &[Type],
    fret: &Type,
    types: &TypeEnv,
    mangled: &str,
) -> Result<(), Diagnostic> {
    let named_self = Type::Named {
        name: type_name.to_string(),
        args: receiver_args.to_vec(),
        span: pm.span,
    };
    if pm.is_static {
        return static_matches_protocol(pm, fparams, fret, types, mangled);
    }
    let expected_self = match pm.self_ref {
        1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(named_self), span: pm.span },
        2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(named_self), span: pm.span },
        _ => named_self,
    };
    if fparams.is_empty() {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` missing `self`"),
            pm.span,
        ));
    }
    if !types_equal_modulo_span(&fparams[0], &expected_self) {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!(
                "method `{mangled}` self type mismatch for protocol `{}`",
                pm.name
            ),
            pm.span,
        ));
    }
    let want_params: Vec<Type> = pm.params.iter().map(|p| p.ty.clone()).collect();
    if fparams.len() != want_params.len() + 1 {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` arity mismatch for protocol `{}`", pm.name),
            pm.span,
        ));
    }
    for (got, want) in fparams.iter().skip(1).zip(want_params.iter()) {
        if !types_equal_modulo_span(got, want) {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` parameter mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
    }
    if !types_equal_modulo_span(fret, &pm.ret) {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` return mismatch for protocol `{}`", pm.name),
            pm.span,
        ));
    }
    if let Some(fdef) = types.fn_defs.get(mangled) {
        if fdef.effects != pm.effects {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` effects mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
        if fdef.self_mode != pm.self_mode {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` self mode mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
    }
    Ok(())
}

fn static_matches_protocol(
    pm: &ProtocolMethod,
    fparams: &[Type],
    fret: &Type,
    types: &TypeEnv,
    mangled: &str,
) -> Result<(), Diagnostic> {
    let mismatch = |what: &str| Diagnostic::new(
        ErrorCode::EType,
        format!("static `{mangled}` {what} mismatch with protocol static `{}`", pm.name),
        pm.span,
    );
    if fparams.len() != pm.params.len() {
        return Err(mismatch("arity"));
    }
    if !fparams.iter().zip(&pm.params).all(|(got, want)| types_equal_modulo_span(got, &want.ty)) {
        return Err(mismatch("parameter"));
    }
    if !types_equal_modulo_span(fret, &pm.ret) {
        return Err(mismatch("return"));
    }
    if types.fn_defs.get(mangled).is_some_and(|f| f.effects != pm.effects) {
        return Err(mismatch("effects"));
    }
    Ok(())
}

/// Collect only explicit primitive claims; their signatures are checked by
/// check_program_protocols before this evidence can be used by compilation.
pub(crate) fn record_primitive_claims(env: &mut TypeEnv, prog: &Program) {
    for item in &prog.items {
        let Item::Impl(imp) = item else { continue };
        let Type::Named { name, args, .. } = &imp.target else { continue };
        if !args.is_empty() || !crate::methods::primitive_protocol_receiver(name) { continue; }
        let claims = env.primitive_protocols.entry(name.clone()).or_default();
        for claim in &imp.protocols {
            if !claims.iter().any(|c| c.name == claim.name && same_protocol_args(&c.args, &claim.args)) {
                claims.push(claim.clone());
            }
        }
    }
}

fn same_protocol_args(a: &[Type], b: &[Type]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| types_equal_modulo_span(a, b))
}

/// Check concrete nominal evidence (not structural method-name matching).
/// Generic container builtin claims and abstract forwarding are not yet
/// supported here. The bounded compilation gate stays closed.
pub(crate) fn concrete_protocol_evidence(env: &TypeEnv, ty: &Type, want: &ProtocolClaim) -> bool {
    let Some(protocol) = env.protocols.get(&want.name) else { return false };
    if protocol.type_params.len() != want.args.len() { return false; }
    let Type::Named { name, args, .. } = ty else { return false };
    let (claims, params): (&[ProtocolClaim], &[String]) = if let Some(s) = env.structs.get(name) {
        (&s.protocols, &s.type_params)
    } else if let Some(e) = env.enums.get(name).or_else(|| env.opaque_enums.get(name)) {
        (&e.protocols, &e.type_params)
    } else if let Some(p) = env.primitive_protocols.get(name) {
        (p, &[])
    } else {
        return false;
    };
    if params.len() != args.len() { return false; }
    let sub: HashMap<String, Type> = params.iter().cloned().zip(args.iter().cloned()).collect();
    claims.iter().any(|claim| {
        claim.name == want.name && same_protocol_args(
            &claim.args.iter().map(|a| crate::specialize::subst(a, &sub)).collect::<Vec<_>>(),
            &want.args)
    })
}

/// Check already-bound concrete arguments against every declared constraint,
/// including constraints that are unused in the function body.
pub(crate) fn validate_concrete_bounds(
    env: &TypeEnv, bounds: &[GenericBound], sub: &HashMap<String, Type>, span: Span,
) -> DiagResult<()> {
    validate_bounds_in_scope(env, bounds, sub, &[], &[], span)
}

/// Abstract parameters shadow concrete names. A forwarded argument is
/// accepted only when the caller's own declaration entails the same claim.
pub(crate) fn validate_bounds_in_scope(
    env: &TypeEnv, bounds: &[GenericBound], sub: &HashMap<String, Type>,
    caller_params: &[String], caller_bounds: &[GenericBound], span: Span,
) -> DiagResult<()> {
    for bound in bounds {
        let Some(ty) = sub.get(&bound.parameter) else {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                format!("missing type argument for constrained parameter `{}`", bound.parameter), span)]);
        };
        for claim in &bound.protocols {
            let want = ProtocolClaim {
                name: claim.name.clone(),
                args: claim.args.iter().map(|arg| crate::specialize::subst(arg, sub)).collect(),
                span: claim.span,
            };
            let abstract_name = match ty {
                Type::Named { name, args, .. } if args.is_empty() && caller_params.contains(name) => Some(name),
                _ => None,
            };
            let evidence = if let Some(name) = abstract_name {
                env.protocols.get(&want.name).is_some_and(|p| p.type_params.len() == want.args.len())
                    && caller_bounds.iter().filter(|b| &b.parameter == name)
                        .flat_map(|b| &b.protocols)
                        .any(|c| c.name == want.name && same_protocol_args(&c.args, &want.args))
            } else {
                concrete_protocol_evidence(env, ty, &want)
            };
            if !evidence {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("type argument for `{}` does not implement protocol `{}`", bound.parameter, claim.name), span)]);
            }
        }
    }
    Ok(())
}

/// A bounded struct must satisfy its contract even when it is only
/// mentioned in a type annotation and no constructor or method is invoked.
/// Resolve a required method using only the caller's declared evidence.
pub(crate) fn abstract_method_signature(
    env: &TypeEnv, caller: &FnDef, receiver: &Type, field: &str, span: Span,
) -> DiagResult<ProtocolMethod> {
    let Type::Named { name, args, .. } = receiver else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "expected abstract type parameter", span)]);
    };
    if !args.is_empty() || !caller.type_params.contains(name) {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "expected abstract type parameter", span)]);
    }
    let mut found = None;
    for bound in caller.generic_bounds.iter().filter(|b| &b.parameter == name) {
        for claim in &bound.protocols {
            let Some(protocol) = env.protocols.get(&claim.name) else {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("unknown protocol `{}`", claim.name), claim.span)]);
            };
            if protocol.type_params.len() != claim.args.len() {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "incorrect protocol argument count", claim.span)]);
            }
            for method in protocol.methods.iter().filter(|m| m.name == field && !m.is_static) {
                if found.is_some() {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("ambiguous constrained method `{field}`"), span)]);
                }
                if !method.type_params.is_empty() || method.self_ref != 1 {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, "initial constrained dispatch supports shared non-generic instance methods only", span)]);
                }
                let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
                sub.insert("Self".into(), receiver.clone());
                let mut signature = method.clone();
                for p in &mut signature.params {
                    p.ty = crate::specialize::subst(&p.ty, &sub);
                }
                signature.ret = crate::specialize::subst(&signature.ret, &sub);
                found = Some(signature);
            }
        }
    }
    found.ok_or_else(|| vec![Diagnostic::new(ErrorCode::EType, format!("type parameter `{name}` has no bound providing method `{field}`"), span)])
}

pub(crate) fn validate_struct_bounds(
    env: &TypeEnv, def: &StructDef, args: &[Type], span: Span,
) -> DiagResult<()> {
    if def.generic_bounds.is_empty() { return Ok(()); }
    if def.type_params.len() != args.len() {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            format!("struct `{}` has incorrect type argument count", def.name), span)]);
    }
    let sub: HashMap<String, Type> = def.type_params.iter().cloned().zip(args.iter().cloned()).collect();
    let caller_name = env.current_fn.borrow();
    if let Some(caller) = env.fn_defs.get(caller_name.as_str()) {
        return validate_bounds_in_scope(env, &def.generic_bounds, &sub,
            &caller.type_params, &caller.generic_bounds, span);
    }
    validate_concrete_bounds(env, &def.generic_bounds, &sub, span)
}

pub(crate) fn types_equal_modulo_span(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (
            Type::Named { name: na, args: aa, .. },
            Type::Named { name: nb, args: ab, .. },
        ) => na == nb && aa.len() == ab.len() && aa.iter().zip(ab).all(|(x, y)| types_equal_modulo_span(x, y)),
        (Type::Tensor { elem: ea, dims: da, place: pa, .. }, Type::Tensor { elem: eb, dims: db, place: pb, .. }) => {
            ea == eb && da == db && pa == pb
        }
        (Type::Fn { params: pa, ret: ra, effects: ea, .. }, Type::Fn { params: pb, ret: rb, effects: eb, .. }) => {
            ea == eb
                && pa.len() == pb.len()
                && pa.iter().zip(pb).all(|(x, y)| types_equal_modulo_span(x, y))
                && types_equal_modulo_span(ra, rb)
        }
        (Type::Ref { mutable: ma, inner: ia, .. }, Type::Ref { mutable: mb, inner: ib, .. }) => {
            ma == mb && types_equal_modulo_span(ia, ib)
        }
        _ => false,
    }
}

/// Whether nominal type `type_name` claimed protocol `protocol` in its header.
pub fn type_claims_protocol(types: &TypeEnv, type_name: &str, protocol: &str) -> bool {
    if let Some(s) = types.structs.get(type_name) {
        return s.protocols.iter().any(|p| p.name == protocol);
    }
    if let Some(e) = types.enums.get(type_name) {
        return e.protocols.iter().any(|p| p.name == protocol);
    }
    false
}

/// Resolve a nominal protocol claim for a particular receiver type, before
/// lowering syntax to methods. Unlike type_claims_protocol this preserves
/// generic arguments. It never accepts a type just because it has methods
/// with matching names. Builtin claims require separate explicit registration.
pub(crate) fn nominal_protocol_args(
    types: &TypeEnv,
    receiver: &Type,
    protocol: &str,
) -> DiagResult<Option<Vec<Type>>> {
    let mut receiver = receiver;
    while let Type::Ref { inner, .. } = receiver {
        receiver = inner;
    }
    let Type::Named { name, args, span } = receiver else { return Ok(None) };
    let (params, claims) = if let Some(s) = types.structs.get(name) {
        (&s.type_params, &s.protocols)
    } else if let Some(e) = types.enums.get(name) {
        (&e.type_params, &e.protocols)
    } else {
        return Ok(None);
    };
    if !claims.iter().any(|c| c.name == protocol) {
        return Ok(None);
    }
    if params.len() != args.len() {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            format!("cannot resolve protocol `{protocol}` on incompletely applied type `{name}`"), *span)]);
    }
    let sub: HashMap<String, Type> = params.iter().cloned().zip(args.iter().cloned()).collect();
    let mut found: Option<Vec<Type>> = None;
    for claim in claims.iter().filter(|c| c.name == protocol) {
        let instantiated: Vec<Type> = claim.args.iter()
            .map(|arg| crate::specialize::subst(arg, &sub)).collect();
        if let Some(previous) = &found {
            if previous.len() != instantiated.len()
                || !previous.iter().zip(&instantiated).all(|(a, b)| types_equal_modulo_span(a, b)) {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("conflicting claims of `{protocol}` on `{name}`"), claim.span)]);
            }
        } else {
            found = Some(instantiated);
        }
    }
    Ok(found)
}

/// A MutableMapping claim must agree with the Mapping claim on both key and
/// value. This check is intentionally independent of concrete type names.
pub(crate) fn nominal_mapping_args(
    types: &TypeEnv,
    receiver: &Type,
    mutable: bool,
) -> DiagResult<Option<(Type, Type)>> {
    let shared = nominal_protocol_args(types, receiver, "Mapping")?;
    let write = if mutable {
        nominal_protocol_args(types, receiver, "MutableMapping")?
    } else {
        None
    };
    let Some(shared) = shared else {
        if write.is_some() {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "MutableMapping requires a matching Mapping claim", receiver.span())]);
        }
        return Ok(None);
    };
    if shared.len() != 2 {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "Mapping requires key and value type arguments", receiver.span())]);
    }
    if mutable {
        let Some(write) = write else { return Ok(None) };
        if write.len() != 2 || !shared.iter().zip(&write).all(|(a, b)| types_equal_modulo_span(a, b)) {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "MutableMapping key/value arguments must match Mapping", receiver.span())]);
        }
    }
    Ok(Some((shared[0].clone(), shared[1].clone())))
}

/// A literal's contextual type must have a builder for the same key/value
/// pair that it exposes through Mapping. MutableMapping is not required:
/// persistent and immutable maps may implement the consuming builder.
pub(crate) fn nominal_mapping_builder_args(
    types: &TypeEnv,
    target: &Type,
) -> DiagResult<Option<(Type, Type)>> {
    let Some(builder) = nominal_protocol_args(types, target, "MappingBuilder")? else {
        return Ok(None);
    };
    let Some((key, value)) = nominal_mapping_args(types, target, false)? else {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "MappingBuilder requires a matching Mapping claim", target.span())]);
    };
    if builder.len() != 2 || !types_equal_modulo_span(&key, &builder[0])
        || !types_equal_modulo_span(&value, &builder[1]) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "MappingBuilder key/value arguments must match Mapping", target.span())]);
    }
    Ok(Some((key, value)))
}

pub fn protocol_def<'a>(types: &'a TypeEnv, name: &str) -> Option<&'a ProtocolDef> {
    types.protocols.get(name)
}

pub fn vtable_global(type_name: &str, protocol: &str) -> String {
    format!("sal_vtable_{type_name}_{protocol}")
}

pub fn any_coerce_vtable(type_name: &str, protocol: &str) -> String {
    vtable_global(type_name, protocol)
}

/// A slot of the vtable: neither generic nor `static`.
pub(crate) fn dynamic(m: &ProtocolMethod) -> bool {
    m.type_params.is_empty() && !m.is_static
}

pub fn method_slot(protocol: &ProtocolDef, method: &str) -> Option<usize> {
    protocol.methods.iter().filter(|m| dynamic(m)).position(|m| m.name == method)
}

pub fn drop_slot(protocol: &ProtocolDef) -> usize {
    protocol.methods.iter().filter(|m| dynamic(m)).count()
}

/// Build vtable entries: each method fn name, then drop thunk name.
pub fn vtable_entries(type_name: &str, protocol: &ProtocolDef) -> Vec<String> {
    let mut out: Vec<String> = protocol
        .methods
        .iter()
        .filter(|m| dynamic(m))
        .map(|m| format!("{type_name}__{}", m.name))
        .collect();
    out.push(format!("sal_any_drop_{type_name}"));
    out
}

#[cfg(test)]
mod dict_protocol_tests {
    use super::*;

    fn validate(source: &str) -> DiagResult<()> {
        let prog = crate::parser::parse(source).map_err(|d| vec![d])?;
        let protocols = collect_protocols(&prog);
        let imp = prog.items.iter().find_map(|item| match item {
            Item::Impl(i) => Some(i),
            _ => None,
        }).expect("impl");
        check_builtin_impl(&prog, imp, &protocols)
    }

    #[test]
    fn dict_builtin_accepts_two_generic_arguments_and_existing_queries() {
        assert!(validate("protocol Query[K, V]\n    method len(&self) -> Int\n    method has(&self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_ok());
    }

    #[test]
    fn dict_builtin_checks_key_type_and_mutable_receiver() {
        assert!(validate("protocol Query[K, V]\n    method has(&self, key: &V) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method remove(&self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method remove(&mut self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_ok());
    }

    #[test]
    fn dict_builtin_rejects_repeated_type_parameter_and_unknown_method() {
        assert!(validate("protocol Query[K, V]\n    method len(&self) -> Int\nimpl Dict[A, A] Query[A, A]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method unknown(&self) -> Int\nimpl Dict[A, B] Query[A, B]\n").is_err());
    }
}

#[cfg(test)]
mod generic_nominal_claim_tests {
    use super::*;

    fn validate(source: &str) -> DiagResult<()> {
        let mut prog = crate::parser::parse(source).map_err(|d| vec![d])?;
        crate::methods::desugar_method_defs(&mut prog)?;
        let env = crate::infer::type_env_of_program(&prog);
        check_program_protocols(&prog, &env)
    }

    #[test]
    fn generic_claim_checks_unerased_parameters() {
        let source = "protocol Read[K, V]\n    method at(&self, key: &K) -> &V\nstruct Slot[A, B] impl Read[A, B]\n    key: A\n    value: B\nmethod Slot.at(&self, key: &A) -> &B\n    &self.value\n";
        assert!(validate(source).is_ok());
        assert!(validate(&source.replace("key: &A) -> &B", "key: &B) -> &B")).is_err());
        assert!(validate(&source.replace("-> &B\n", "-> &A\n")).is_err());
        assert!(validate(&source.replace("Read[A, B]", "Read[B, A]")).is_err());
    }

    #[test]
    fn generic_claim_rejects_missing_method() {
        assert!(validate("protocol Read[V]\n    method at(&self) -> &V\nstruct Slot[V] impl Read[V]\n    value: V\n").is_err());
    }
}

#[cfg(test)]
mod generic_builder_claim_tests {
    use super::*;

    #[test]
    fn generic_builder_static_returns_parameterized_self() {
        let src = "protocol Builder[K, V]\n    static build_empty() -> Self ! alloc\nstruct Store[A, B] impl Builder[A, B]\n    entries: Dict[A, B]\nstatic Store.build_empty() -> Store[A, B] ! alloc\n    Store(Dict.new[A, B]())\n";
        let validate = |s: &str| -> DiagResult<()> {
            let mut p = crate::parser::parse(s).map_err(|d| vec![d])?;
            crate::methods::desugar_method_defs(&mut p)?;
            let env = crate::infer::type_env_of_program(&p);
            check_program_protocols(&p, &env)
        };
        assert!(validate(src).is_ok());
        assert!(validate(&src.replace("-> Store[A, B]", "-> Store[B, A]")).is_err());
        assert!(validate(&src.replace("static Store.build_empty() -> Store[A, B] ! alloc", "static Store.build_empty() -> Store[A, B]")).is_err());
    }
}

#[cfg(test)]
mod nominal_mapping_resolution_tests {
    use super::*;

    fn env(src: &str) -> TypeEnv {
        let program = crate::parser::parse(src).unwrap();
        crate::infer::type_env_of_program(&program)
    }

    fn named(name: &str, args: Vec<Type>) -> Type {
        Type::Named { name: name.into(), args, span: Span::default() }
    }

    #[test]
    fn resolves_receiver_parameters_not_protocol_parameter_names() {
        let types = env("struct Store[A, B] impl Mapping[B, A], MutableMapping[B, A]\n    key: B\n    value: A\n");
        let store = named("Store", vec![named("Int", vec![]), named("String", vec![])]);
        let (key, value) = nominal_mapping_args(&types, &store, true).unwrap().unwrap();
        assert!(types_equal_modulo_span(&key, &named("String", vec![])));
        assert!(types_equal_modulo_span(&value, &named("Int", vec![])));
    }

    #[test]
    fn immutable_builder_has_no_mutable_mapping_requirement() {
        let types = env("struct Frozen[A, B] impl Mapping[A, B], MappingBuilder[A, B]\n    key: A\n    value: B\nstruct Wrong[A, B] impl Mapping[A, B], MappingBuilder[B, A]\n    key: A\n    value: B\nstruct BuilderOnly[A, B] impl MappingBuilder[A, B]\n    key: A\n    value: B\n");
        let args = vec![named("String", vec![]), named("Int", vec![])];
        let frozen = named("Frozen", args.clone());
        assert!(nominal_mapping_builder_args(&types, &frozen).unwrap().is_some());
        assert!(nominal_mapping_args(&types, &frozen, true).unwrap().is_none());
        assert!(nominal_mapping_builder_args(&types, &named("Wrong", args.clone())).is_err());
        assert!(nominal_mapping_builder_args(&types, &named("BuilderOnly", args)).is_err());
    }

    #[test]
        fn rejects_inconsistent_mutable_claim_and_requires_nominal_conformance() {
        let types = env("struct Store[A, B] impl Mapping[A, B], MutableMapping[B, A]\n    key: A\n    value: B\nstruct Lookalike\n    value: Int\n");
        let store = named("Store", vec![named("Int", vec![]), named("String", vec![])]);
        assert!(nominal_mapping_args(&types, &store, true).is_err());
        assert!(nominal_mapping_args(&types, &store, false).unwrap().is_some());
        assert!(nominal_mapping_args(&types, &named("Lookalike", vec![]), false).unwrap().is_none());
    }
}

#[cfg(test)]
mod concrete_generic_bound_tests {
    use super::*;
    #[test]
    fn nominal_evidence_not_method_names() {
        let src = "protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nstruct Good impl Ord\n    value: Int\nstruct Bad\n    value: Int\nmethod Bad.compare(&self, other: &Bad) -> Int\n    0\nfn check[T: Ord](x: T) -> Int\n    42\n";
        let p = crate::parser::parse_with_generic_bounds(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let f = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "check" => Some(f), _ => None,
        }).unwrap();
        for (name, expected) in [("Int", true), ("Good", true), ("Bad", false), ("String", false)] {
            let ty = Type::Named { name: name.into(), args: vec![], span: f.span };
            let sub = HashMap::from([("T".into(), ty)]);
            assert_eq!(validate_concrete_bounds(&env, &f.generic_bounds, &sub, f.span).is_ok(), expected);
        }
        assert!(validate_concrete_bounds(&env, &f.generic_bounds, &HashMap::new(), f.span).is_err());
    }
}

#[cfg(test)]
mod generic_struct_bound_tests {
    use super::*;
    #[test]
    fn bounded_struct_arguments_require_nominal_evidence() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nstruct Store[K: Ord, V]\n    key: K\n    value: V\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let def = &env.structs["Store"];
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: def.span };
        assert!(validate_struct_bounds(&env, def, &[named("Int"), named("String")], def.span).is_ok());
        assert!(validate_struct_bounds(&env, def, &[named("String"), named("Int")], def.span).is_err());
        assert!(validate_struct_bounds(&env, def, &[named("Unknown"), named("Int")], def.span).is_err());
        assert!(validate_struct_bounds(&env, def, &[named("Int")], def.span).is_err());
    }
}

#[cfg(test)]
mod forwarded_generic_bound_tests {
    use super::*;
    #[test]
    fn forwarding_requires_matching_nominal_claim_and_arguments() {
        let p = crate::parser::parse_with_generic_bounds("protocol P[V]\n    method len(&self) -> Int\nfn target[T: P[V], V](x: T, y: V) -> Int\n    42\nfn caller[K: P[W], W](x: K, y: W) -> Int\n    0\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let target = &env.fn_defs["target"];
        let caller = &env.fn_defs["caller"];
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: target.span };
        let sub = HashMap::from([("T".into(), named("K")), ("V".into(), named("W"))]);
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &caller.type_params, &caller.generic_bounds, target.span).is_ok());
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &caller.type_params, &[], target.span).is_err());
        let mismatch = HashMap::from([("T".into(), named("K")), ("V".into(), named("Int"))]);
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &mismatch, &caller.type_params, &caller.generic_bounds, target.span).is_err());
    }

    #[test]
    fn abstract_parameter_does_not_inherit_homonymous_concrete_claim() {
        let p = crate::parser::parse_with_generic_bounds("protocol P\n    method len(&self) -> Int\nstruct K impl P\n    value: Int\nfn target[T: P](x: T) -> Int\n    42\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let target = &env.fn_defs["target"];
        let sub = HashMap::from([("T".into(), Type::Named { name: "K".into(), args: vec![], span: target.span })]);
        assert!(validate_concrete_bounds(&env, &target.generic_bounds, &sub, target.span).is_ok());
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &["K".into()], &[], target.span).is_err());
    }
}
 is reserved for compiler-generated names, not source identifiers.
            let fresh = loop {
                let candidate = format!("$protocol_arg_{next}");
                next += 1;
                if !f.type_params.contains(&candidate) { break candidate; }
            };
            let claim = ProtocolClaim { name: name.clone(), args: std::mem::take(args), span: *span };
            f.type_params.push(fresh.clone());
            f.generic_bounds.push(GenericBound {
                parameter: fresh.clone(), protocols: vec![claim], span: *span,
            });
            *name = fresh;
        }
    }
    Ok(())
}

/// Keep the shorthand fail-closed while the bounded compilation pipeline is
/// being integrated, including modules whose protocols come from imports.
pub(crate) fn reject_unenabled_implicit_bounds(prog: &Program) -> DiagResult<()> {
    for item in &prog.items {
        if let Item::Fn(f) = item {
            if let Some(b) = f.generic_bounds.iter().find(|b| b.parameter.starts_with("$protocol_arg_")) {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    "implicit protocol parameters require generic constraints, not yet enabled", b.span)]);
            }
        }
    }
    Ok(())
}

pub fn has_protocols(prog: &Program) -> bool {
    prog.items.iter().any(|i| {
        matches!(i, Item::Protocol(_))
            || matches!(i, Item::Impl(_))
            || matches!(i, Item::Struct(s) if !s.protocols.is_empty())
            || matches!(i, Item::Enum(e) if !e.protocols.is_empty())
    })
}

/// The compiler's `drop(x)` (subplan 20, D4): a generic fn that takes `x` by value and returns,
/// so `x` moves into it and its release runs there, as `std::mem::drop`.
pub const DROP_FN: &str = "__sal_drop";

/// Rewrites each call `drop(x)` to `__sal_drop(x)` and adds that fn, unless the module defines
/// its own `drop`. Runs right after parsing, before methods and generics.
pub fn desugar_drop_calls(prog: &mut Program) {
    if prog.items.iter().any(|i| matches!(i, Item::Fn(f) if f.receiver.is_none() && (f.name == "drop" || f.name == DROP_FN))) {
        return;
    }
    let mut used = false;
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            crate::specialize::walk_block(
                &mut f.body,
                &mut |e| {
                    if let Expr::Call { func, args, .. } = e {
                        if let (Expr::Ident { name, .. }, 1) = (func.as_mut(), args.len()) {
                            if name == "drop" {
                                *name = DROP_FN.into();
                                used = true;
                            }
                        }
                    }
                },
                &mut |_| {},
            );
        }
    }
    if !used {
        return;
    }
    let src = format!("fn {DROP_FN}[T](x: T) -> Unit\n    ()\n");
    let Ok(parsed) = crate::parser::parse(&src) else { return };
    for item in parsed.items {
        if let Item::Fn(mut f) = item {
            // Its spans must not meet the module's in the span-keyed type tables.
            crate::specialize::shift_spans(&mut f, 1u64 << 31);
            prog.items.push(Item::Fn(f));
        }
    }
}

/// After `desugar_method_defs`, verify every `impl P` against existing `method T.m`.
pub fn check_program_protocols(prog: &Program, types: &TypeEnv) -> DiagResult<()> {
    check_protocol_bodies(prog, types)?;
    let protocols = &types.protocols;
    if let Some(p) = prog.items.iter().find_map(|i| match i {
        Item::Protocol(p) if p.name == DROP_PROTOCOL => Some(p),
        _ => None,
    }) {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "`Drop` is the compiler's protocol: it cannot be declared", p.span)]);
    }
    for item in &prog.items {
        match item {
            Item::Struct(s) => check_type_protocols(&s.name, &s.protocols, &s.type_params, s.span, types, &protocols)?,
            Item::Enum(e) => check_type_protocols(&e.name, &e.protocols, &e.type_params, e.span, types, &protocols)?,
            Item::Impl(i) => check_impl(prog, i, types, protocols)?,
            _ => {}
        }
    }
    Ok(())
}

/// Validate provided bodies against the protocol's abstract receiver before expanding them for
/// implementing types. Giving `self` type `any[P]` makes method lookup see only P's vtable.
/// `Self` is read as `any[P]` too, and `Self.s(…)` calls a stub with the signature of P's
/// static `s` (its body calls itself, so it has the declared type and effects and nothing else).
fn check_protocol_bodies(prog: &Program, types: &TypeEnv) -> DiagResult<()> {
    let mut checked = prog.clone();
    let mut env = types.clone();
    let mut synthetic = Vec::new();
    for item in &prog.items {
        let Item::Protocol(protocol) = item else { continue };
        // A pure required contract has no body to check. In particular a
        // generic factory with no parameters cannot infer its type arguments
        // from the synthetic recursive stub used for provided bodies.
        if !protocol.methods.iter().any(|m| m.body.is_some()) {
            continue;
        }
        let pspan = protocol.span;
        let any_p = Type::Named {
            name: "any".into(),
            args: vec![Type::Named { name: protocol.name.clone(), args: vec![], span: pspan }],
            span: pspan,
        };
        let sub = HashMap::from([("Self".to_string(), any_p.clone())]);
        let mut seen = protocol.clone();
        for m in &mut seen.methods {
            for p in &mut m.params {
                p.ty = crate::specialize::subst(&p.ty, &sub);
            }
            m.ret = crate::specialize::subst(&m.ret, &sub);
        }
        env.protocols.insert(protocol.name.clone(), seen.clone());
        let stub_prefix = format!("__protocol_static_{}", protocol.name);
        for m in seen.methods.iter().filter(|m| m.is_static) {
            let name = format!("{stub_prefix}__{}", m.name);
            let span = m.span;
            let call = Expr::Call {
                func: Box::new(Expr::Ident { name: name.clone(), span }),
                type_args: vec![],
                args: m.params.iter().map(|p| Expr::Ident { name: p.name.clone(), span }).collect(),
                span,
            };
            let stub = FnDef {
                name,
                receiver: None,
                self_mode: m.self_mode,
                self_ref: 0,
                method_kind: MethodKind::Method,
                type_params: protocol.type_params.clone(),
                generic_bounds: Vec::new(),
                params: m.params.clone(),
                ret: m.ret.clone(),
                effects: m.effects.clone(),
                body: Block { stmts: vec![], tail: Some(Box::new(call)), span },
                no_heap: false,
                arena: false,
                deprecated: None, extern_sym: None,
                span,
            };
            crate::infer::register_fn(&mut env, &stub);
            synthetic.push(Item::Fn(stub));
        }
        for method in &seen.methods {
            let Some(body) = &method.body else { continue };
            let span = method.span;
            let mut params = Vec::new();
            if !method.is_static {
                params.push(Param {
                    name: "self".into(),
                    ty: any_p.clone(),
                    mode: method.self_mode,
                    span,
                });
            }
            params.extend(method.params.iter().cloned());
            let mut body = body.clone();
            crate::specialize::subst_block(&mut body, &sub);
            resolve_self_statics(&mut body, protocol, &stub_prefix)?;
            synthetic.push(Item::Fn(FnDef {
                name: format!("__protocol_body_{}_{}", protocol.name, method.name),
                receiver: None,
                self_mode: method.self_mode,
                self_ref: method.self_ref,
                method_kind: MethodKind::Method,
                type_params: protocol.type_params.iter().chain(&method.type_params).cloned().collect(),
                generic_bounds: Vec::new(),
                params,
                ret: method.ret.clone(),
                effects: method.effects.clone(),
                body,
                no_heap: false,
                arena: false,
                deprecated: None, extern_sym: None,
                span,
            }));
        }
    }
    if synthetic.is_empty() {
        return Ok(());
    }
    checked.items.extend(synthetic);
    let inferred = infer_program_with_env(&checked, &env)?;
    crate::effects::check_effects_with_infer(&checked, &inferred)?;
    for ((start, end), (protocol, method, _)) in inferred.protocol_calls {
        let Some(pm) = env.protocols.get(&protocol).and_then(|p| p.methods.iter().find(|m| m.name == method)) else {
            continue;
        };
        for effect in &pm.effects {
            if let Some(f) = checked.items.iter().find_map(|item| match item {
                Item::Fn(f) if f.name.starts_with("__protocol_body_") && f.body.span.start <= start && end <= f.body.span.end => Some(f),
                _ => None,
            }) {
                if !f.effects.contains(effect) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EEffect,
                        format!("protocol method `{}` requires effect `{:?}`", method, effect),
                        Span { start, end, line: f.span.line, col: f.span.col },
                    )]);
                }
            }
        }
    }
    Ok(())
}

/// `Self.s(…)` in a protocol body: `s` must be a static of the protocol. In the abstract check
/// the call goes to the stub `{prefix}__s`; anything else on `Self` is `E_TYPE`.
fn resolve_self_statics(body: &mut Block, protocol: &ProtocolDef, prefix: &str) -> DiagResult<()> {
    let mut bad: Option<Diagnostic> = None;
    crate::specialize::walk_block(body, &mut |e| {
        let Expr::Call { func, type_args, span, .. } = e else { return };
        let Expr::Field { base, field, .. } = func.as_ref() else { return };
        let Expr::Ident { name, .. } = base.as_ref() else { return };
        if name != "Self" {
            return;
        }
        match protocol.methods.iter().find(|m| m.name == *field) {
            Some(m) if m.is_static && type_args.is_empty() => {
                **func = Expr::Ident { name: format!("{prefix}__{field}"), span: *span };
            }
            Some(m) if !m.is_static => {
                bad.get_or_insert(Diagnostic::new(
                    ErrorCode::EType,
                    format!("`Self.{field}` is an instance method of protocol `{}`: call it on a value", protocol.name),
                    *span,
                ));
            }
            _ => {
                bad.get_or_insert(Diagnostic::new(
                    ErrorCode::EType,
                    format!("protocol `{}` has no static `{field}`", protocol.name),
                    *span,
                ));
            }
        }
    }, &mut |_| {});
    match bad {
        Some(d) => Err(vec![d]),
        None => Ok(()),
    }
}

/// `Self` names the implementing type in a copy: `Self.s(…)` becomes `T.s(…)`.
fn rename_self(body: &mut Block, type_name: &str) {
    crate::specialize::walk_block(body, &mut |e| {
        if let Expr::Ident { name, .. } = e {
            if name == "Self" {
                *name = type_name.to_string();
            }
        }
    }, &mut |_| {});
}

/// Whether the signature of `m` names `Self` (such a method is not called through `any[P]`).
pub fn mentions_self(m: &ProtocolMethod) -> bool {
    fn ty(t: &Type) -> bool {
        match t {
            Type::Named { name, args, .. } => name == "Self" || args.iter().any(ty),
            Type::Ref { inner, .. } => ty(inner),
            Type::Fn { params, ret, .. } => params.iter().any(ty) || ty(ret),
            _ => false,
        }
    }
    ty(&m.ret) || m.params.iter().any(|p| ty(&p.ty))
}

/// Copy provided methods into each claimed type unless that type supplies an override.
pub fn instantiate_provided(prog: &mut Program) {
    let protocols = collect_protocols(prog);
    instantiate_provided_with_protocols(prog, &protocols);
}

/// Record standalone claims on types owned by this module for `any` coercions and vtables.
pub fn attach_local_impl_claims(prog: &mut Program) {
    let claims: Vec<(String, Vec<ProtocolClaim>)> = prog.items.iter().filter_map(|item| {
        let Item::Impl(imp) = item else { return None };
        let Type::Named { name, args, .. } = &imp.target else { return None };
        if !args.is_empty() { return None; }
        Some((name.clone(), imp.protocols.clone()))
    }).collect();
    for (name, added) in claims {
        for item in &mut prog.items {
            let protocols = match item {
                Item::Struct(s) if s.name == name => &mut s.protocols,
                Item::Enum(e) if e.name == name => &mut e.protocols,
                _ => continue,
            };
            protocols.extend(added.iter().cloned());
        }
    }
}

pub fn instantiate_provided_with_protocols(prog: &mut Program, protocols: &HashMap<String, ProtocolDef>) {
    let own_methods: HashSet<String> = prog.items.iter().filter_map(|item| match item {
        Item::Fn(f) => Some(f.name.clone()),
        _ => None,
    }).collect();
    let mut generated = Vec::new();
    for item in &prog.items {
        let (type_name, claims): (&str, &[ProtocolClaim]) = match item {
            // Generic claims initially support required methods and statics only.
            // Do not generate a provided method with an unparameterized self.
            Item::Struct(s) if s.type_params.is_empty() => (&s.name, &s.protocols),
            Item::Enum(e) => (&e.name, &e.protocols),
            Item::Impl(imp) => {
                if impl_type_params(&imp.target).is_some() {
                    instantiate_builtin_provided(imp, protocols, &own_methods, &mut generated);
                    continue;
                }
                let Type::Named { name, args, .. } = &imp.target else { continue };
                if !args.is_empty() { continue; }
                (name, &imp.protocols)
            }
            _ => continue,
        };
        for claim in claims {
            let Some(protocol) = protocols.get(&claim.name) else { continue };
            if protocol.type_params.len() != claim.args.len() {
                continue;
            }
            let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
            sub.insert("Self".into(), Type::Named { name: type_name.into(), args: vec![], span: claim.span });
            for method in &protocol.methods {
                let Some(body) = &method.body else { continue };
                let name = format!("{type_name}__{}", method.name);
                if own_methods.contains(&name) {
                    continue;
                }
                let span = method.span;
                let named = Type::Named { name: type_name.into(), args: vec![], span };
                let self_ty = match method.self_ref {
                    1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(named), span },
                    2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(named), span },
                    _ => named,
                };
                let mut params = Vec::new();
                if !method.is_static {
                    params.push(Param { name: "self".into(), ty: self_ty, mode: method.self_mode, span });
                }
                params.extend(method.params.iter().cloned().map(|mut p| {
                    p.ty = crate::specialize::subst(&p.ty, &sub);
                    p
                }));
                let mut body = body.clone();
                crate::specialize::subst_block(&mut body, &sub);
                rename_self(&mut body, type_name);
                generated.push(Item::Fn(FnDef {
                    name,
                    receiver: None,
                    self_mode: method.self_mode,
                    self_ref: if method.is_static { 0 } else { method.self_ref },
                    method_kind: if method.is_static { MethodKind::Static } else { MethodKind::Method },
                    type_params: method.type_params.clone(),
                    generic_bounds: Vec::new(),
                    params,
                    ret: crate::specialize::subst(&method.ret, &sub),
                    effects: method.effects.clone(),
                    body,
                    no_heap: false,
                    arena: false,
                    deprecated: None, extern_sym: None,
                    span,
                }));
            }
        }
    }
    // Each copy gets spans of its own: the inferred types are kept per span, so two types of
    // one module that share a provided body would otherwise overwrite each other's `self`.
    let stride = crate::specialize::max_span_end(prog) as u64 + 1;
    for (k, item) in generated.iter_mut().enumerate() {
        if let Item::Fn(f) = item {
            crate::specialize::shift_spans(f, (k as u64 + 1) * stride);
        }
    }
    prog.items.extend(generated);
}

fn impl_type_params(target: &Type) -> Option<Vec<String>> {
    let Type::Named { name, args, .. } = target else { return None };
    // Generic builtin impls carry all container parameters, including both
    // key and value for Dict. The parameters must be distinct.
    let arity = match name.as_str() {
        "List" | "Mutex" => 1,
        "Dict" => 2,
        _ => return None,
    };
    if args.len() != arity { return None; }
    let params: Vec<String> = args.iter().map(|arg| match arg {
        Type::Named { name, args, .. } if args.is_empty() => Some(name.clone()),
        _ => None,
    }).collect::<Option<_>>()?;
    if params.iter().collect::<HashSet<_>>().len() != params.len() { return None; }
    Some(params)
}

fn check_impl(prog: &Program, imp: &ImplDef, types: &TypeEnv, protocols: &HashMap<String, ProtocolDef>) -> DiagResult<()> {
    if impl_type_params(&imp.target).is_some() {
        return check_builtin_impl(prog, imp, protocols);
    }
    let Type::Named { name, args, .. } = &imp.target else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    };
    if !args.is_empty() {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    }
    if crate::methods::primitive_protocol_receiver(name) {
        for claim in &imp.protocols {
            let Some(protocol) = prog.items.iter().find_map(|item| match item {
                Item::Protocol(p) if p.name == claim.name => Some(p),
                _ => None,
            }) else {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "primitive impl must be in the protocol module", imp.span)]);
            };
            // Initial support is for explicit required instance methods.
            // Provided bodies and statics need separate dispatch auditing.
            if protocol.methods.iter().any(|m| m.is_static || m.body.is_some()
                || crate::methods::builtin_method(name, &m.name).is_some()) {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "primitive impl requires explicit non-builtin instance methods", imp.span)]);
            }
        }
        return check_type_protocols(name, &imp.protocols, &[], imp.span, types, protocols);
    }
    let type_params = if let Some(s) = types.structs.get(name) {
        &s.type_params
    } else if let Some(e) = types.enums.get(name) {
        &e.type_params
    } else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unknown impl target", imp.span)]);
    };
    let owns_type = prog.items.iter().any(|item| match item {
        Item::Struct(s) => s.name == *name,
        Item::Enum(e) => e.name == *name,
        _ => false,
    });
    for claim in &imp.protocols {
        let owns_protocol = prog.items.iter().any(|item| matches!(item, Item::Protocol(p) if p.name == claim.name));
        if !owns_type && !owns_protocol {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "impl must be in the type or protocol module", imp.span)]);
        }
    }
    check_type_protocols(name, &imp.protocols, type_params, imp.span, types, protocols)
}

fn check_builtin_impl(prog: &Program, imp: &ImplDef, protocols: &HashMap<String, ProtocolDef>) -> DiagResult<()> {
    let Some(_) = impl_type_params(&imp.target) else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "unsupported impl target", imp.span)]);
    };
    let Type::Named { name: target_name, args, .. } = &imp.target else { unreachable!() };
    let elem = args[0].clone();
    for claim in &imp.protocols {
        let Some(p) = protocols.get(&claim.name) else {
            return Err(vec![Diagnostic::new(ErrorCode::EType, format!("`{}` is not a protocol", claim.name), claim.span)]);
        };
        if !prog.items.iter().any(|i| matches!(i, Item::Protocol(own) if own.name == claim.name)) {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "builtin impl must be in the protocol module", imp.span)]);
        }
        if p.type_params.len() != claim.args.len() {
            return Err(vec![Diagnostic::new(ErrorCode::EType, "protocol type argument count mismatch", claim.span)]);
        }
        let sub: HashMap<String, Type> = p.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        for method in &p.methods {
            if method.is_static {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("protocol `{}` has a static `{}`: a builtin type cannot implement it", claim.name, method.name), imp.span)]);
            }
            if method.body.is_some() { continue; }
            let span = method.span;
            let int = Type::Named { name: "Int".into(), args: vec![], span };
            let unit = Type::Named { name: "Unit".into(), args: vec![], span };
            let boolean = Type::Named { name: "Bool".into(), args: vec![], span };
            let key_ref = Type::Ref { mutable: false, lifetime: None, inner: Box::new(elem.clone()), span };
            let (self_ref, params, ret) = match (target_name.as_str(), method.name.as_str()) {
                ("List", "len") => (1, vec![], int.clone()),
                ("List", "get") => (1, vec![int.clone()], Type::Ref { mutable: false, lifetime: None, inner: Box::new(elem.clone()), span }),
                ("List", "set") => (2, vec![int, elem.clone()], unit.clone()),
                ("List", "push") => (2, vec![elem.clone()], unit),
                ("List", "pop") => (2, vec![], elem.clone()),
                // Existing Dict methods only. Borrowed slots and builder
                // statics must be implemented before the full Mapping claim.
                ("Dict", "len") => (1, vec![], int.clone()),
                ("Dict", "has") => (1, vec![key_ref.clone()], boolean.clone()),
                ("Dict", "remove") => (2, vec![key_ref], boolean),
                ("Dict", "clear") => (2, vec![], unit.clone()),
                ("Mutex", "enter") => (1, vec![], Type::Ref { mutable: true, lifetime: None, inner: Box::new(elem.clone()), span }),
                ("Mutex", "leave") => (1, vec![], unit),
                _ => return Err(vec![Diagnostic::new(ErrorCode::EType, format!("{target_name} has no builtin method `{}`", method.name), span)]),
            };
            let actual: Vec<Type> = method.params.iter().map(|p| crate::specialize::subst(&p.ty, &sub)).collect();
            if method.self_ref != self_ref || !method.type_params.is_empty() || !method.effects.is_empty()
                || actual.len() != params.len() || !actual.iter().zip(&params).all(|(a,b)| types_equal_modulo_span(a,b))
                || !types_equal_modulo_span(&crate::specialize::subst(&method.ret, &sub), &ret)
            {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("builtin {target_name} method `{}` does not match protocol signature", method.name), span)]);
            }
        }
    }
    Ok(())
}

fn instantiate_builtin_provided(imp: &ImplDef, protocols: &HashMap<String, ProtocolDef>, own: &HashSet<String>, generated: &mut Vec<Item>) {
    let Some(type_params) = impl_type_params(&imp.target) else { return };
    let Type::Named { name: target_name, .. } = &imp.target else { return };
    for claim in &imp.protocols {
        let Some(protocol) = protocols.get(&claim.name) else { continue };
        if protocol.type_params.len() != claim.args.len() { continue; }
        let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        sub.insert("Self".into(), imp.target.clone());
        for method in &protocol.methods {
            let Some(body) = &method.body else { continue };
            let name = format!("{target_name}__{}", method.name);
            if own.contains(&name) { continue; }
            let span = method.span;
            let self_ty = match method.self_ref {
                1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(imp.target.clone()), span },
                2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(imp.target.clone()), span },
                _ => imp.target.clone(),
            };
            let mut params = vec![Param { name: "self".into(), ty: self_ty, mode: method.self_mode, span }];
            params.extend(method.params.iter().cloned().map(|mut p| { p.ty = crate::specialize::subst(&p.ty, &sub); p }));
            let mut body = body.clone();
            crate::specialize::subst_block(&mut body, &sub);
            generated.push(Item::Fn(FnDef {
                name, receiver: None, self_mode: method.self_mode, self_ref: method.self_ref,
                method_kind: MethodKind::Method,
                type_params: type_params.iter().chain(&method.type_params).cloned().collect(),
                generic_bounds: Vec::new(),
                params, ret: crate::specialize::subst(&method.ret, &sub), effects: method.effects.clone(),
                body, no_heap: false, arena: false, deprecated: None, extern_sym: None, span,
            }));
        }
    }
}

fn collect_protocols(prog: &Program) -> HashMap<String, ProtocolDef> {
    let mut out = HashMap::new();
    for item in &prog.items {
        if let Item::Protocol(p) = item {
            out.insert(p.name.clone(), p.clone());
        }
    }
    out
}

fn check_type_protocols(
    type_name: &str,
    claims: &[ProtocolClaim],
    type_params: &[String],
    type_span: Span,
    types: &TypeEnv,
    protocols: &HashMap<String, ProtocolDef>,
) -> DiagResult<()> {
    if claims.is_empty() {
        return Ok(());
    }
    let generic = !type_params.is_empty();
    let mut seen = HashSet::new();
    for claim in claims {
        if !seen.insert(claim.name.clone()) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("protocol `{}` repeated in impl clause", claim.name),
                claim.span,
            )]);
        }
        if claim.name == DROP_PROTOCOL {
            if generic {
                return Err(vec![Diagnostic::new(ErrorCode::EParse, "generic type cannot implement Drop", claim.span)]);
            }
            check_drop_impl(type_name, claim, types)?;
            continue;
        }
        let Some(pdef) = protocols.get(&claim.name) else {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("`{}` is not a protocol", claim.name),
                claim.span,
            )]);
        };
        if pdef.type_params.len() != claim.args.len() {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                format!("protocol `{}` expects {} type arguments, found {}", claim.name, pdef.type_params.len(), claim.args.len()),
                claim.span,
            )]);
        }
        // Generic claims use explicit type arguments for required statics.
        // Provided bodies and method-local generics still need specialization.
        if generic && (pdef.type_params.is_empty() || pdef.methods.iter().any(|m| m.body.is_some() || !m.type_params.is_empty())) {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "generic impl currently requires a parameterized protocol with required methods and statics", claim.span)]);
        }
        let receiver_args: Vec<Type> = type_params.iter().map(|name| Type::Named {
            name: name.clone(), args: vec![], span: claim.span,
        }).collect();
        let mut sub: HashMap<String, Type> = pdef.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
        sub.insert("Self".into(), Type::Named { name: type_name.into(), args: receiver_args.clone(), span: claim.span });
        for pm in &pdef.methods {
            let mangled = format!("{type_name}__{}", pm.name);
            if pm.is_static != types.statics.contains(&mangled) && types.fns.contains_key(&mangled) {
                let (want, got) = if pm.is_static { ("static", "method") } else { ("method", "static") };
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("`{type_name}.{}` must be a {want} for protocol `{}`, found a {got}", pm.name, claim.name),
                    claim.span,
                )]);
            }
            let Some((fparams, fret)) = types.fns.get(&mangled) else {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!(
                        "type `{type_name}` missing method `{}` required by protocol `{}`",
                        pm.name, claim.name
                    ),
                    claim.span,
                )]);
            };
            let mut instantiated = pm.clone();
            for param in &mut instantiated.params {
                param.ty = crate::specialize::subst(&param.ty, &sub);
            }
            instantiated.ret = crate::specialize::subst(&instantiated.ret, &sub);
            let (raw_params, raw_ret) = if generic {
                let Some(f) = types.fn_defs.get(&mangled) else {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, "generic impl needs a declared method", pm.span)]);
                };
                if crate::specialize::type_params_of(f) != type_params {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("method `{mangled}` must inherit its receiver type parameters"), pm.span)]);
                }
                (f.params.iter().map(|p| p.ty.clone()).collect(), f.ret.clone())
            } else if !pm.type_params.is_empty() {
                let Some(f) = types.fn_defs.get(&mangled) else { unreachable!() };
                if f.type_params.len() != pm.type_params.len() {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("method `{mangled}` type parameter count mismatch"), pm.span)]);
                }
                let rename: HashMap<String, Type> = f.type_params.iter().cloned().zip(pm.type_params.iter().map(|name| Type::Named { name: name.clone(), args: vec![], span: pm.span })).collect();
                (f.params.iter().map(|p| crate::specialize::subst(&p.ty, &rename)).collect(), crate::specialize::subst(&f.ret, &rename))
            } else {
                (fparams.clone(), fret.clone())
            };
            if let Err(d) = method_matches_protocol(type_name, &receiver_args, &instantiated, &raw_params, &raw_ret, types, &mangled) {
                return Err(vec![d]);
            }
        }
    }
    let _ = type_span;
    Ok(())
}

/// `impl Drop` (subplan 20, D1): a struct (not an enum) with `method T.drop(&mut self) -> Unit`.
/// Its effects are free here, but not `gpu`/`tpu` (D6): whoever holds the value needs them.
fn check_drop_impl(type_name: &str, claim: &ProtocolClaim, types: &TypeEnv) -> DiagResult<()> {
    let err = |code: ErrorCode, msg: String| Err(vec![Diagnostic::new(code, msg, claim.span)]);
    if !claim.args.is_empty() {
        return err(ErrorCode::EType, "protocol `Drop` takes no type arguments".into());
    }
    if !types.structs.contains_key(type_name) {
        return err(ErrorCode::EType, format!("`impl Drop` needs a struct; `{type_name}` is not one"));
    }
    let mangled = format!("{type_name}__drop");
    let Some((params, ret)) = types.fns.get(&mangled) else {
        return err(ErrorCode::EType, format!("type `{type_name}` missing method `drop` required by protocol `Drop`"));
    };
    let self_ok = types.fn_defs.get(&mangled).is_some_and(|f| f.self_ref == 2)
        && params.len() == 1
        && matches!(&params[0], Type::Ref { mutable: true, inner, .. }
            if matches!(inner.as_ref(), Type::Named { name, args, .. } if name == type_name && args.is_empty()));
    if types.statics.contains(&mangled) || !self_ok {
        return err(ErrorCode::EType, format!("`{type_name}.drop` must be `method {type_name}.drop(&mut self) -> Unit`"));
    }
    if !matches!(ret, Type::Named { name, args, .. } if name == "Unit" && args.is_empty()) {
        return err(ErrorCode::EType, format!("`{type_name}.drop` must return `Unit`"));
    }
    if let Some(f) = types.fn_defs.get(&mangled) {
        if f.effects.iter().any(|e| matches!(e, Effect::Gpu | Effect::Tpu)) {
            return err(ErrorCode::EEffect, format!("`{type_name}.drop` cannot declare `gpu` or `tpu`"));
        }
    }
    Ok(())
}

fn method_matches_protocol(
    type_name: &str,
    receiver_args: &[Type],
    pm: &ProtocolMethod,
    fparams: &[Type],
    fret: &Type,
    types: &TypeEnv,
    mangled: &str,
) -> Result<(), Diagnostic> {
    let named_self = Type::Named {
        name: type_name.to_string(),
        args: receiver_args.to_vec(),
        span: pm.span,
    };
    if pm.is_static {
        return static_matches_protocol(pm, fparams, fret, types, mangled);
    }
    let expected_self = match pm.self_ref {
        1 => Type::Ref { mutable: false, lifetime: None, inner: Box::new(named_self), span: pm.span },
        2 => Type::Ref { mutable: true, lifetime: None, inner: Box::new(named_self), span: pm.span },
        _ => named_self,
    };
    if fparams.is_empty() {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` missing `self`"),
            pm.span,
        ));
    }
    if !types_equal_modulo_span(&fparams[0], &expected_self) {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!(
                "method `{mangled}` self type mismatch for protocol `{}`",
                pm.name
            ),
            pm.span,
        ));
    }
    let want_params: Vec<Type> = pm.params.iter().map(|p| p.ty.clone()).collect();
    if fparams.len() != want_params.len() + 1 {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` arity mismatch for protocol `{}`", pm.name),
            pm.span,
        ));
    }
    for (got, want) in fparams.iter().skip(1).zip(want_params.iter()) {
        if !types_equal_modulo_span(got, want) {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` parameter mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
    }
    if !types_equal_modulo_span(fret, &pm.ret) {
        return Err(Diagnostic::new(
            ErrorCode::EType,
            format!("method `{mangled}` return mismatch for protocol `{}`", pm.name),
            pm.span,
        ));
    }
    if let Some(fdef) = types.fn_defs.get(mangled) {
        if fdef.effects != pm.effects {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` effects mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
        if fdef.self_mode != pm.self_mode {
            return Err(Diagnostic::new(
                ErrorCode::EType,
                format!("method `{mangled}` self mode mismatch for protocol `{}`", pm.name),
                pm.span,
            ));
        }
    }
    Ok(())
}

fn static_matches_protocol(
    pm: &ProtocolMethod,
    fparams: &[Type],
    fret: &Type,
    types: &TypeEnv,
    mangled: &str,
) -> Result<(), Diagnostic> {
    let mismatch = |what: &str| Diagnostic::new(
        ErrorCode::EType,
        format!("static `{mangled}` {what} mismatch with protocol static `{}`", pm.name),
        pm.span,
    );
    if fparams.len() != pm.params.len() {
        return Err(mismatch("arity"));
    }
    if !fparams.iter().zip(&pm.params).all(|(got, want)| types_equal_modulo_span(got, &want.ty)) {
        return Err(mismatch("parameter"));
    }
    if !types_equal_modulo_span(fret, &pm.ret) {
        return Err(mismatch("return"));
    }
    if types.fn_defs.get(mangled).is_some_and(|f| f.effects != pm.effects) {
        return Err(mismatch("effects"));
    }
    Ok(())
}

/// Collect only explicit primitive claims; their signatures are checked by
/// check_program_protocols before this evidence can be used by compilation.
pub(crate) fn record_primitive_claims(env: &mut TypeEnv, prog: &Program) {
    for item in &prog.items {
        let Item::Impl(imp) = item else { continue };
        let Type::Named { name, args, .. } = &imp.target else { continue };
        if !args.is_empty() || !crate::methods::primitive_protocol_receiver(name) { continue; }
        let claims = env.primitive_protocols.entry(name.clone()).or_default();
        for claim in &imp.protocols {
            if !claims.iter().any(|c| c.name == claim.name && same_protocol_args(&c.args, &claim.args)) {
                claims.push(claim.clone());
            }
        }
    }
}

fn same_protocol_args(a: &[Type], b: &[Type]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| types_equal_modulo_span(a, b))
}

/// Check concrete nominal evidence (not structural method-name matching).
/// Generic container builtin claims and abstract forwarding are not yet
/// supported here. The bounded compilation gate stays closed.
pub(crate) fn concrete_protocol_evidence(env: &TypeEnv, ty: &Type, want: &ProtocolClaim) -> bool {
    let Some(protocol) = env.protocols.get(&want.name) else { return false };
    if protocol.type_params.len() != want.args.len() { return false; }
    let Type::Named { name, args, .. } = ty else { return false };
    let (claims, params): (&[ProtocolClaim], &[String]) = if let Some(s) = env.structs.get(name) {
        (&s.protocols, &s.type_params)
    } else if let Some(e) = env.enums.get(name).or_else(|| env.opaque_enums.get(name)) {
        (&e.protocols, &e.type_params)
    } else if let Some(p) = env.primitive_protocols.get(name) {
        (p, &[])
    } else {
        return false;
    };
    if params.len() != args.len() { return false; }
    let sub: HashMap<String, Type> = params.iter().cloned().zip(args.iter().cloned()).collect();
    claims.iter().any(|claim| {
        claim.name == want.name && same_protocol_args(
            &claim.args.iter().map(|a| crate::specialize::subst(a, &sub)).collect::<Vec<_>>(),
            &want.args)
    })
}

/// Check already-bound concrete arguments against every declared constraint,
/// including constraints that are unused in the function body.
pub(crate) fn validate_concrete_bounds(
    env: &TypeEnv, bounds: &[GenericBound], sub: &HashMap<String, Type>, span: Span,
) -> DiagResult<()> {
    validate_bounds_in_scope(env, bounds, sub, &[], &[], span)
}

/// Abstract parameters shadow concrete names. A forwarded argument is
/// accepted only when the caller's own declaration entails the same claim.
pub(crate) fn validate_bounds_in_scope(
    env: &TypeEnv, bounds: &[GenericBound], sub: &HashMap<String, Type>,
    caller_params: &[String], caller_bounds: &[GenericBound], span: Span,
) -> DiagResult<()> {
    for bound in bounds {
        let Some(ty) = sub.get(&bound.parameter) else {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                format!("missing type argument for constrained parameter `{}`", bound.parameter), span)]);
        };
        for claim in &bound.protocols {
            let want = ProtocolClaim {
                name: claim.name.clone(),
                args: claim.args.iter().map(|arg| crate::specialize::subst(arg, sub)).collect(),
                span: claim.span,
            };
            let abstract_name = match ty {
                Type::Named { name, args, .. } if args.is_empty() && caller_params.contains(name) => Some(name),
                _ => None,
            };
            let evidence = if let Some(name) = abstract_name {
                env.protocols.get(&want.name).is_some_and(|p| p.type_params.len() == want.args.len())
                    && caller_bounds.iter().filter(|b| &b.parameter == name)
                        .flat_map(|b| &b.protocols)
                        .any(|c| c.name == want.name && same_protocol_args(&c.args, &want.args))
            } else {
                concrete_protocol_evidence(env, ty, &want)
            };
            if !evidence {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("type argument for `{}` does not implement protocol `{}`", bound.parameter, claim.name), span)]);
            }
        }
    }
    Ok(())
}

/// A bounded struct must satisfy its contract even when it is only
/// mentioned in a type annotation and no constructor or method is invoked.
/// Resolve a required method using only the caller's declared evidence.
pub(crate) fn abstract_method_signature(
    env: &TypeEnv, caller: &FnDef, receiver: &Type, field: &str, span: Span,
) -> DiagResult<ProtocolMethod> {
    let Type::Named { name, args, .. } = receiver else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "expected abstract type parameter", span)]);
    };
    if !args.is_empty() || !caller.type_params.contains(name) {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "expected abstract type parameter", span)]);
    }
    let mut found = None;
    for bound in caller.generic_bounds.iter().filter(|b| &b.parameter == name) {
        for claim in &bound.protocols {
            let Some(protocol) = env.protocols.get(&claim.name) else {
                return Err(vec![Diagnostic::new(ErrorCode::EType, format!("unknown protocol `{}`", claim.name), claim.span)]);
            };
            if protocol.type_params.len() != claim.args.len() {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "incorrect protocol argument count", claim.span)]);
            }
            for method in protocol.methods.iter().filter(|m| m.name == field && !m.is_static) {
                if found.is_some() {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, format!("ambiguous constrained method `{field}`"), span)]);
                }
                if !method.type_params.is_empty() || method.self_ref != 1 {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, "initial constrained dispatch supports shared non-generic instance methods only", span)]);
                }
                let mut sub: HashMap<String, Type> = protocol.type_params.iter().cloned().zip(claim.args.iter().cloned()).collect();
                sub.insert("Self".into(), receiver.clone());
                let mut signature = method.clone();
                for p in &mut signature.params {
                    p.ty = crate::specialize::subst(&p.ty, &sub);
                }
                signature.ret = crate::specialize::subst(&signature.ret, &sub);
                found = Some(signature);
            }
        }
    }
    found.ok_or_else(|| vec![Diagnostic::new(ErrorCode::EType, format!("type parameter `{name}` has no bound providing method `{field}`"), span)])
}

pub(crate) fn validate_struct_bounds(
    env: &TypeEnv, def: &StructDef, args: &[Type], span: Span,
) -> DiagResult<()> {
    if def.generic_bounds.is_empty() { return Ok(()); }
    if def.type_params.len() != args.len() {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            format!("struct `{}` has incorrect type argument count", def.name), span)]);
    }
    let sub: HashMap<String, Type> = def.type_params.iter().cloned().zip(args.iter().cloned()).collect();
    validate_concrete_bounds(env, &def.generic_bounds, &sub, span)
}

pub(crate) fn types_equal_modulo_span(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (
            Type::Named { name: na, args: aa, .. },
            Type::Named { name: nb, args: ab, .. },
        ) => na == nb && aa.len() == ab.len() && aa.iter().zip(ab).all(|(x, y)| types_equal_modulo_span(x, y)),
        (Type::Tensor { elem: ea, dims: da, place: pa, .. }, Type::Tensor { elem: eb, dims: db, place: pb, .. }) => {
            ea == eb && da == db && pa == pb
        }
        (Type::Fn { params: pa, ret: ra, effects: ea, .. }, Type::Fn { params: pb, ret: rb, effects: eb, .. }) => {
            ea == eb
                && pa.len() == pb.len()
                && pa.iter().zip(pb).all(|(x, y)| types_equal_modulo_span(x, y))
                && types_equal_modulo_span(ra, rb)
        }
        (Type::Ref { mutable: ma, inner: ia, .. }, Type::Ref { mutable: mb, inner: ib, .. }) => {
            ma == mb && types_equal_modulo_span(ia, ib)
        }
        _ => false,
    }
}

/// Whether nominal type `type_name` claimed protocol `protocol` in its header.
pub fn type_claims_protocol(types: &TypeEnv, type_name: &str, protocol: &str) -> bool {
    if let Some(s) = types.structs.get(type_name) {
        return s.protocols.iter().any(|p| p.name == protocol);
    }
    if let Some(e) = types.enums.get(type_name) {
        return e.protocols.iter().any(|p| p.name == protocol);
    }
    false
}

/// Resolve a nominal protocol claim for a particular receiver type, before
/// lowering syntax to methods. Unlike type_claims_protocol this preserves
/// generic arguments. It never accepts a type just because it has methods
/// with matching names. Builtin claims require separate explicit registration.
pub(crate) fn nominal_protocol_args(
    types: &TypeEnv,
    receiver: &Type,
    protocol: &str,
) -> DiagResult<Option<Vec<Type>>> {
    let mut receiver = receiver;
    while let Type::Ref { inner, .. } = receiver {
        receiver = inner;
    }
    let Type::Named { name, args, span } = receiver else { return Ok(None) };
    let (params, claims) = if let Some(s) = types.structs.get(name) {
        (&s.type_params, &s.protocols)
    } else if let Some(e) = types.enums.get(name) {
        (&e.type_params, &e.protocols)
    } else {
        return Ok(None);
    };
    if !claims.iter().any(|c| c.name == protocol) {
        return Ok(None);
    }
    if params.len() != args.len() {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            format!("cannot resolve protocol `{protocol}` on incompletely applied type `{name}`"), *span)]);
    }
    let sub: HashMap<String, Type> = params.iter().cloned().zip(args.iter().cloned()).collect();
    let mut found: Option<Vec<Type>> = None;
    for claim in claims.iter().filter(|c| c.name == protocol) {
        let instantiated: Vec<Type> = claim.args.iter()
            .map(|arg| crate::specialize::subst(arg, &sub)).collect();
        if let Some(previous) = &found {
            if previous.len() != instantiated.len()
                || !previous.iter().zip(&instantiated).all(|(a, b)| types_equal_modulo_span(a, b)) {
                return Err(vec![Diagnostic::new(ErrorCode::EType,
                    format!("conflicting claims of `{protocol}` on `{name}`"), claim.span)]);
            }
        } else {
            found = Some(instantiated);
        }
    }
    Ok(found)
}

/// A MutableMapping claim must agree with the Mapping claim on both key and
/// value. This check is intentionally independent of concrete type names.
pub(crate) fn nominal_mapping_args(
    types: &TypeEnv,
    receiver: &Type,
    mutable: bool,
) -> DiagResult<Option<(Type, Type)>> {
    let shared = nominal_protocol_args(types, receiver, "Mapping")?;
    let write = if mutable {
        nominal_protocol_args(types, receiver, "MutableMapping")?
    } else {
        None
    };
    let Some(shared) = shared else {
        if write.is_some() {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "MutableMapping requires a matching Mapping claim", receiver.span())]);
        }
        return Ok(None);
    };
    if shared.len() != 2 {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "Mapping requires key and value type arguments", receiver.span())]);
    }
    if mutable {
        let Some(write) = write else { return Ok(None) };
        if write.len() != 2 || !shared.iter().zip(&write).all(|(a, b)| types_equal_modulo_span(a, b)) {
            return Err(vec![Diagnostic::new(ErrorCode::EType,
                "MutableMapping key/value arguments must match Mapping", receiver.span())]);
        }
    }
    Ok(Some((shared[0].clone(), shared[1].clone())))
}

/// A literal's contextual type must have a builder for the same key/value
/// pair that it exposes through Mapping. MutableMapping is not required:
/// persistent and immutable maps may implement the consuming builder.
pub(crate) fn nominal_mapping_builder_args(
    types: &TypeEnv,
    target: &Type,
) -> DiagResult<Option<(Type, Type)>> {
    let Some(builder) = nominal_protocol_args(types, target, "MappingBuilder")? else {
        return Ok(None);
    };
    let Some((key, value)) = nominal_mapping_args(types, target, false)? else {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "MappingBuilder requires a matching Mapping claim", target.span())]);
    };
    if builder.len() != 2 || !types_equal_modulo_span(&key, &builder[0])
        || !types_equal_modulo_span(&value, &builder[1]) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "MappingBuilder key/value arguments must match Mapping", target.span())]);
    }
    Ok(Some((key, value)))
}

pub fn protocol_def<'a>(types: &'a TypeEnv, name: &str) -> Option<&'a ProtocolDef> {
    types.protocols.get(name)
}

pub fn vtable_global(type_name: &str, protocol: &str) -> String {
    format!("sal_vtable_{type_name}_{protocol}")
}

pub fn any_coerce_vtable(type_name: &str, protocol: &str) -> String {
    vtable_global(type_name, protocol)
}

/// A slot of the vtable: neither generic nor `static`.
pub(crate) fn dynamic(m: &ProtocolMethod) -> bool {
    m.type_params.is_empty() && !m.is_static
}

pub fn method_slot(protocol: &ProtocolDef, method: &str) -> Option<usize> {
    protocol.methods.iter().filter(|m| dynamic(m)).position(|m| m.name == method)
}

pub fn drop_slot(protocol: &ProtocolDef) -> usize {
    protocol.methods.iter().filter(|m| dynamic(m)).count()
}

/// Build vtable entries: each method fn name, then drop thunk name.
pub fn vtable_entries(type_name: &str, protocol: &ProtocolDef) -> Vec<String> {
    let mut out: Vec<String> = protocol
        .methods
        .iter()
        .filter(|m| dynamic(m))
        .map(|m| format!("{type_name}__{}", m.name))
        .collect();
    out.push(format!("sal_any_drop_{type_name}"));
    out
}

#[cfg(test)]
mod dict_protocol_tests {
    use super::*;

    fn validate(source: &str) -> DiagResult<()> {
        let prog = crate::parser::parse(source).map_err(|d| vec![d])?;
        let protocols = collect_protocols(&prog);
        let imp = prog.items.iter().find_map(|item| match item {
            Item::Impl(i) => Some(i),
            _ => None,
        }).expect("impl");
        check_builtin_impl(&prog, imp, &protocols)
    }

    #[test]
    fn dict_builtin_accepts_two_generic_arguments_and_existing_queries() {
        assert!(validate("protocol Query[K, V]\n    method len(&self) -> Int\n    method has(&self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_ok());
    }

    #[test]
    fn dict_builtin_checks_key_type_and_mutable_receiver() {
        assert!(validate("protocol Query[K, V]\n    method has(&self, key: &V) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method remove(&self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method remove(&mut self, key: &K) -> Bool\nimpl Dict[A, B] Query[A, B]\n").is_ok());
    }

    #[test]
    fn dict_builtin_rejects_repeated_type_parameter_and_unknown_method() {
        assert!(validate("protocol Query[K, V]\n    method len(&self) -> Int\nimpl Dict[A, A] Query[A, A]\n").is_err());
        assert!(validate("protocol Query[K, V]\n    method unknown(&self) -> Int\nimpl Dict[A, B] Query[A, B]\n").is_err());
    }
}

#[cfg(test)]
mod generic_nominal_claim_tests {
    use super::*;

    fn validate(source: &str) -> DiagResult<()> {
        let mut prog = crate::parser::parse(source).map_err(|d| vec![d])?;
        crate::methods::desugar_method_defs(&mut prog)?;
        let env = crate::infer::type_env_of_program(&prog);
        check_program_protocols(&prog, &env)
    }

    #[test]
    fn generic_claim_checks_unerased_parameters() {
        let source = "protocol Read[K, V]\n    method at(&self, key: &K) -> &V\nstruct Slot[A, B] impl Read[A, B]\n    key: A\n    value: B\nmethod Slot.at(&self, key: &A) -> &B\n    &self.value\n";
        assert!(validate(source).is_ok());
        assert!(validate(&source.replace("key: &A) -> &B", "key: &B) -> &B")).is_err());
        assert!(validate(&source.replace("-> &B\n", "-> &A\n")).is_err());
        assert!(validate(&source.replace("Read[A, B]", "Read[B, A]")).is_err());
    }

    #[test]
    fn generic_claim_rejects_missing_method() {
        assert!(validate("protocol Read[V]\n    method at(&self) -> &V\nstruct Slot[V] impl Read[V]\n    value: V\n").is_err());
    }
}

#[cfg(test)]
mod generic_builder_claim_tests {
    use super::*;

    #[test]
    fn generic_builder_static_returns_parameterized_self() {
        let src = "protocol Builder[K, V]\n    static build_empty() -> Self ! alloc\nstruct Store[A, B] impl Builder[A, B]\n    entries: Dict[A, B]\nstatic Store.build_empty() -> Store[A, B] ! alloc\n    Store(Dict.new[A, B]())\n";
        let validate = |s: &str| -> DiagResult<()> {
            let mut p = crate::parser::parse(s).map_err(|d| vec![d])?;
            crate::methods::desugar_method_defs(&mut p)?;
            let env = crate::infer::type_env_of_program(&p);
            check_program_protocols(&p, &env)
        };
        assert!(validate(src).is_ok());
        assert!(validate(&src.replace("-> Store[A, B]", "-> Store[B, A]")).is_err());
        assert!(validate(&src.replace("static Store.build_empty() -> Store[A, B] ! alloc", "static Store.build_empty() -> Store[A, B]")).is_err());
    }
}

#[cfg(test)]
mod nominal_mapping_resolution_tests {
    use super::*;

    fn env(src: &str) -> TypeEnv {
        let program = crate::parser::parse(src).unwrap();
        crate::infer::type_env_of_program(&program)
    }

    fn named(name: &str, args: Vec<Type>) -> Type {
        Type::Named { name: name.into(), args, span: Span::default() }
    }

    #[test]
    fn resolves_receiver_parameters_not_protocol_parameter_names() {
        let types = env("struct Store[A, B] impl Mapping[B, A], MutableMapping[B, A]\n    key: B\n    value: A\n");
        let store = named("Store", vec![named("Int", vec![]), named("String", vec![])]);
        let (key, value) = nominal_mapping_args(&types, &store, true).unwrap().unwrap();
        assert!(types_equal_modulo_span(&key, &named("String", vec![])));
        assert!(types_equal_modulo_span(&value, &named("Int", vec![])));
    }

    #[test]
    fn immutable_builder_has_no_mutable_mapping_requirement() {
        let types = env("struct Frozen[A, B] impl Mapping[A, B], MappingBuilder[A, B]\n    key: A\n    value: B\nstruct Wrong[A, B] impl Mapping[A, B], MappingBuilder[B, A]\n    key: A\n    value: B\nstruct BuilderOnly[A, B] impl MappingBuilder[A, B]\n    key: A\n    value: B\n");
        let args = vec![named("String", vec![]), named("Int", vec![])];
        let frozen = named("Frozen", args.clone());
        assert!(nominal_mapping_builder_args(&types, &frozen).unwrap().is_some());
        assert!(nominal_mapping_args(&types, &frozen, true).unwrap().is_none());
        assert!(nominal_mapping_builder_args(&types, &named("Wrong", args.clone())).is_err());
        assert!(nominal_mapping_builder_args(&types, &named("BuilderOnly", args)).is_err());
    }

    #[test]
        fn rejects_inconsistent_mutable_claim_and_requires_nominal_conformance() {
        let types = env("struct Store[A, B] impl Mapping[A, B], MutableMapping[B, A]\n    key: A\n    value: B\nstruct Lookalike\n    value: Int\n");
        let store = named("Store", vec![named("Int", vec![]), named("String", vec![])]);
        assert!(nominal_mapping_args(&types, &store, true).is_err());
        assert!(nominal_mapping_args(&types, &store, false).unwrap().is_some());
        assert!(nominal_mapping_args(&types, &named("Lookalike", vec![]), false).unwrap().is_none());
    }
}

#[cfg(test)]
mod concrete_generic_bound_tests {
    use super::*;
    #[test]
    fn nominal_evidence_not_method_names() {
        let src = "protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nstruct Good impl Ord\n    value: Int\nstruct Bad\n    value: Int\nmethod Bad.compare(&self, other: &Bad) -> Int\n    0\nfn check[T: Ord](x: T) -> Int\n    42\n";
        let p = crate::parser::parse_with_generic_bounds(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let f = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "check" => Some(f), _ => None,
        }).unwrap();
        for (name, expected) in [("Int", true), ("Good", true), ("Bad", false), ("String", false)] {
            let ty = Type::Named { name: name.into(), args: vec![], span: f.span };
            let sub = HashMap::from([("T".into(), ty)]);
            assert_eq!(validate_concrete_bounds(&env, &f.generic_bounds, &sub, f.span).is_ok(), expected);
        }
        assert!(validate_concrete_bounds(&env, &f.generic_bounds, &HashMap::new(), f.span).is_err());
    }
}

#[cfg(test)]
mod generic_struct_bound_tests {
    use super::*;
    #[test]
    fn bounded_struct_arguments_require_nominal_evidence() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nimpl Int Ord\nstruct Store[K: Ord, V]\n    key: K\n    value: V\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let def = &env.structs["Store"];
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: def.span };
        assert!(validate_struct_bounds(&env, def, &[named("Int"), named("String")], def.span).is_ok());
        assert!(validate_struct_bounds(&env, def, &[named("String"), named("Int")], def.span).is_err());
        assert!(validate_struct_bounds(&env, def, &[named("Unknown"), named("Int")], def.span).is_err());
        assert!(validate_struct_bounds(&env, def, &[named("Int")], def.span).is_err());
    }
}

#[cfg(test)]
mod forwarded_generic_bound_tests {
    use super::*;
    #[test]
    fn forwarding_requires_matching_nominal_claim_and_arguments() {
        let p = crate::parser::parse_with_generic_bounds("protocol P[V]\n    method len(&self) -> Int\nfn target[T: P[V], V](x: T, y: V) -> Int\n    42\nfn caller[K: P[W], W](x: K, y: W) -> Int\n    0\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let target = &env.fn_defs["target"];
        let caller = &env.fn_defs["caller"];
        let named = |name: &str| Type::Named { name: name.into(), args: vec![], span: target.span };
        let sub = HashMap::from([("T".into(), named("K")), ("V".into(), named("W"))]);
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &caller.type_params, &caller.generic_bounds, target.span).is_ok());
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &caller.type_params, &[], target.span).is_err());
        let mismatch = HashMap::from([("T".into(), named("K")), ("V".into(), named("Int"))]);
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &mismatch, &caller.type_params, &caller.generic_bounds, target.span).is_err());
    }

    #[test]
    fn abstract_parameter_does_not_inherit_homonymous_concrete_claim() {
        let p = crate::parser::parse_with_generic_bounds("protocol P\n    method len(&self) -> Int\nstruct K impl P\n    value: Int\nfn target[T: P](x: T) -> Int\n    42\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let target = &env.fn_defs["target"];
        let sub = HashMap::from([("T".into(), Type::Named { name: "K".into(), args: vec![], span: target.span })]);
        assert!(validate_concrete_bounds(&env, &target.generic_bounds, &sub, target.span).is_ok());
        assert!(validate_bounds_in_scope(&env, &target.generic_bounds, &sub, &["K".into()], &[], target.span).is_err());
    }
}

#[cfg(test)]
mod implicit_protocol_parameter_tests {
    use super::*;
    #[test]
    fn each_parameter_gets_independent_bound_preserving_borrows() {
        let source = "protocol Ord\n    method compare(&self, other: &Self) -> Int\nfn check(a: &Ord, b: &Ord, c: &mut Ord, d: Ord, boxed: any[Ord]) -> Int\n    42\n";
        let mut p = crate::parser::parse_with_generic_bounds(source).unwrap();
        let protocols = crate::infer::type_env_of_program(&p).protocols;
        lower_implicit_protocol_parameters(&mut p, &protocols).unwrap();
        let Item::Fn(f) = &p.items[1] else { panic!("function") };
        assert_eq!(f.generic_bounds.len(), 4);
        assert_ne!(f.type_params[0], f.type_params[1]);
        for (i, bound) in f.generic_bounds.iter().enumerate() {
            assert_eq!(bound.parameter, f.type_params[i]);
            assert_eq!(bound.protocols[0].name, "Ord");
        }
        assert!(matches!(&f.params[0].ty, Type::Ref { mutable: false, inner, .. }
            if matches!(inner.as_ref(), Type::Named { name, .. } if name == &f.type_params[0])));
        assert!(matches!(&f.params[2].ty, Type::Ref { mutable: true, .. }));
        assert!(matches!(&f.params[3].ty, Type::Named { name, .. } if name == &f.type_params[3]));
        assert!(matches!(&f.params[4].ty, Type::Named { name, .. } if name == "any"));
        assert!(reject_unenabled_implicit_bounds(&p).is_err());
    }

    #[test]
    fn preserves_protocol_arguments_and_explicit_parameter_shadowing() {
        let mut p = crate::parser::parse_with_generic_bounds("protocol P[V]\n    method len(&self) -> Int\nfn check[T](a: &P[T], b: T) -> Int\n    42\nfn shadow[P](x: P) -> Int\n    42\n").unwrap();
        let protocols = crate::infer::type_env_of_program(&p).protocols;
        lower_implicit_protocol_parameters(&mut p, &protocols).unwrap();
        let Item::Fn(f) = &p.items[1] else { panic!("function") };
        assert_eq!(f.type_params[0], "T");
        assert!(matches!(&f.generic_bounds[0].protocols[0].args[0], Type::Named { name, .. } if name == "T"));
        let Item::Fn(shadow) = &p.items[2] else { panic!("function") };
        assert!(shadow.generic_bounds.is_empty());
    }
}

#[cfg(test)]
mod symbolic_struct_bound_tests {
    use super::*;
    #[test]
    fn struct_application_uses_caller_evidence() {
        let p = crate::parser::parse_with_generic_bounds("protocol Ord\n    method compare(&self, other: &Self) -> Int\nstruct Store[K: Ord]\n    key: K\nfn good[T: Ord](x: T) -> Int\n    42\nfn bad[T](x: T) -> Int\n    42\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        let def = &env.structs["Store"];
        let t = Type::Named { name: "T".into(), args: vec![], span: def.span };
        *env.current_fn.borrow_mut() = "good".into();
        assert!(validate_struct_bounds(&env, def, &[t.clone()], def.span).is_ok());
        *env.current_fn.borrow_mut() = "bad".into();
        assert!(validate_struct_bounds(&env, def, &[t], def.span).is_err());
    }
}
