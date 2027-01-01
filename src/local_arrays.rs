// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Experimental local Int arrays. The representation does not leave this
//! lowering pass: source names can only be used as the base of [] or len().
//! Until the real aggregate ABI is enabled, reject every escaping use and
//! keep storage identities scoped to their lexical declaration blocks.
use std::collections::{HashMap, HashSet};
use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::span::Span;

pub(crate) const INIT: &str = "$array_local_init";
pub(crate) const GET: &str = "$array_local_get";
pub(crate) const SET: &str = "$array_local_set";
pub(crate) const AXIS: &str = "$array_local_axis";

// The frontend operation encodes the exact element type. IR uses the
// existing scalar word ABI, including Float's unmodified IEEE-754 bits.
pub(crate) fn decode_op(name: &str) -> Option<(&str, &'static str)> {
    let (base, elem) = if let Some(base) = name.strip_suffix("_float") {
        (base, "Float")
    } else if let Some(base) = name.strip_suffix("_bool") {
        (base, "Bool")
    } else if let Some(base) = name.strip_suffix("_symbol") {
        (base, "Symbol")
    } else {
        (name, "Int")
    };
    matches!(base, INIT | GET | SET).then_some((base, elem))
}

pub(crate) fn is_op(name: &str) -> bool { decode_op(name).is_some() }

fn typed_op(base: &str, elem: &str) -> String {
    match elem {
        "Int" => base.into(),
        "Float" => format!("{base}_float"),
        "Bool" => format!("{base}_bool"),
        "Symbol" => format!("{base}_symbol"),
        _ => unreachable!("unsupported scalar array element"),
    }
}

fn scalar_element(t: &Type) -> Option<&'static str> {
    match t {
        Type::Named { name, args, .. } if args.is_empty() => match name.as_str() {
            "Int" => Some("Int"), "Float" => Some("Float"),
            "Bool" => Some("Bool"), "Symbol" => Some("Symbol"), _ => None,
        },
        _ => None,
    }
}

#[derive(Clone)]
struct Binding {
    storage: String,
    len: i64, // total scalar words
    shape: Vec<i64>,
    elem: &'static str,
    frozen: bool,
}

#[derive(Clone)]
struct Loan {
    array: Binding,
    index: String,
    // Only a syntactic nonnegative literal in bounds proves disjointness.
    constant_index: Option<i64>,
    mutable: bool,
}

fn borrow_error(message: &str, span: Span) -> Vec<Diagnostic> {
    vec![Diagnostic::new(ErrorCode::EBorrow, message, span)]
}

fn constant_index(key: &Expr, len: i64) -> Option<i64> {
    match key {
        Expr::Int { value, .. } if *value >= 0 && *value < len => Some(*value),
        _ => None,
    }
}

fn indices_overlap(a: Option<i64>, b: Option<i64>) -> bool {
    !matches!((a, b), (Some(a), Some(b)) if a != b)
}

fn check_access(array: &Binding, loans: &HashMap<String, Loan>, write: bool, key: Option<i64>, at: Span) -> DiagResult<()> {
    if write && array.frozen {
        return Err(borrow_error("cannot modify or exclusively borrow a frozen Array", at));
    }
    if loans.values().any(|loan| loan.array.storage == array.storage
        && (write || loan.mutable) && indices_overlap(key, loan.constant_index)) {
        return Err(borrow_error("Array access conflicts with an active lexical element loan", at));
    }
    Ok(())
}

fn deref_loan(e: &Expr, loans: &HashMap<String, Loan>) -> Option<Loan> {
    if let Expr::Unary { op: UnOp::Deref, expr, .. } = e {
        if let Expr::Ident { name, .. } = expr.as_ref() {
            return loans.get(name).cloned();
        }
    }
    None
}

fn loan_read(loan: &Loan, span: Span) -> Expr {
    call(&typed_op(GET, loan.array.elem), vec![ident(&loan.array.storage, span), int(loan.array.len, span),
        ident(&loan.index, span)], span)
}

fn error(message: &str, span: Span) -> Vec<Diagnostic> {
    vec![Diagnostic::new(ErrorCode::EType, message, span)]
}

fn ident(name: &str, span: Span) -> Expr {
    Expr::Ident { name: name.into(), span }
}

fn int(value: i64, span: Span) -> Expr { Expr::Int { value, span } }

fn call(name: &str, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Call { func: Box::new(ident(name, span)), type_args: vec![], args, span }
}

fn int_type(span: Span) -> Type {
    Type::Named { name: "Int".into(), args: vec![], span }
}

fn binding(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<Binding> {
    if let Expr::Ident { name, .. } = e {
        arrays.get(name).cloned()
    } else {
        None
    }
}

fn index(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<(Binding, Expr, Span)> {
    let span = e.span();
    let mut keys = Vec::new();
    let mut cursor = e;
    while let Expr::Call { func, args, type_args, .. } = cursor {
        if !type_args.is_empty() || args.len() != 2
            || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::MAPPING_INDEX) {
            return None;
        }
        keys.push(args[1].clone());
        cursor = &args[0];
    }
    let b = binding(cursor, arrays)?;
    if keys.len() != b.shape.len() { return None; }
    keys.reverse();
    if keys.len() == 1 { return Some((b, keys.pop()?, span)); }
    // A literal in every dimension proves a flat slot; otherwise retain
    // individual runtime checks. Compute suffix strides from the shape,
    // not a final flat bounds check alone.
    let mut strides = vec![1i64; b.shape.len()];
    for i in (0..b.shape.len()-1).rev() {
        strides[i] = strides[i+1].checked_mul(b.shape[i+1])?;
    }
    let mut known = Some(0i64);
    for ((key, n), stride) in keys.iter().zip(&b.shape).zip(&strides) {
        known = known.and_then(|v| v.checked_add(constant_index(key, *n)?.checked_mul(*stride)?));
    }
    if let Some(flat) = known { return Some((b, int(flat, span), span)); }
    let mut offset = None;
    for ((key, n), stride) in keys.into_iter().zip(&b.shape).zip(strides) {
        let at = key.span();
        let checked = call(AXIS, vec![key, int(*n, at)], at);
        let term = if stride == 1 { checked } else {
            Expr::Binary { op: BinOp::Mul, left: Box::new(checked), right: Box::new(int(stride, at)), span: at }
        };
        offset = Some(match offset {
            None => term,
            Some(left) => Expr::Binary { op: BinOp::Add, left: Box::new(left), right: Box::new(term), span },
        });
    }
    Some((b, offset?, span))
}

/// Rectangular scalar array shape. Reject non-scalar leaves, symbolic
/// lengths and any invalid suffix layout, including an empty outer array.
fn scalar_shape(t: &Type) -> Option<(Vec<i64>, &'static str, i64)> {
    let mut shape = Vec::new();
    let mut cur = t;
    while let Type::Array(a) = cur {
        let FixedArrayLength::Literal(n) = &a.length else { return None; };
        shape.push(i64::try_from(*n).ok()?);
        cur = &a.element;
    }
    let elem = scalar_element(cur)?;
    let mut words = 1i64;
    for n in shape.iter().rev() {
        words = words.checked_mul(*n)?;
        if words > i64::MAX / 8 { return None; }
    }
    Some((shape, elem, words))
}

fn flatten_literal(e: Expr, shape: &[i64], out: &mut Vec<Expr>) -> DiagResult<()> {
    if shape.is_empty() {
        // A leaf must not be another sequence literal.
        if matches!(&e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL)) {
            return Err(error("Array literal has excess dimensions", e.span()));
        }
        out.push(e);
        return Ok(());
    }
    let at = e.span();
    let Expr::Call { func, args, type_args, .. } = e else {
        return Err(error("Array requires a rectangular sequence literal", at));
    };
    if !type_args.is_empty() || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL)
        || i64::try_from(args.len()).ok() != Some(shape[0]) {
        return Err(error("Array literal length mismatch in dimension", at));
    }
    for child in args { flatten_literal(child, &shape[1..], out)?; }
    Ok(())
}

fn rewrite_expr(e: &mut Expr, arrays: &HashMap<String, Binding>, names: &HashSet<String>, loans: &HashMap<String, Loan>) -> DiagResult<()> {
    if let Some(loan) = deref_loan(e, loans) {
        *e = loan_read(&loan, e.span());
        return Ok(());
    }
    if let Some((b, mut key, span)) = index(e, arrays) {
        check_access(&b, loans, false, constant_index(&key, b.len), span)?;
        rewrite_expr(&mut key, arrays, names, loans)?;
        *e = call(&typed_op(GET, b.elem), vec![ident(&b.storage, span), int(b.len, span), key], span);
        return Ok(());
    }
    let at = e.span();
    match e {
        Expr::Ident { name, .. } if loans.contains_key(name) => {
            Err(borrow_error("Array element loan can only be dereferenced within its lexical scope", at))
        }
        Expr::Ident { name, .. } if arrays.contains_key(name) => {
            Err(error("local Array cannot escape, be copied, borrowed or passed as a value", at))
        }
        Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. }
        | Expr::Unit { .. } | Expr::Ident { .. } => Ok(()),
        Expr::String { parts, .. } if parts.is_empty() => Ok(()),
        Expr::Binary { left, right, .. } => {
            rewrite_expr(left, arrays, names, loans)?;
            rewrite_expr(right, arrays, names, loans)
        }
        Expr::Unary { op: UnOp::Neg | UnOp::Not, expr, .. } => rewrite_expr(expr, arrays, names, loans),
        Expr::Call { func, type_args, args, .. } => {
            if let Expr::Field { base, field, .. } = func.as_ref() {
                if let Some(b) = binding(base, arrays) {
                    if field == "len" && args.is_empty() && type_args.is_empty() {
                        *e = int(b.shape[0], at);
                        return Ok(());
                    }
                    return Err(error("local Array currently supports only [] and len()", at));
                }
            }
            // Direct scalar calls only. Do not let a lambda, indirect
            // invocation, thread intrinsic or other syntax capture storage.
            if !matches!(func.as_ref(), Expr::Ident { name, .. }
                if (name == AXIS || !name.starts_with('$')) && !arrays.contains_key(name) && !loans.contains_key(name)
                && name != "thread_spawn" && name != "thread_join")
            {
                return Err(error("unsupported call in a local Array function", at));
            }
            for a in args { rewrite_expr(a, arrays, names, loans)?; }
            Ok(())
        }
        Expr::Block(b) => rewrite_block(b, arrays, names, loans),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            rewrite_expr(cond, arrays, names, loans)?;
            rewrite_block(then_block, arrays, names, loans)?;
            for arm in elsifs {
                rewrite_expr(&mut arm.cond, arrays, names, loans)?;
                rewrite_block(&mut arm.body, arrays, names, loans)?;
            }
            if let Some(b) = else_block { rewrite_block(b, arrays, names, loans)?; }
            Ok(())
        }
        _ => Err(error("unsupported expression in local Array function", at)),
    }
}

fn rewrite_function(f: &mut FnDef) -> DiagResult<()> {
    // Detect declarations even inside control flow, without using the
    // post-desugaring walker on raw for/parallel/inline-for statements.
    let tree = serde_json::to_value(&f.body)
        .map_err(|_| error("cannot inspect experimental Array body", f.span))?;
    if !residual_array(&tree) { return Ok(()); }
    if f.receiver.is_some() || !f.type_params.is_empty() || f.is_extern() {
        return Err(error("local Array construction currently requires a non-generic ordinary function", f.span));
    }
    let names: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
    rewrite_block(&mut f.body, &HashMap::new(), &names, &HashMap::new())
}

fn rewrite_block(block: &mut Block, outer_arrays: &HashMap<String, Binding>, outer_names: &HashSet<String>, outer_loans: &HashMap<String, Loan>) -> DiagResult<()> {
    // Each lexical block starts with the visible outer bindings. Only
    // scalar values can cross its boundary; newly declared arrays do not.
    let mut arrays = outer_arrays.clone();
    let mut names = outer_names.clone();
    let mut loans = outer_loans.clone();
    let mut lowered = Vec::new();
    for mut statement in std::mem::take(&mut block.stmts) {
        if let Stmt::Let { name, ty, init: Expr::Unary { op, expr, .. }, span, .. } = &statement {
            if matches!(op, UnOp::Ref | UnOp::RefMut) {
                if let Some((array, mut key, at)) = index(expr, &arrays) {
                    let mutable = matches!(op, UnOp::RefMut);
                    if names.contains(name) || loans.contains_key(name) {
                        return Err(borrow_error("Array loan requires a fresh local binding", *span));
                    }
                    if let Some(t) = ty {
                        if !matches!(t, Type::Ref { mutable: m, inner, .. } if *m == mutable && scalar_element(inner) == Some(array.elem)) {
                            return Err(error("Array loan annotation must match the element type and mutability", *span));
                        }
                    }
                    let proven_index = constant_index(&key, array.len);
                    check_access(&array, &loans, mutable, proven_index, at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans)?;
                    let hidden = format!("$array_loan_index_{}", span.start);
                    lowered.push(Stmt::Let { name: hidden.clone(), ty: Some(int_type(key.span())),
                        init: key, frozen: false, stack: false, span: *span });
                    let loan = Loan { array, index: hidden, constant_index: proven_index, mutable };
                    // Bounds failure belongs to acquisition, even if unused.
                    lowered.push(Stmt::Expr(loan_read(&loan, at)));
                    loans.insert(name.clone(), loan);
                    names.insert(name.clone());
                    continue;
                }
            }
        }
        let st = &mut statement;
        match st {
            Stmt::Let { name, ty: Some(Type::Array(a)), init, frozen, stack, span } => {
                if names.contains(name) {
                    return Err(error("local Array must have a fresh binding", *span));
                }
                let ty = Type::Array(a.clone());
                let Some((shape, elem, words)) = scalar_shape(&ty) else {
                    return Err(error("Array requires a concrete rectangular scalar layout", a.span));
                };
                let at = init.span();
                let mut values = Vec::new();
                flatten_literal(init.clone(), &shape, &mut values)?;
                for e in &mut values { rewrite_expr(e, &arrays, &names, &loans)?; }
                let original = name.clone();
                let storage = format!("$array_storage_{}", span.start);
                let mut operands = Vec::with_capacity(values.len() + 1);
                operands.push(int(words, a.span));
                operands.extend(values);
                *init = call(&typed_op(INIT, elem), operands, at);
                let b = Binding { storage: storage.clone(), len: words, shape, elem, frozen: *frozen };
                // The lowered Int is a compiler-only storage identity. All
                // source uses of the old name have been or will be rejected
                // or rewritten; no source name aliases the hidden handle.
                arrays.insert(original.clone(), b);
                names.insert(original);
                *name = storage;
                *stack = false;
                let s = *span;
                if let Stmt::Let { ty, .. } = st { *ty = Some(int_type(s)); }
            }
            Stmt::Let { name, init, span, .. } => {
                if arrays.contains_key(name) || loans.contains_key(name) {
                    return Err(error("cannot shadow a local Array", *span));
                }
                rewrite_expr(init, &arrays, &names, &loans)?;
                names.insert(name.clone());
            }
            Stmt::Assign { target, value, span } => {
                // RHS precedes the index, including if either reads this array.
                rewrite_expr(value, &arrays, &names, &loans)?;
                if let Some(loan) = deref_loan(target, &loans) {
                    if !loan.mutable {
                        return Err(borrow_error("cannot write through a shared Array element loan", target.span()));
                    }
                    let at = target.span();
                    *st = Stmt::Expr(call(&typed_op(SET, loan.array.elem), vec![value.clone(), ident(&loan.array.storage, at),
                        int(loan.array.len, at), ident(&loan.index, at)], *span));
                } else if let Some((b, mut key, at)) = index(target, &arrays) {
                    check_access(&b, &loans, true, constant_index(&key, b.len), at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans)?;
                    *st = Stmt::Expr(call(&typed_op(SET, b.elem), vec![value.clone(), ident(&b.storage, at), int(b.len, at), key], *span));
                } else if let Expr::Ident { name, .. } = target {
                    if arrays.contains_key(name) || loans.contains_key(name) {
                        return Err(error("cannot replace or alias a whole local Array", *span));
                    }
                    names.insert(name.clone());
                } else {
                    return Err(error("only scalar local or Array subscript assignments are enabled", *span));
                }
            }
            Stmt::Expr(e) => rewrite_expr(e, &arrays, &names, &loans)?,
            Stmt::Return { value, .. } => {
                if let Some(v) = value { rewrite_expr(v, &arrays, &names, &loans)?; }
            }
            Stmt::While { cond, body, .. } => {
                rewrite_expr(cond, &arrays, &names, &loans)?;
                rewrite_block(body, &arrays, &names, &loans)?;
            }
            Stmt::Break { .. } => {}
            _ => return Err(error("unsupported statement in local Array function", block.span)),
        }
        lowered.push(statement);
    }
    if let Some(e) = block.tail.as_mut() { rewrite_expr(e, &arrays, &names, &loans)?; }
    block.stmts = lowered;
    Ok(())
}

// The opt-in AST can represent Array anywhere. Reject residual Array nodes
// rather than passing unimplemented signatures, fields or nested declarations
// to the ordinary compiler. Match only the externally tagged AST payload.
fn residual_array(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(o) => {
            o.get("Array").is_some_and(|a| a.get("element").is_some() && a.get("length").is_some() && a.get("span").is_some())
                || o.values().any(residual_array)
        }
        serde_json::Value::Array(a) => a.iter().any(residual_array),
        _ => false,
    }
}

pub(crate) fn lower(p: &mut Program) -> DiagResult<()> {
    for item in &mut p.items {
        if let Item::Fn(f) = item { rewrite_function(f)?; }
    }
    let value = serde_json::to_value(&*p)
        .map_err(|_| error("cannot inspect experimental Array AST", Span::default()))?;
    if residual_array(&value) {
        return Err(error("Array type is not enabled outside a local scalar literal declaration", Span::default()));
    }
    Ok(())
}

/// Parse and validate the experimental local-array cut, then produce ordinary
/// compiler AST with non-source-spellable internal operations.
pub fn parse_local_int_array_program(source: &str) -> DiagResult<Program> {
    let mut p = crate::parser::parse_with_array_types(source, &[]).map_err(|d| vec![d])?;
    crate::names::check(&p)?;
    lower(&mut p)?;
    Ok(p)
}

#[cfg(test)]
mod disjoint_index_tests {
    use super::*;
    #[test]
    fn only_different_known_indices_are_disjoint() {
        assert!(!indices_overlap(Some(0), Some(1)));
        assert!(indices_overlap(Some(0), Some(0)));
        assert!(indices_overlap(None, Some(1)));
        assert!(indices_overlap(Some(1), None));
        assert!(indices_overlap(None, None));
    }
}
