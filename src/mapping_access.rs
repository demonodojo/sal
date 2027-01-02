//! Resolve mapping subscripts/dot access to ordinary checked calls.
//! No operator is selected from method spelling alone.
use std::collections::HashMap;
use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{infer_program_with_env, TypeEnv};
use crate::parser::{MAPPING_INDEX, MAPPING_IN, MAPPING_NOT_IN, MAPPING_DELETE};
use crate::span::Span;

type ExprTypes = HashMap<(u32, u32), Type>;

pub(crate) struct Selection {
    pub name: String,
    pub args: Vec<Type>,
    pub key: Type,
    pub value: Type,
    pub positional: bool,
}
impl Selection {
    pub fn builtin(&self) -> bool { self.name == "Dict" }
    pub fn native_sequence(&self) -> bool { self.name == "List" }
}

pub(crate) fn scalar(ty: &Type) -> bool {
    matches!(ty, Type::Named { name, args, .. }
        if args.is_empty() && matches!(name.as_str(), "Int" | "Float" | "Bool" | "Symbol"))
}

fn error(message: &str, span: Span) -> Vec<Diagnostic> {
    vec![Diagnostic::new(ErrorCode::EType, message, span)]
}

/// During preliminary inference, a mapping entry used as a receiver of
/// mutation is an exclusive place, not a shared value read. Restrict this
/// initial path to the builtin adapter until nominal reborrows are audited.
pub(crate) fn nested_receiver(
    types: &TypeEnv, receiver: &Type, field: Option<&str>, span: Span,
) -> DiagResult<Option<Type>> {
    let Some(s) = select_operation(types, receiver, field, "at_mut", span)? else { return Ok(None) };
    if !s.builtin() || !matches!(&s.value, Type::Named { name, args, .. } if name == "Dict" && args.len() == 2) {
        return Err(error("nested mutation currently requires a Dict-valued Dict entry", span));
    }
    Ok(Some(Type::Ref { mutable: true, lifetime: None, inner: Box::new(s.value), span }))
}

pub(crate) fn select(
    types: &TypeEnv, receiver: &Type, field: Option<&str>, mutable: bool, span: Span,
) -> DiagResult<Option<Selection>> {
    // Only bracket reads and replacement use the native sequence adapter.
    if field.is_none() {
        let mut ty = receiver;
        let mut shared = false;
        while let Type::Ref { inner, mutable, .. } = ty {
            shared |= !*mutable;
            ty = inner;
        }
        if let Type::Named { name, args, .. } = ty {
            if name == "List" && args.len() == 1 {
                if mutable && shared {
                    return Err(vec![Diagnostic::new(ErrorCode::EBorrow, "cannot mutate a shared sequence", span)]);
                }
                return Ok(Some(Selection {
                    name: name.clone(), args: args.clone(),
                    key: Type::Named { name: "Int".into(), args: vec![], span },
                    value: args[0].clone(), positional: true,
                }));
            }
            if let Some(read) = crate::protocols::nominal_sequence_elem(types, ty, false)? {
                if crate::protocols::nominal_mapping_args(types, ty, false)?.is_some() {
                    return Err(error("ambiguous bracket access: receiver claims both Sequence and Mapping", span));
                }
                if mutable && shared {
                    return Err(vec![Diagnostic::new(ErrorCode::EBorrow, "cannot mutate a shared sequence", span)]);
                }
                if mutable && crate::protocols::nominal_sequence_elem(types, ty, true)?.is_none() {
                    return Err(error("sequence assignment requires MutableSequence", span));
                }
                let s = Selection { name: name.clone(), args: args.clone(),
                    key: Type::Named { name: "Int".into(), args: vec![], span },
                    value: read, positional: true };
                check_custom_operation(types, ty, &s, "at", span)?;
                if mutable { check_custom_operation(types, ty, &s, "at_mut", span)?; }
                return Ok(Some(s));
            }
        }
    }
    select_operation(types, receiver, field, if mutable { "put" } else { "at" }, span)
}

pub(crate) fn select_operation(
    types: &TypeEnv, receiver: &Type, field: Option<&str>, operation: &str, span: Span,
) -> DiagResult<Option<Selection>> {
    let mutable = matches!(operation, "put" | "remove" | "at_mut");
    let mut ty = receiver;
    let mut shared = false;
    while let Type::Ref { inner, mutable, .. } = ty {
        shared |= !*mutable;
        ty = inner;
    }
    let Type::Named { name, args, .. } = ty else { return Ok(None) };
    // Existing structural fields have priority over dot mapping sugar.
    if let Some(field) = field {
        if types.structs.get(name).is_some_and(|s| s.fields.iter().any(|f| f.name == field)) {
            return Ok(None);
        }
    }
    let pair = if name == "Dict" && args.len() == 2 {
        Some((args[0].clone(), args[1].clone()))
    } else {
        let read = crate::protocols::nominal_mapping_args(types, ty, false)?;
        if mutable && read.is_some() {
            Some(crate::protocols::nominal_mapping_args(types, ty, true)?
                .ok_or_else(|| error("mapping assignment requires MutableMapping", span))?)
        } else { read }
    };
    let Some((key, value)) = pair else { return Ok(None) };
    if mutable && shared {
        return Err(vec![Diagnostic::new(ErrorCode::EBorrow, "cannot mutate a shared mapping", span)]);
    }
    if field.is_some() && !matches!(&key, Type::Named { name, args, .. } if name == "String" && args.is_empty()) {
        return Err(error("mapping dot access requires String keys; use a subscript", span));
    }
    let selection = Selection { name: name.clone(), args: args.clone(), key, value, positional: false };
    if !selection.builtin() {
        check_custom_operation(types, ty, &selection, operation, span)?;
    }
    Ok(Some(selection))
}

/// The map a `for`, a union or a spread walks (SPEC «Protocolos Mapping»): a type, also behind a
/// reference, that claims IterableMapping. `None` for any other type, a `Dict` included.
pub(crate) fn iterable(types: &TypeEnv, receiver: &Type, span: Span) -> DiagResult<Option<Selection>> {
    let mut ty = receiver;
    while let Type::Ref { inner, .. } = ty { ty = inner; }
    let Type::Named { name, args, .. } = ty else { return Ok(None) };
    let Some((key, value)) = crate::protocols::nominal_iterable_mapping_args(types, ty)? else { return Ok(None) };
    let selection = Selection { name: name.clone(), args: args.clone(), key, value, positional: false };
    for operation in ["first_position", "next_position", "key_at", "value_at", "into_entries"] {
        check_custom_operation(types, ty, &selection, operation, span)?;
    }
    Ok(Some(selection))
}

/// A same-named local protocol is not enough to authorize an unsafe
/// lowering. Verify the concrete operation signature as well as the
/// nominal claim. The ordinary protocol pass still checks conformance.
fn check_custom_operation(
    types: &TypeEnv, receiver: &Type, s: &Selection, operation: &str, span: Span,
) -> DiagResult<()> {
    let mutable = matches!(operation, "put" | "remove" | "at_mut");
    let name = format!("{}__{}", s.name, operation);
    let f = types.fn_defs.get(&name)
        .ok_or_else(|| error("mapping claim has no required indexing operation", span))?;
    let params = crate::specialize::type_params_of(f);
    if params.len() != s.args.len() || f.method_kind != MethodKind::Method {
        return Err(error("mapping operation has an incompatible receiver", span));
    }
    let sub: HashMap<String, Type> = params.into_iter().zip(s.args.iter().cloned()).collect();
    let reference = |inner: Type, mutable| Type::Ref {
        mutable, lifetime: None, inner: Box::new(inner), span,
    };
    let int = Type::Named { name: "Int".into(), args: vec![], span };
    let mut want = match operation {
        "first_position" => vec![reference(receiver.clone(), false)],
        "next_position" | "key_at" | "value_at" => vec![reference(receiver.clone(), false), int.clone()],
        "into_entries" => vec![receiver.clone()],
        "put" => vec![reference(receiver.clone(), true), s.key.clone()],
        "at" | "at_mut" if s.positional => vec![reference(receiver.clone(), mutable), int.clone()],
        _ => vec![reference(receiver.clone(), mutable), reference(s.key.clone(), false)],
    };
    let (ret, effects) = match operation {
        "put" => {
            want.push(s.value.clone());
            (Type::Named { name: "Unit".into(), args: vec![], span }, vec![Effect::Alloc])
        }
        "has" | "remove" => (Type::Named { name: "Bool".into(), args: vec![], span }, vec![]),
        "at_mut" => (reference(s.value.clone(), true), vec![Effect::Panic]),
        "first_position" | "next_position" => (int, vec![]),
        "key_at" => (reference(s.key.clone(), false), vec![Effect::Panic]),
        "into_entries" => {
            // `List[MapEntry[K, V]]`, whatever name the entry struct has in this module.
            let entry = match &f.ret {
                Type::Named { name, args, .. } if name == "List" && args.len() == 1 => match &args[0] {
                    Type::Named { name, .. } if name == "MapEntry" || name.ends_with("__MapEntry") => name.clone(),
                    _ => String::new(),
                },
                _ => String::new(),
            };
            let entry = Type::Named { name: entry, args: vec![s.key.clone(), s.value.clone()], span };
            (Type::Named { name: "List".into(), args: vec![entry], span }, vec![Effect::Alloc])
        }
        _ => (reference(s.value.clone(), false), vec![Effect::Panic]),
    };
    if f.params.len() != want.len()
        || !f.params.iter().zip(&want).all(|(p, t)| crate::protocols::types_equal_modulo_span(&crate::specialize::subst(&p.ty, &sub), t))
        || !crate::protocols::types_equal_modulo_span(&crate::specialize::subst(&f.ret, &sub), &ret)
        || f.effects != effects {
        return Err(error("mapping operation does not match the indexing contract", span));
    }
    Ok(())
}

pub(crate) fn is_index(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, args, .. }
        if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX))
}

pub(crate) fn parts(e: &Expr) -> Option<(&Expr, Option<&Expr>, Option<&str>)> {
    match e {
        Expr::Call { args, .. } if is_index(e) => Some((&args[0], Some(&args[1]), None)),
        Expr::Field { base, field, .. } => Some((base.as_ref(), None, Some(field.as_str()))),
        _ => None,
    }
}

fn is_operator(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. }
        if matches!(name.as_str(), MAPPING_IN | MAPPING_NOT_IN | MAPPING_DELETE) || crate::parser::compound_op(name).is_some()))
}

fn scan(program: &Program, explicit_only: bool) -> bool {
    program.items.iter().any(|item| {
        let Item::Fn(f) = item else { return false };
        let mut b = f.body.clone();
        let mut found = false;
        crate::specialize::walk_block(&mut b, &mut |e| {
            found |= is_index(e) || is_operator(e) || (!explicit_only && matches!(e, Expr::Field { .. }));
        }, &mut |_| {});
        found
    })
}
pub(crate) fn has_candidates(program: &Program) -> bool { scan(program, false) }
pub(crate) fn has_indexes(program: &Program) -> bool { scan(program, true) }

pub(crate) fn lower(program: &mut Program, env: &TypeEnv) -> DiagResult<()> {
    if !has_candidates(program) { return Ok(()); }
    let mut preliminary = env.clone();
    preliminary.mapping_syntax = true;
    let inferred = match infer_program_with_env(program, &preliminary) {
        Ok(out) => out,
        // Existing structural/member programs may need specialization before
        // inference succeeds. Do not change their early-error behavior.
        Err(_) if !has_indexes(program) => return Ok(()),
        Err(d) => return Err(d),
    };
    let per_fn: HashMap<_, ExprTypes> = inferred.expr_types_by_fn.into_iter()
        .map(|(f, entries)| (f.name, entries.into_iter()
            .map(|e| ((e.span_start, e.span_end), e.ty)).collect()))
        .collect();
    for item in &mut program.items {
        let Item::Fn(f) = item else { continue };
        if let Some(types) = per_fn.get(&f.name) {
            lower_block(&mut f.body, types, env)?;
        }
    }
    if has_indexes(program) {
        return Err(error("mapping index remains in an unsupported context", Span::default()));
    }
    Ok(())
}

fn ty_at<'a>(e: &Expr, types: &'a ExprTypes) -> Option<&'a Type> {
    let s = e.span();
    types.get(&(s.start, s.end))
}
fn selected(e: &Expr, mutable: bool, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Option<Selection>> {
    let Some((base, _, field)) = parts(e) else { return Ok(None) };
    let Some(ty) = ty_at(base, types) else {
        return if is_index(e) { Err(error("cannot resolve mapping receiver type", e.span())) } else { Ok(None) };
    };
    select(env, ty, field, mutable, e.span())
}
fn operands(e: &Expr) -> (Expr, Expr) {
    let (base, key, field) = parts(e).expect("mapping access");
    let span = e.span();
    let key = key.cloned().unwrap_or_else(|| Expr::String {
        value: field.unwrap().into(), parts: vec![],
        span: Span { start: span.end.saturating_sub(1), ..span },
    });
    (base.clone(), key)
}
fn call(name: String, type_args: Vec<TypeArg>, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Call { func: Box::new(Expr::Ident { name, span }), type_args, args, span }
}
fn stable(e: &Expr) -> bool {
    match e {
        Expr::Ident { .. } => true,
        Expr::Field { base, .. } => stable(base),
        _ => false,
    }
}
fn borrowed(e: Expr, mutable: bool) -> Expr {
    let span = e.span();
    Expr::Unary {
        op: if mutable { UnOp::RefMut } else { UnOp::Ref },
        expr: Box::new(e),
        // The operand and the borrow have distinct type-table identities.
        span: Span { end: span.end.saturating_add(1), ..span },
    }
}

fn borrowed_receiver(e: Expr, receiver_ty: &Type, mutable: bool) -> Expr {
    if matches!(receiver_ty, Type::Ref { mutable: existing, .. } if !mutable || *existing) {
        e
    } else {
        borrowed(e, mutable)
    }
}
fn custom_operands(
    base: Expr, receiver_ty: &Type, key: Expr, key_was_ref: bool, selection: &Selection, mutable: bool, owned_key: bool, span: Span,
) -> DiagResult<Vec<Expr>> {
    if !stable(&base) {
        return Err(error("bind the custom mapping receiver to a local before indexing", span));
    }
    if !key_was_ref && !stable(&key) && !scalar(&selection.key)
        && !matches!(&key, Expr::String { parts, .. } if parts.is_empty()) {
        return Err(error("bind an owned computed custom mapping key to a local before indexing", key.span()));
    }
    Ok(vec![borrowed_receiver(base, receiver_ty, mutable), if owned_key || key_was_ref { key } else { borrowed(key, false) }])
}

/// A nested operation never publishes a pointer to the interior map. Its keys are arguments of
/// one runtime walk: evaluated from the root to the leaf, before the walk (`path_key`).
fn nested_operands(receiver: &Expr, types: &ExprTypes, env: &TypeEnv, mutable: bool)
    -> DiagResult<Option<Vec<Expr>>> {
    let mut cursor = receiver;
    let mut keys = Vec::new();
    while let Some((base, _, field)) = parts(cursor) {
        let Some(base_ty) = ty_at(base, types) else {
            return Err(error("cannot resolve nested map receiver", cursor.span()));
        };
        let Some(selection) = select_operation(env, base_ty, field,
            if mutable { "at_mut" } else { "at" }, cursor.span())? else { break };
        if !selection.builtin() || !matches!(&selection.value, Type::Named { name, args, .. }
            if name == "Dict" && args.len() == 2) {
            return Err(error("nested traversal currently requires builtin Dict-valued entries", cursor.span()));
        }
        let (_, key) = operands(cursor);
        keys.push(path_key(key, types, env)?);
        cursor = base;
    }
    if keys.is_empty() { return Ok(None); }
    // The remaining path must be a physical place, not another lookup
    // hidden behind a struct field or a temporary.
    if !stable(cursor) {
        return Err(error("nested traversal requires a stable outer map", cursor.span()));
    }
    let mut physical = cursor;
    while let Expr::Field { base, field, .. } = physical {
        let bt = ty_at(base, types).ok_or_else(|| error("cannot resolve outer map field", physical.span()))?;
        if select_operation(env, bt, Some(field), "at", physical.span())?.is_some() {
            return Err(error("map lookup behind a physical field is not yet a stable place", physical.span()));
        }
        physical = base;
    }
    keys.reverse();
    let receiver_ty = ty_at(cursor, types).ok_or_else(|| error("cannot resolve nested map receiver type", cursor.span()))?;
    let mut args = vec![borrowed_receiver(cursor.clone(), receiver_ty, mutable)];
    args.extend(keys);
    Ok(Some(args))
}

/// `String`, or a shared reference to one.
fn is_string(t: &Type) -> bool {
    match t {
        Type::Ref { mutable: false, inner, .. } => is_string(inner),
        Type::Named { name, args, .. } => name == "String" && args.is_empty(),
        _ => false,
    }
}

fn nested_key(key: &Expr, types: &ExprTypes) -> bool {
    // No field chains: an apparent field may itself be mapping sugar.
    if matches!(key, Expr::Field { .. }) { return false; }
    inert_key(key) && !matches!(ty_at(key, types), Some(Type::Ref { mutable: true, .. }))
}

/// A key of a nested path. A literal or a local is used as it is. A computed key (a call, a field,
/// a read of another map) is lowered and evaluated in place, with the other keys, from the root to
/// the leaf and before the walk (SPEC «Lectura»). The walk borrows its keys: a `String` a call
/// returns is released after it, like the key of `dict_get` (`reads_key_arg` in src/drops.rs).
/// `mapping_path_key_ok` in selfhost/sem/infer.sal.
fn path_key(mut key: Expr, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Expr> {
    if nested_key(&key, types) { return Ok(key); }
    if !ty_at(&key, types).is_some_and(|t| scalar(t) || is_string(t)) {
        return Err(error("the key of a nested path must be an Int, a String or a Symbol", key.span()));
    }
    visit(&mut key, types, env)?;
    Ok(key)
}

/// Lower a chain of native List reads inside a single lexical block. Each
/// intermediate List stays borrowed from the previous local; only a scalar
/// leaves the block. No temporary owned container or unchecked raw handle.
fn nested_sequence_read(e: &Expr, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Expr> {
    let span = e.span();
    let mut cursor = e;
    let mut levels = Vec::new();
    while is_index(cursor) {
        let (base, key, _) = parts(cursor).expect("index parts");
        let key = key.expect("index operand");
        let bt = ty_at(base, types).ok_or_else(|| error("cannot resolve sequence path", cursor.span()))?;
        let s = select(env, bt, None, false, cursor.span())?
            .filter(|s| s.native_sequence())
            .ok_or_else(|| error("nested sequence read requires a native List path", cursor.span()))?;
        // Effects in indices would require a root loan spanning evaluation
        // of subsequent indices. Keep that case deferred.
        if !matches!(key, Expr::Ident { .. } | Expr::Int { .. }) {
            return Err(error("bind nested sequence indices to Int locals first", key.span()));
        }
        levels.push((cursor.span(), key.clone(), s.value));
        cursor = base;
    }
    if !matches!(cursor, Expr::Ident { .. })
        || !matches!(ty_at(cursor, types), Some(Type::Named { name, .. }) if name == "List") {
        return Err(error("nested sequence read requires an owned local List root", span));
    }
    let mut receiver = cursor.clone();
    let mut stmts = Vec::new();
    for (depth, (at, key, value)) in levels.into_iter().rev().enumerate() {
        let lookup = call("list_get".into(), vec![], vec![receiver, key], at);
        if scalar(&value) {
            return Ok(Expr::Block(Block { stmts, tail: Some(Box::new(lookup)), span }));
        }
        if !matches!(&value, Type::Named { name, args, .. } if name == "List" && args.len() == 1) {
            return Err(error("nested sequence path must traverse List elements", at));
        }
        let name = format!("$seq_read_{}_{}_{}", span.start, span.end, depth);
        let ty = Type::Ref { mutable: false, lifetime: None, inner: Box::new(value), span: at };
        stmts.push(Stmt::Let { name: name.clone(), ty: Some(ty), init: lookup,
            frozen: false, stack: false, span: at });
        let pos = crate::mapping_literals::SyntheticSpans::at(at, types).next();
        receiver = Expr::Ident { name, span: pos };
    }
    Err(error("nested sequence read must end in a scalar element", span))
}

fn read(e: &mut Expr, selection: Selection, types: &ExprTypes, env: &TypeEnv) -> DiagResult<()> {
    let span = e.span();
    let (mut base, mut key) = operands(e);
    if selection.native_sequence() {
        if is_index(&base) {
            if !scalar(&selection.value) {
                return Err(error("nested sequence read must end in a scalar element", span));
            }
            *e = nested_sequence_read(e, types, env)?;
            return Ok(());
        }
        if !stable(&base) {
            return Err(error("sequence indexing requires a stable List receiver", span));
        }
        let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve sequence receiver", span))?;
        let borrowed_value = !scalar(&selection.value);
        if borrowed_value && (!owned_nested_value(&selection.value)
            || !matches!(&base, Expr::Ident { .. }) || matches!(receiver_ty, Type::Ref { .. })
            || !inert_key(&key)) {
            return Err(error("borrowed sequence indexing requires an owned local and an inert Int index; use get for other cases", span));
        }
        visit(&mut base, types, env)?;
        visit(&mut key, types, env)?;
        // For a persistent element loan, use the same receiver-origin
        // convention as ordinary xs.get(i), not a temporary reference.
        let receiver = if borrowed_value { base } else { borrowed_receiver(base, receiver_ty, false) };
        *e = call("list_get".into(), vec![], vec![receiver, key], span);
        return Ok(());
    }
    if selection.positional {
        if !scalar(&selection.value) || !matches!(&base, Expr::Ident { .. }) {
            return Err(error("custom sequence read currently requires a local receiver and scalar element", span));
        }
        let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve sequence receiver", span))?;
        visit(&mut key, types, env)?;
        let generics = selection.args.into_iter().map(TypeArg::Type).collect();
        let at = crate::mapping_literals::SyntheticSpans::at(span, types).next();
        let lookup = call(format!("{}__at", selection.name), generics,
            vec![borrowed_receiver(base, receiver_ty, false), key], at);
        *e = Expr::Unary { op: UnOp::Deref, expr: Box::new(lookup), span };
        return Ok(());
    }
    if let Some(mut path) = nested_operands(&base, types, env, false)? {
        if !selection.builtin() {
            return Err(error("nested indexing currently requires builtin Dict", span));
        }
        key = path_key(key, types, env)?;
        let marker = if scalar(&selection.value) {
            "$dict_nested_index"
        } else if owned_nested_value(&selection.value) || crate::infer::dict_lent_value_supported(&selection.value) {
            let Expr::Unary { op: UnOp::Ref, expr, .. } = path.remove(0) else {
                return Err(error("nested shared lookup requires a stable root", span));
            };
            let root_ty = ty_at(&expr, types).ok_or_else(|| error("cannot resolve nested shared lookup root", span))?;
            if matches!(root_ty, Type::Ref { .. }) {
                return Err(error("nested shared lookup requires an owned root", span));
            }
            path.insert(0, *expr);
            "$dict_nested_at"
        } else {
            return Err(error("nested shared lookup requires a supported builtin value", span));
        };
        path.push(key);
        *e = call(marker.into(), vec![], path, span);
        return Ok(());
    }
    let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve mapping receiver type", span))?;
    let key_was_ref = matches!(ty_at(&key, types), Some(Type::Ref { .. }));
    visit(&mut base, types, env)?;
    visit(&mut key, types, env)?;
    *e = if selection.builtin() {
        if scalar(&selection.value) {
            // Reserve a shared receiver loan through evaluation of the key.
            // A non-place receiver is gated until temporary lifetimes are
            // supported by all the downstream ownership passes.
            if !stable(&base) {
                return Err(error("bind the mapping receiver to a local before indexing", span));
            }
            call("dict_index".into(), vec![], vec![borrowed_receiver(base, receiver_ty, false), key], span)
        } else {
            // dict_at currently mints a long-lived loan from an owned place.
            // A key expression must not mutate/drop that place before lookup.
            let simple_key = stable(&key) || matches!(&key, Expr::Int { .. })
                || matches!(&key, Expr::String { parts, .. } if parts.is_empty());
            let symbol_key = matches!(&key, Expr::Call { func, args, .. }
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")
                    && matches!(args.as_slice(), [Expr::String { parts, .. }] if parts.is_empty()));
            if !stable(&base) || !(simple_key || symbol_key) {
                return Err(error("bind a borrowed mapping receiver and computed key to locals before indexing", span));
            }
            call("dict_at".into(), vec![], vec![base, key], span)
        }
    } else {
        if !scalar(&selection.value) {
            return Err(error("custom mapping non-scalar borrowed indexing is not yet enabled", span));
        }
        let args = custom_operands(base, receiver_ty, key, key_was_ref, &selection, false, false, span)?;
        let generics = selection.args.into_iter().map(TypeArg::Type).collect();
        let call_span = Span { start: span.start.saturating_add(1), ..span };
        Expr::Unary { op: UnOp::Deref,
            expr: Box::new(call(format!("{}__at", selection.name), generics, args, call_span)), span }
    };
    Ok(())
}

/// Only representations with established builtin drop glue. In particular,
/// do not admit references, tensors or nominal values through this adapter.
pub(crate) fn owned_nested_value(ty: &Type) -> bool {
    let Type::Named { name, args, .. } = ty else { return false };
    match name.as_str() {
        "String" | "Bytes" => args.is_empty(),
        "List" => args.len() == 1 && (scalar(&args[0]) || owned_nested_value(&args[0])),
        "Dict" => args.len() == 2
            && matches!(&args[0], Type::Named { name, args, .. } if args.is_empty() && matches!(name.as_str(), "String" | "Int" | "Symbol"))
            && (scalar(&args[1]) || owned_nested_value(&args[1])),
        _ => false,
    }
}

/// A write operand that evaluates nothing with an effect and reads no map, so it may stay where
/// it is: a local, a literal, `-x`/`!x` of one, or an operator between them. A field is not one
/// (`d.a` may be a read of the map). `write_inert` in selfhost/sem/mapping_literals.sal.
fn write_inert(e: &Expr) -> bool {
    match e {
        Expr::Ident { .. } | Expr::Int { .. } | Expr::Bool { .. } | Expr::Float { .. } | Expr::Unit { .. } => true,
        Expr::String { parts, .. } => parts.is_empty(),
        Expr::Unary { op: UnOp::Neg | UnOp::Not, expr, .. } => write_inert(expr),
        Expr::Binary { op, left, right, .. } => *op != BinOp::Bor && write_inert(left) && write_inert(right),
        Expr::Call { .. } => inert_key(e),
        _ => false,
    }
}

/// Binds a write operand to a local before the statement, as Rust evaluates the value of
/// `place = value` before the place (SPEC «Escritura»). The local is read where the operand was.
fn hoist_operand(e: Expr, ty: Option<Type>, tag: &str, prefix: &mut Vec<Stmt>, types: &ExprTypes, env: &TypeEnv)
    -> DiagResult<Expr> {
    let s = e.span();
    let name = format!("$map_{tag}_{}_{}", s.start, s.end);
    let mut init = e;
    visit(&mut init, types, env)?;
    prefix.push(Stmt::Let { name: name.clone(), ty, init, frozen: false, stack: false,
        span: Span { end: s.start, ..s } });
    // A span no source expression has: the span of a binary operand is its operator, and the
    // borrow checker would take the local for the expression.
    let span = crate::mapping_literals::SyntheticSpans::at(s, types).next();
    Ok(Expr::Ident { name, span })
}

/// The computed keys of a write's path, from the root to the leaf, bound to locals after the
/// value. A field key (`d[s.k]`) stays: it is a physical place, or mapping sugar of its own.
fn hoist_path_keys(e: &Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Expr> {
    let Some((base, key, field)) = parts(e) else { return Ok(e.clone()) };
    let Some(base_ty) = ty_at(base, types) else { return Ok(e.clone()) };
    if select(env, base_ty, field, false, e.span())?.is_none() { return Ok(e.clone()); }
    let new_base = hoist_path_keys(base, prefix, types, env)?;
    let mut out = e.clone();
    match &mut out {
        Expr::Call { args, .. } => {
            args[0] = new_base;
            let k = key.expect("index key").clone();
            if !write_inert(&k) && !matches!(k, Expr::Field { .. }) {
                args[1] = hoist_operand(k, None, "key", prefix, types, env)?;
            }
        }
        Expr::Field { base, .. } => **base = new_base,
        _ => {}
    }
    Ok(out)
}

/// Nested native List replacement: evaluate the owned RHS before borrowing
/// the root, then keep every intermediate exclusive reference local to the
/// write. No persistent interior reference is returned from the block.
fn nested_sequence_write(target: &Expr, value: Expr, selection: Selection, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Vec<Stmt>> {
    let span = Span::merge(target.span(), value.span());
    let mut levels = Vec::new();
    let mut cursor = target;
    while is_index(cursor) {
        let (base, key, _) = parts(cursor).expect("index parts");
        let key = key.expect("index operand");
        let bt = ty_at(base, types).ok_or_else(|| error("cannot resolve sequence path", cursor.span()))?;
        let s = select(env, bt, None, true, cursor.span())?
            .filter(|s| s.native_sequence())
            .ok_or_else(|| error("nested sequence assignment requires a native List path", cursor.span()))?;
        if !matches!(key, Expr::Ident { .. } | Expr::Int { .. }) {
            return Err(error("bind nested sequence indices to Int locals first", key.span()));
        }
        levels.push((cursor.span(), key.clone(), s.value));
        cursor = base;
    }
    if !matches!(cursor, Expr::Ident { .. })
        || !matches!(ty_at(cursor, types), Some(Type::Named { name, .. }) if name == "List") {
        return Err(error("nested sequence assignment requires an owned local List root", span));
    }
    if !scalar(&selection.value) && !owned_nested_value(&selection.value) {
        return Err(error("nested sequence replacement requires a supported owned element", span));
    }
    let mut prefix = Vec::new();
    let end = extent_end(target).max(extent_end(&value));
    // Always bind the value, including inert locals, before any exclusive loan.
    let stored = hoist_operand(value, Some(selection.value), "seq_value", &mut prefix, types, env)?;
    let mut receiver = cursor.clone();
    let mut stmts = Vec::new();
    let count = levels.len();
    let mut spans = crate::mapping_literals::SyntheticSpans::at(Span { start: end, end, ..span }, types);
    for (depth, (at, key, ty)) in levels.into_iter().rev().enumerate() {
        let pos = spans.next();
        if depth + 1 == count {
            stmts.push(Stmt::Expr(call("list_set".into(), vec![], vec![receiver, key, stored], pos)));
            prefix.push(Stmt::Expr(Expr::Block(Block { stmts, tail: None, span })));
            return Ok(prefix);
        }
        if !matches!(&ty, Type::Named { name, args, .. } if name == "List" && args.len() == 1) {
            return Err(error("nested sequence path must traverse List elements", at));
        }
        let name = format!("$seq_write_{}_{}_{}", span.start, span.end, depth);
        let mut loan = borrowed(receiver, true);
        if let Expr::Unary { span: s, .. } = &mut loan { *s = spans.next(); }
        let init = call("list_get".into(), vec![], vec![loan, key], pos);
        let ty = Type::Ref { mutable: true, lifetime: None, inner: Box::new(ty), span: pos };
        stmts.push(Stmt::Let { name: name.clone(), ty: Some(ty), init,
            frozen: false, stack: false, span: pos });
        receiver = Expr::Ident { name, span: spans.next() };
    }
    Err(error("invalid nested sequence assignment", span))
}

/// `place = value` on a map: the value first, then the computed keys of the place, and only then
/// is the map lent for the write (SPEC «Escritura»), so a value or key may read the same map.
fn write(target: &Expr, value: Expr, selection: Selection, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Vec<Stmt>> {
    if selection.positional && !selection.native_sequence() {
        let (base, key) = operands(target);
        let span = Span::merge(target.span(), value.span());
        if !scalar(&selection.value) || !matches!(&base, Expr::Ident { .. }) {
            return Err(error("custom sequence replacement currently requires a local receiver and scalar element", span));
        }
        let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve sequence receiver", span))?;
        let mut out = Vec::new();
        let stored = hoist_operand(value, Some(selection.value), "seq_value", &mut out, types, env)?;
        let index = hoist_operand(key, Some(selection.key), "seq_index", &mut out, types, env)?;
        let mut spans = crate::mapping_literals::SyntheticSpans::at(span, types);
        let at = spans.next();
        let lookup = call(format!("{}__at_mut", selection.name),
            selection.args.into_iter().map(TypeArg::Type).collect(),
            vec![borrowed_receiver(base, receiver_ty, true), index], at);
        let place = Expr::Unary { op: UnOp::Deref, expr: Box::new(lookup), span: spans.next() };
        out.push(Stmt::Assign { target: place, value: stored, span });
        return Ok(out);
    }
    if selection.native_sequence() && parts(target).is_some_and(|(base, _, _)| is_index(base)) {
        return nested_sequence_write(target, value, selection, types, env);
    }
    let mut prefix = Vec::new();
    let value_ty = ty_at(&value, types).cloned();
    let value = if write_inert(&value) { value } else {
        hoist_operand(value, Some(selection.value.clone()), "val", &mut prefix, types, env)?
    };
    let end = extent_end(target).max(prefix.iter().map(|st| match st {
        Stmt::Let { init, .. } => extent_end(init),
        _ => 0,
    }).max().unwrap_or(0));
    let target = hoist_path_keys(target, &mut prefix, types, env)?;
    let mut store = write_place(&target, value, value_ty, selection, types, env)?;
    if !prefix.is_empty() {
        // The borrow checker orders by source position: the map is lent where the write happens,
        // after the value and the keys, so the write gets spans past the end of the statement.
        if let Stmt::Expr(Expr::Call { func, args, span, .. }) = &mut store {
            *span = Span { start: end, end: end.saturating_add(2), ..*span };
            if let Expr::Ident { span: fs, .. } = func.as_mut() { *fs = *span; }
            if let Some(Expr::Unary { op: UnOp::RefMut, span: rs, .. }) = args.first_mut() {
                *rs = Span { start: end, end: end.saturating_add(1), ..*rs };
            }
        }
    }
    prefix.push(store);
    Ok(prefix)
}

/// Where an expression ends in the source. The span of a binary operation is its operator.
pub(crate) fn extent_end(e: &Expr) -> u32 {
    let own = e.span().end;
    match e {
        Expr::Call { func, args, .. } => args.iter().map(extent_end).fold(own.max(extent_end(func)), u32::max),
        Expr::Binary { left, right, .. } => own.max(extent_end(left)).max(extent_end(right)),
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => own.max(extent_end(expr)),
        Expr::Field { base, .. } => own.max(extent_end(base)),
        _ => own,
    }
}

fn write_place(target: &Expr, mut value: Expr, value_ty: Option<Type>, selection: Selection, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Stmt> {
    let span = Span::merge(target.span(), value.span());
    let (mut base, mut key) = operands(target);
    if selection.native_sequence() {
        if is_index(&base) || !stable(&base) {
            return Err(error("sequence assignment requires a stable List receiver", span));
        }
        let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve sequence receiver", span))?;
        visit(&mut base, types, env)?;
        visit(&mut key, types, env)?;
        visit(&mut value, types, env)?;
        return Ok(Stmt::Expr(call("list_set".into(), vec![],
            vec![borrowed_receiver(base, receiver_ty, true), key, value], span)));
    }
    if let Some(mut path) = nested_operands(&base, types, env, true)? {
        if !selection.builtin() {
            return Err(error("nested assignment requires builtin Dict", span));
        }
        key = path_key(key, types, env)?;
        let name = if scalar(&selection.value) {
            if !nested_key(&value, types) {
                return Err(error("nested scalar assignment requires an inert value", span));
            }
            "$dict_nested_put"
        } else {
            // The replacement is moved in from a local (the value bound before the statement, or a
            // local of the program): never a borrowed handle or an implicit clone.
            if !owned_nested_value(&selection.value)
                || !matches!(&value, Expr::Ident { .. })
                || matches!(value_ty, None | Some(Type::Ref { .. })) {
                return Err(error("the replacement must be an owned value of a supported builtin type", value.span()));
            }
            "$dict_nested_put_owned"
        };
        // The entire traversal and store occur under one root loan.
        // Ordinary dict_put releases the old leaf and takes the new value.
        path.extend([key, value]);
        return Ok(Stmt::Expr(call(name.into(), vec![], path, span)));
    }
    let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve mapping receiver type", span))?;
    let key_was_ref = matches!(ty_at(&key, types), Some(Type::Ref { .. }));
    visit(&mut base, types, env)?;
    visit(&mut key, types, env)?;
    visit(&mut value, types, env)?;
    if !stable(&base) {
        return Err(error("bind the mapping receiver to an owned local or field before assignment", span));
    }
    let (name, generics, mut args) = if selection.builtin() {
        ("dict_put".into(), vec![], vec![borrowed_receiver(base, receiver_ty, true), key])
    } else {
        let args = custom_operands(base, receiver_ty, key, key_was_ref, &selection, true, true, span)?;
        (format!("{}__put", selection.name), selection.args.into_iter().map(TypeArg::Type).collect(), args)
    };
    args.push(value);
    Ok(Stmt::Expr(call(name, generics, args, span)))
}

/// Expand a compound assignment to an exclusive loan of an existing
/// scalar entry followed by an ordinary arithmetic assignment through it.
/// Unlike a read followed by put, this cannot re-evaluate the key or insert
/// a missing entry. Keep the loan alive throughout RHS evaluation.
fn compound(e: &Expr, types: &ExprTypes, env: &TypeEnv) -> DiagResult<Option<Vec<Stmt>>> {
    let Expr::Call { func, args, span, .. } = e else { return Ok(None) };
    let Expr::Ident { name, span: op_span } = func.as_ref() else { return Ok(None) };
    let Some((op, _)) = crate::parser::compound_op(name) else { return Ok(None) };
    if args.len() != 2 { return Err(error("invalid compound assignment", *span)); }
    let target = &args[0];
    let (receiver, _, field) = parts(target).ok_or_else(|| error("compound assignment requires a mapping entry", *span))?;
    let receiver_type = ty_at(receiver, types).ok_or_else(|| error("cannot resolve compound assignment receiver", *span))?;
    let selection = if field.is_none() && matches!(receiver_type, Type::Named { name, .. } if name == "List") {
        select(env, receiver_type, field, true, *span)?
    } else {
        select_operation(env, receiver_type, field, "at_mut", *span)?
    }.ok_or_else(|| error("compound assignment requires a mutable mapping or sequence", *span))?;
    let nested = nested_operands(receiver, types, env, true)?;
    // Direct reborrows remain gated; nested slots are lent from their
    // original owned root and never from an intermediate temporary.
    if nested.is_none() && (!stable(receiver) || matches!(receiver_type, Type::Ref { .. })) {
        return Err(error("compound assignment currently requires an owned local mapping or its owned field", *span));
    }
    let (mut base, mut key) = operands(target);
    let key_was_ref = matches!(ty_at(&key, types), Some(Type::Ref { .. }));
    let mut rhs = args[1].clone();
    if nested.is_none() {
        visit(&mut base, types, env)?;
        visit(&mut key, types, env)?;
    } else if !selection.builtin() {
        return Err(error("nested compound updates require a builtin Dict", *span));
    } else {
        key = path_key(key, types, env)?;
    }
    visit(&mut rhs, types, env)?;
    let mut out = vec![];
    let temp = format!("$map_slot_{}_{}", span.start, span.end);
    // Materialize an effectful scalar key before taking the slot loan.
    // The receiver is a stable place, and the borrow checker checks its
    // subsequent use. Inert owned keys are lent without moving them.
    if nested.is_none() && !inert_key(&key) {
        if key_was_ref || !scalar(&selection.key) {
            return Err(error("bind an owned computed compound assignment key to a local first", key.span()));
        }
        let ks = key.span();
        let kn = format!("{temp}_key");
        out.push(Stmt::Let { name: kn.clone(), ty: None, init: key,
            frozen: false, stack: false, span: ks });
        key = Expr::Ident { name: kn, span: Span { start: ks.end, end: ks.end, ..ks } };
    }
    let (callee, generics, operands) = if let Some(mut path) = nested {
        // The slot borrow is minted by the call, not by a short-lived
        // explicit &mut argument. Keep the existing at_mut origin rule.
        let Expr::Unary { op: UnOp::RefMut, expr, .. } = path.remove(0) else {
            return Err(error("nested slot requires an owned root", *span));
        };
        let root_ty = ty_at(&expr, types).ok_or_else(|| error("cannot resolve nested slot root", *span))?;
        if matches!(root_ty, Type::Ref { .. }) {
            return Err(error("nested compound updates currently require an owned root", *span));
        }
        path.insert(0, *expr);
        path.push(key);
        ("$dict_nested_slot".into(), vec![], path)
    } else if selection.native_sequence() {
        // Use the ordinary get_mut representation in both compilers.
        ("list_get".into(), vec![], vec![borrowed(base, true), key])
    } else if selection.builtin() {
        ("dict_at_mut".into(), vec![], vec![base, key])
    } else {
        let operands = custom_operands(base, receiver_type, key, key_was_ref, &selection, true, false, *span)?;
        (format!("{}__at_mut", selection.name), selection.args.into_iter().map(TypeArg::Type).collect(), operands)
    };
    let lookup_span = target.span();
    out.push(Stmt::Let { name: temp.clone(), ty: None,
        init: call(callee, generics, operands, lookup_span),
        frozen: false, stack: false, span: lookup_span });
    // Synthetic reference reads have their own span-keyed type identities;
    // the RHS keeps its original source positions and is evaluated once.
    let point = |at| Span { start: at, end: at, ..*op_span };
    let deref = |id_span, deref_span| Expr::Unary {
        op: UnOp::Deref, expr: Box::new(Expr::Ident { name: temp.clone(), span: id_span }), span: deref_span,
    };
    let left = deref(point(op_span.start), Span { end: op_span.start + 1, ..*op_span });
    let store = deref(point(span.end), Span { start: span.end, end: span.end.saturating_add(1), ..*span });
    let value = Expr::Binary { op, left: Box::new(left), right: Box::new(rhs), span: *op_span };
    out.push(Stmt::Assign { target: store, value, span: *span });
    Ok(Some(out))
}

fn lower_block(block: &mut Block, types: &ExprTypes, env: &TypeEnv) -> DiagResult<()> {
    let mut out = Vec::new();
    for mut statement in std::mem::take(&mut block.stmts) {
        if let Stmt::Expr(e) = &statement {
            if let Some(stmts) = compound(e, types, env)? {
                out.extend(stmts);
                continue;
            }
        }
        let st = &mut statement;
        if let Stmt::Assign { target, value, .. } = st {
            if let Some(selection) = selected(target, true, types, env)? {
                out.extend(write(target, value.clone(), selection, types, env)?);
                continue;
            }
        }
        match st {
            Stmt::Let { init, .. } => visit(init, types, env)?,
            Stmt::Assign { target, value, .. } => { visit(target, types, env)?; visit(value, types, env)?; }
            Stmt::Expr(e) => visit(e, types, env)?,
            Stmt::Return { value: Some(v), .. } => visit(v, types, env)?,
            Stmt::While { cond, body, .. } => { visit(cond, types, env)?; lower_block(body, types, env)?; }
            _ => {}
        }
        out.push(statement);
    }
    block.stmts = out;
    if let Some(t) = &mut block.tail { visit(t, types, env)?; }
    Ok(())
}
/// Membership is key-first in source. Builtin lookup retains that order
/// via its typed adapter. Custom lookup currently accepts only inert keys,
/// so rearranging them into method receiver order cannot move side effects.
fn inert_key(e: &Expr) -> bool {
    match e {
        Expr::Ident { .. } | Expr::Int { .. } | Expr::Bool { .. } | Expr::Float { .. } => true,
        Expr::String { parts, .. } => parts.is_empty(),
        Expr::Field { base, .. } => stable(base),
        Expr::Call { func, args, .. } => matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")
            && matches!(args.as_slice(), [Expr::String { parts, .. }] if parts.is_empty()),
        _ => false,
    }
}

fn lower_operator(e: &mut Expr, types: &ExprTypes, env: &TypeEnv) -> DiagResult<()> {
    let span = e.span();
    let Expr::Call { func, args, .. } = e else { unreachable!() };
    let Expr::Ident { name, .. } = func.as_ref() else { unreachable!() };
    let deletion = name == MAPPING_DELETE;
    let negated = name == MAPPING_NOT_IN;
    let (mut base, mut key, field) = if deletion {
        let target = &args[0];
        let (_, _, field) = parts(target).ok_or_else(|| error("delete requires a mapping entry", span))?;
        let (base, key) = operands(target);
        (base, key, field)
    } else { (args[1].clone(), args[0].clone(), None) };
    let receiver = ty_at(&base, types).ok_or_else(|| error("cannot resolve mapping receiver", span))?;
    let operation = if deletion { "remove" } else { "has" };
    let selection = select_operation(env, receiver, field, operation, span)?
        .ok_or_else(|| error("operator requires a mapping protocol", span))?;
    if let Some(mut path) = nested_operands(&base, types, env, deletion)? {
        if !selection.builtin() {
            return Err(error("nested membership/deletion requires builtin Dict", span));
        }
        key = path_key(key, types, env)?;
        path.push(key);
        let name = if deletion { "$dict_nested_remove" } else { "$dict_nested_has" };
        let inner_span = if negated { Span { start: span.start.saturating_add(1), ..span } } else { span };
        let inner = call(name.into(), vec![], path, inner_span);
        *e = if negated { Expr::Unary { op: UnOp::Not, expr: Box::new(inner), span } } else { inner };
        return Ok(());
    }
    let receiver_ty = ty_at(&base, types).ok_or_else(|| error("cannot resolve mapping receiver type", span))?;
    let key_was_ref = matches!(ty_at(&key, types), Some(Type::Ref { .. }));
    visit(&mut base, types, env)?;
    visit(&mut key, types, env)?;
    if !stable(&base) {
        return Err(error("bind the mapping receiver to a local before this operation", span));
    }
    let lowered = if selection.builtin() {
        if deletion {
            call("dict_remove".into(), vec![], vec![borrowed_receiver(base, receiver_ty, true), key], span)
        } else {
            // Key evaluation comes before receiver evaluation. No persistent
            // reference is returned; the operation only borrows for its call.
            call("dict_contains_key".into(), vec![], vec![key, borrowed_receiver(base, receiver_ty, false)], span)
        }
    } else {
        if !deletion && !inert_key(&key) {
            return Err(error("bind a computed custom membership key to a local first", span));
        }
        let args = custom_operands(base, receiver_ty, key, key_was_ref, &selection, deletion, false, span)?;
        call(format!("{}__{operation}", selection.name),
            selection.args.into_iter().map(TypeArg::Type).collect(), args, span)
    };
    *e = if negated {
        let mut inner = lowered;
        if let Expr::Call { span: sp, .. } = &mut inner {
            sp.start = sp.start.saturating_add(1);
        }
        Expr::Unary { op: UnOp::Not, expr: Box::new(inner), span }
    } else { lowered };
    Ok(())
}

fn visit(e: &mut Expr, types: &ExprTypes, env: &TypeEnv) -> DiagResult<()> {
    if matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if crate::parser::compound_op(name).is_some())) {
        return Err(error("compound mapping assignment must be a statement", e.span()));
    }
    if is_operator(e) { return lower_operator(e, types, env); }
    if let Some(selection) = selected(e, false, types, env)? {
        return read(e, selection, types, env);
    }
    match e {
        Expr::Call { func, args, .. } => {
            // d.len() is a method, not a read of key "len".
            if let Expr::Field { base, .. } = func.as_mut() {
                visit(base, types, env)?;
            } else { visit(func, types, env)?; }
            for a in args { visit(a, types, env)?; }
        }
        Expr::Field { base, .. } => visit(base, types, env)?,
        Expr::Binary { left, right, .. } => { visit(left, types, env)?; visit(right, types, env)?; }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => visit(expr, types, env)?,
        Expr::Lambda { body, .. } => visit(body, types, env)?,
        Expr::Block(b) | Expr::On { body: b, .. } => lower_block(b, types, env)?,
        Expr::TensorLit { rows, .. } => { for row in rows { for c in row { visit(c, types, env)?; } } }
        Expr::Match { scrutinee, arms, .. } => {
            visit(scrutinee, types, env)?;
            for a in arms { visit(&mut a.body, types, env)?; }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            visit(cond, types, env)?;
            lower_block(then_block, types, env)?;
            for a in elsifs { visit(&mut a.cond, types, env)?; lower_block(&mut a.body, types, env)?; }
            if let Some(b) = else_block { lower_block(b, types, env)?; }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copied_read_and_write_lower_to_checked_dict_calls() {
        let src = "fn read(d: &Dict[String, Int]) -> Int ! panic\n    d.port\nfn write(d: &mut Dict[String, Int]) -> Unit ! alloc\n    d[\"port\"] = 42\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        assert!(!has_indexes(&p));
        let Item::Fn(read) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(read.body.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_index")
                && matches!(&args[0], Expr::Ident { name, .. } if name == "d")));
        let Item::Fn(write) = &p.items[1] else { panic!("expected function") };
        assert!(matches!(&write.body.stmts[0], Stmt::Expr(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_put")
                && matches!(&args[0], Expr::Ident { name, .. } if name == "d")));
    }

    #[test]
    fn membership_and_delete_lower_to_distinct_non_consuming_calls() {
        let src = "fn has(d: &Dict[Int, Int], k: Int) -> Bool\n    k in d\nfn remove(d: &mut Dict[String, Int]) -> Bool\n    delete d.answer\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        assert!(!has_indexes(&p));
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_contains_key")
                && matches!(&args[0], Expr::Ident { name, .. } if name == "k")));
        let Item::Fn(f) = &p.items[1] else { panic!("expected function") };
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_remove")));
    }

    #[test]
    fn actual_struct_fields_are_not_mapping_operations() {
        let src = "struct Record\n    port: Int\n    other: Int\nfn main() -> Int\n    r = Record(0, 0)\n    r.port = 42\n    r.port\n";
        let mut p = crate::parser::parse(src).unwrap();
        let before = p.clone();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        assert_eq!(p, before);
    }

    #[test]
    fn nominal_custom_lookup_calls_implementation_not_runtime_dict() {
        let mut p = crate::parser::parse(include_str!("../tests/lang/mapping/index_custom_immutable_map.sal")).unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        crate::protocols::check_program_protocols(&p, &env).unwrap();
        crate::mapping_literals::lower(&mut p, &env).unwrap();
        lower(&mut p, &env).unwrap();
        let main = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "main" => Some(f),
            _ => None,
        }).unwrap();
        assert!(matches!(main.body.tail.as_deref(), Some(Expr::Unary { op: UnOp::Deref, expr, .. })
            if matches!(expr.as_ref(), Expr::Call { func, .. }
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "FrozenBoolMap__at"))));
    }
}

#[cfg(test)]
mod compound_mapping_lowering_tests {
    use super::*;
    #[test]
    fn compound_update_uses_single_checked_slot() {
        let src = "fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d.put(1, 40)\n    d[1] += 2\n    d[1]\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        let slots = f.body.stmts.iter().filter(|s| matches!(s,
            Stmt::Let { init: Expr::Call { func, .. }, .. }
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_at_mut"))).count();
        assert_eq!(slots, 1);
        assert!(f.body.stmts.iter().any(|s| matches!(s, Stmt::Assign {
            target: Expr::Unary { op: UnOp::Deref, .. },
            value: Expr::Binary { op: BinOp::Add, .. }, ..
        })));
        assert!(!has_indexes(&p));
    }
}

#[cfg(test)]
mod nested_mapping_lowering_tests {
    use super::*;

    #[test]
    fn two_level_read_and_write_use_root_loan_without_interior_handle() {
        let src = "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Dict[String, Int]]()\n    d.server.port = 42\n    d.server.port\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(&f.body.stmts[1], Stmt::Expr(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_put")
                && args.len() == 4 && matches!(&args[0], Expr::Unary { op: UnOp::RefMut, .. })));
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_index")
                && args.len() == 3 && matches!(&args[0], Expr::Unary { op: UnOp::Ref, .. })));
    }
}

#[cfg(test)]
mod deep_mapping_lowering_tests {
    use super::*;
    #[test]
    fn deep_paths_preserve_key_order_and_root_loan() {
        let src = "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Dict[Int, Dict[Symbol, Int]]]()\n    d.server[7][:ok] = 42\n    d.server[7][:ok]\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        let Stmt::Expr(Expr::Call { func, args, .. }) = &f.body.stmts[1] else { panic!("expected lowered store") };
        assert!(matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_put"));
        assert_eq!(args.len(), 5);
        assert!(matches!(&args[0], Expr::Unary { op: UnOp::RefMut, .. }));
        assert!(matches!(&args[1], Expr::String { value, .. } if value == "server"));
        assert!(matches!(&args[2], Expr::Int { value: 7, .. }));
        assert!(matches!(&args[3], Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")));
        assert!(matches!(&args[4], Expr::Int { value: 42, .. }));
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_index")
                && args.len() == 4 && matches!(&args[0], Expr::Unary { op: UnOp::Ref, .. })));
    }
}

#[cfg(test)]
mod nested_compound_lowering_tests {
    use super::*;

    #[test]
    fn deep_compound_update_acquires_only_one_slot_before_rhs() {
        let src = "fn delta() -> Int\n    2\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Dict[Int, Dict[Symbol, Int]]]()\n    d.server[7][:ok] += delta()\n    d.server[7][:ok]\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        let Item::Fn(f) = &p.items[1] else { panic!("expected main") };
        assert_eq!(f.body.stmts.len(), 3);
        let Stmt::Let { name: slot, init: Expr::Call { func, args, .. }, .. } = &f.body.stmts[1] else {
            panic!("expected nested slot binding");
        };
        assert!(matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_slot"));
        assert_eq!(args.len(), 4);
        assert!(matches!(&args[0], Expr::Ident { name, .. } if name == "d"));
        assert!(matches!(&args[1], Expr::String { value, .. } if value == "server"));
        assert!(matches!(&args[2], Expr::Int { value: 7, .. }));
        assert!(matches!(&args[3], Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")));
        let Stmt::Assign { target, value: Expr::Binary { op: BinOp::Add, left, right, .. }, .. } = &f.body.stmts[2] else {
            panic!("expected arithmetic slot update");
        };
        for deref in [target, left.as_ref()] {
            assert!(matches!(deref, Expr::Unary { op: UnOp::Deref, expr, .. }
                if matches!(expr.as_ref(), Expr::Ident { name, .. } if name == slot)));
        }
        assert!(matches!(right.as_ref(), Expr::Call { func, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "delta")));
        assert!(!has_indexes(&p));
    }
}

#[cfg(test)]
mod nested_owned_store_lowering_tests {
    use super::*;
    #[test]
    fn supported_owned_values_are_not_references_or_scalar_cells() {
        let span = Span::default();
        let named = |name: &str, args: Vec<Type>| Type::Named { name: name.into(), args, span };
        let string = named("String", vec![]);
        let int = named("Int", vec![]);
        assert!(owned_nested_value(&string));
        assert!(owned_nested_value(&named("Bytes", vec![])));
        assert!(owned_nested_value(&named("List", vec![string.clone()])));
        assert!(owned_nested_value(&named("Dict", vec![int.clone(), string.clone()])));
        assert!(!owned_nested_value(&int));
        assert!(!owned_nested_value(&Type::Ref { mutable: false, lifetime: None, inner: Box::new(string.clone()), span }));
        assert!(!owned_nested_value(&named("Opaque", vec![])));
    }
    #[test]
    fn nested_owned_store_keeps_root_and_keys_separate_from_last_operand() {
        let src = "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Dict[String, String]]()\n    replacement = d\"answer\"\n    d.server.name = replacement\n    42\n";
        let mut p = crate::parser::parse(src).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(&f.body.stmts[2], Stmt::Expr(Expr::Call { func, args, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "$dict_nested_put_owned")
                && args.len() == 4
                && matches!(&args[0], Expr::Unary { op: UnOp::RefMut, .. })
                && matches!(&args[3], Expr::Ident { name, .. } if name == "replacement")));
    }
}
