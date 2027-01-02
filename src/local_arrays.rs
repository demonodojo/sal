// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Experimental local Int arrays. The representation does not leave this
//! lowering pass: source names can only be used as the base of [] or len().
//! Until the real aggregate ABI is enabled, reject every escaping use and
//! keep storage identities scoped to their lexical declaration blocks.
use std::collections::{HashMap, HashSet};
use crate::ast::*;
use crate::layout::{WordAggregateLayout, WordAggregateKind, word_aggregate_layout, owned_word_aggregate_layout};
use std::rc::Rc;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::span::Span;

pub(crate) const INIT: &str = "$array_local_init";
pub(crate) const GET: &str = "$array_local_get";
pub(crate) const SET: &str = "$array_local_set";
pub(crate) const AXIS: &str = "$array_local_axis";
pub(crate) const MIXED_INIT: &str = "$array_local_init_mixed";

// Immediate tags on mixed initialization are checked before lowering.
// They are not stored in the array or evaluated at runtime.
pub(crate) fn word_tag_type(tag: i64) -> Option<&'static str> {
    match tag { 0 => Some("Int"), 1 => Some("Float"), 2 => Some("Bool"), 3 => Some("Symbol"), _ => None }
}
fn word_tag(elem: &str) -> i64 {
    match elem { "Int" => 0, "Float" => 1, "Bool" => 2, "Symbol" => 3, _ => unreachable!("scalar layout") }
}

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
    layout: Rc<WordAggregateLayout>,
    // For a projected scalar this is the exact type of that slot.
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

enum AccessStep {
    Index(Expr),
    Field(String),
}

fn root_length(b: &Binding) -> i64 {
    match &b.layout.kind {
        WordAggregateKind::Array { len, .. } => *len as i64,
        _ => unreachable!("local array root"),
    }
}

fn leaf_type(name: &str) -> Option<&'static str> {
    match name {
        "Int" => Some("Int"), "Float" => Some("Float"),
        "Bool" => Some("Bool"), "Symbol" => Some("Symbol"), _ => None,
    }
}

fn uniform_scalar(layout: &WordAggregateLayout) -> Option<&'static str> {
    match &layout.kind {
        WordAggregateKind::Scalar(name) => leaf_type(name),
        WordAggregateKind::Array { element, .. } => uniform_scalar(element),
        // Preserve the per-field types of a struct even when all happen
        // to be identical. Mixed initialization checks each leaf.
        WordAggregateKind::Struct { .. } => None,
    }
}

fn add_offset(left: Option<Expr>, right: Expr, span: Span) -> Expr {
    match left {
        None => right,
        Some(left) => Expr::Binary { op: BinOp::Add, left: Box::new(left), right: Box::new(right), span },
    }
}

// Walk the actual layout, including field offsets and checked axes. Only
// a full projection to a scalar is permitted; an aggregate never escapes.
fn index(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<(Binding, Expr, Span)> {
    let span = e.span();
    let mut steps = Vec::new();
    let mut cursor = e;
    loop {
        match cursor {
            Expr::Call { func, args, type_args, .. } if type_args.is_empty() && args.len() == 2
                && matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::MAPPING_INDEX) => {
                    steps.push(AccessStep::Index(args[1].clone()));
                    cursor = &args[0];
                }
            Expr::Field { base, field, .. } => {
                steps.push(AccessStep::Field(field.clone()));
                cursor = base;
            }
            _ => break,
        }
    }
    let mut b = binding(cursor, arrays)?;
    if steps.is_empty() { return None; }
    steps.reverse();
    let mut layout = b.layout.as_ref();
    // Preserve the original scalar rank-one path and final bounds check.
    if steps.len() == 1 {
        if let (AccessStep::Index(key), WordAggregateKind::Array { element, .. }) = (&steps[0], &layout.kind) {
            if let WordAggregateKind::Scalar(name) = &element.kind {
                b.elem = leaf_type(name)?;
                return Some((b, key.clone(), span));
            }
        }
    }
    let mut offset = None;
    let mut known = Some(0i64);
    for step in steps {
        match (step, &layout.kind) {
            (AccessStep::Index(key), WordAggregateKind::Array { len, element }) => {
                let n = *len as i64;
                let stride = element.words as i64;
                let literal = constant_index(&key, n);
                known = known.and_then(|v| v.checked_add(literal?.checked_mul(stride)?));
                let at = key.span();
                let checked = call(AXIS, vec![key, int(n, at)], at);
                let term = if stride == 1 { checked } else {
                    Expr::Binary { op: BinOp::Mul, left: Box::new(checked), right: Box::new(int(stride, at)), span: at }
                };
                offset = Some(add_offset(offset, term, span));
                layout = element;
            }
            (AccessStep::Field(name), WordAggregateKind::Struct { fields, .. }) => {
                let field = fields.iter().find(|f| f.name == name)?;
                let word = field.offset_words as i64;
                known = known.and_then(|v| v.checked_add(word));
                if word != 0 { offset = Some(add_offset(offset, int(word, span), span)); }
                layout = &field.layout;
            }
            _ => return None,
        }
    }
    let WordAggregateKind::Scalar(name) = &layout.kind else { return None; };
    b.elem = leaf_type(name)?;
    let key = if let Some(flat) = known { int(flat, span) } else { offset? };
    Some((b, key, span))
}

// A direct projection for a fully constructed String array.
// Only explicit owner binding and replacement may use it, never scalar GET/loans.
fn owned_index(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<(Binding, Expr, Span)> {
    let Expr::Call { func, args, type_args, span } = e else { return None };
    if !type_args.is_empty() || args.len() != 2
        || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::MAPPING_INDEX) {
        return None;
    }
    let b = binding(&args[0], arrays)?;
    if b.elem != "String" { return None; }
    Some((b, args[1].clone(), *span))
}

fn flatten_literal(e: Expr, layout: &WordAggregateLayout, names: &HashSet<String>, out: &mut Vec<(&'static str, Expr)>) -> DiagResult<()> {
    match &layout.kind {
        WordAggregateKind::Scalar(name) => {
            if matches!(&e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL)) {
                return Err(error("Array literal has excess dimensions", e.span()));
            }
            let elem = leaf_type(name).ok_or_else(|| error("unsupported scalar field", e.span()))?;
            out.push((elem, e));
        }
        WordAggregateKind::Array { len, element } => {
            let at = e.span();
            let Expr::Call { func, args, type_args, .. } = e else {
                return Err(error("Array requires a rectangular sequence literal", at));
            };
            if !type_args.is_empty() || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL)
                || u64::try_from(args.len()).ok() != Some(*len) {
                return Err(error("Array literal length mismatch in dimension", at));
            }
            for child in args { flatten_literal(child, element, names, out)?; }
        }
        WordAggregateKind::Struct { name, fields } => {
            let at = e.span();
            let Expr::Call { func, args, type_args, .. } = e else {
                return Err(error("Array struct element requires a direct positional constructor", at));
            };
            if names.contains(name) || !type_args.is_empty() || !matches!(func.as_ref(), Expr::Ident { name: actual, .. } if actual == name)
                || args.len() != fields.len() {
                return Err(error("Array struct constructor must match the declared type and fields", at));
            }
            for (child, field) in args.into_iter().zip(fields) {
                flatten_literal(child, &field.layout, names, out)?;
            }
        }
    }
    Ok(())
}

fn rewrite_expr(e: &mut Expr, arrays: &HashMap<String, Binding>, names: &HashSet<String>, loans: &HashMap<String, Loan>, defs: &HashMap<String, StructDef>) -> DiagResult<()> {
    if let Some(loan) = deref_loan(e, loans) {
        *e = loan_read(&loan, e.span());
        return Ok(());
    }
    if let Some((b, mut key, span)) = index(e, arrays) {
        check_access(&b, loans, false, constant_index(&key, b.len), span)?;
        rewrite_expr(&mut key, arrays, names, loans, defs)?;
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
            rewrite_expr(left, arrays, names, loans, defs)?;
            rewrite_expr(right, arrays, names, loans, defs)
        }
        // Ordinary dereferences are checked by inference and the common
        // borrow checker, including the prohibition on moving non-Copy
        // values out through a reference. No direct Array projection here.
        Expr::Unary { op: UnOp::Deref, expr, .. }
            if matches!(expr.as_ref(), Expr::Ident { name, .. } if names.contains(name) && !arrays.contains_key(name)) =>
                rewrite_expr(expr, arrays, names, loans, defs),
        Expr::Unary { op: UnOp::Neg | UnOp::Not, expr, .. } => rewrite_expr(expr, arrays, names, loans, defs),
        Expr::Call { func, type_args, args, .. } => {
            if let Expr::Field { base, field, .. } = func.as_ref() {
                if let Some(b) = binding(base, arrays) {
                    if field == "len" && args.is_empty() && type_args.is_empty() {
                        *e = int(root_length(&b), at);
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
            for a in args { rewrite_expr(a, arrays, names, loans, defs)?; }
            Ok(())
        }
        Expr::Try { expr, on_err, .. } if on_err.is_empty() => rewrite_expr(expr, arrays, names, loans, defs),
        Expr::Block(b) => rewrite_block(b, arrays, names, loans, defs),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            rewrite_expr(cond, arrays, names, loans, defs)?;
            rewrite_block(then_block, arrays, names, loans, defs)?;
            for arm in elsifs {
                rewrite_expr(&mut arm.cond, arrays, names, loans, defs)?;
                rewrite_block(&mut arm.body, arrays, names, loans, defs)?;
            }
            if let Some(b) = else_block { rewrite_block(b, arrays, names, loans, defs)?; }
            Ok(())
        }
        _ => Err(error("unsupported expression in local Array function", at)),
    }
}

fn rewrite_function(f: &mut FnDef, defs: &HashMap<String, StructDef>) -> DiagResult<()> {
    // Detect declarations even inside control flow, without using the
    // post-desugaring walker on raw for/parallel/inline-for statements.
    let tree = serde_json::to_value(&f.body)
        .map_err(|_| error("cannot inspect experimental Array body", f.span))?;
    if !residual_array(&tree) { return Ok(()); }
    if f.receiver.is_some() || !f.type_params.is_empty() || f.is_extern() {
        return Err(error("local Array construction currently requires a non-generic ordinary function", f.span));
    }
    let names: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
    rewrite_block(&mut f.body, &HashMap::new(), &names, &HashMap::new(), defs)
}

// The dense String cut exposes length and write-only replacement.
// Reads and loans remain rejected by the scalar projection walker, and
// whole-array uses cannot escape. Each append is its own statement, so a failed try evaluating a
// later owner observes exactly the prefix stored by earlier statements.
fn lower_owned_literal(init: &Expr, storage: &str, len: i64, span: Span,
    arrays: &HashMap<String, Binding>, names: &HashSet<String>, loans: &HashMap<String, Loan>,
    defs: &HashMap<String, StructDef>, out: &mut Vec<Stmt>) -> DiagResult<()> {
    let Expr::Call { func, args, type_args, .. } = init else {
        return Err(error("owned Array requires a sequence literal", init.span()));
    };
    if !type_args.is_empty() || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL)
        || u64::try_from(args.len()).ok() != Some(len as u64) {
        return Err(error("owned Array literal length mismatch", init.span()));
    }
    let prefix = crate::ir::owned_array_prefix_name(storage);
    let at = Span { end: span.start, ..span };
    out.push(Stmt::Let { name: prefix.clone(), ty: Some(int_type(at)), init: int(0, at),
        frozen: false, stack: false, span: at });
    out.push(Stmt::Let { name: storage.into(), ty: Some(int_type(span)),
        init: call(crate::ir::ARRAY_STRING_RESERVE, vec![int(len, span)], span),
        frozen: true, stack: false, span });
    for value in args {
        let mut value = value.clone();
        rewrite_expr(&mut value, arrays, names, loans, defs)?;
        let sp = value.span();
        let at = Span { start: sp.end, ..sp };
        out.push(Stmt::Assign { target: ident(&prefix, at), value: call(crate::ir::ARRAY_STRING_APPEND,
            vec![ident(storage, at), int(len, at), ident(&prefix, at), value], at), span: at });
    }
    Ok(())
}

fn rewrite_block(block: &mut Block, outer_arrays: &HashMap<String, Binding>, outer_names: &HashSet<String>, outer_loans: &HashMap<String, Loan>, defs: &HashMap<String, StructDef>) -> DiagResult<()> {
    // Each lexical block starts with the visible outer bindings. Only
    // scalar values can cross its boundary; newly declared arrays do not.
    let mut arrays = outer_arrays.clone();
    let mut names = outer_names.clone();
    let mut loans = outer_loans.clone();
    let mut lowered = Vec::new();
    for mut statement in std::mem::take(&mut block.stmts) {
        if let Stmt::Let { name, ty, init: Expr::Unary { op, expr, .. }, span, .. } = &statement {
            if matches!(op, UnOp::Ref | UnOp::RefMut) {
                if let Some((array, mut key, at)) = owned_index(expr, &arrays) {
                    let mutable = matches!(op, UnOp::RefMut);
                    if names.contains(name) || loans.contains_key(name) {
                        return Err(borrow_error("Array loan requires a fresh local binding", *span));
                    }
                    if ty.as_ref().is_some_and(|t| !matches!(t, Type::Ref { mutable: m, inner, .. }
                        if *m == mutable && matches!(inner.as_ref(), Type::Named { name, args, .. }
                            if name == "String" && args.is_empty()))) {
                        return Err(error("String Array loan annotation must match String and mutability", *span));
                    }
                    check_access(&array, &loans, mutable, constant_index(&key, array.len), at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans, defs)?;
                    let prefix = crate::ir::owned_array_prefix_name(&array.storage);
                    let operand_at = Span { end: at.start, ..at };
                    // This is an ordinary reference binding, not a local
                    // lexical capability in the scalar loan table.
                    let mut lowered_stmt = statement.clone();
                    if let Stmt::Let { init, .. } = &mut lowered_stmt {
                        let ref_span = init.span();
                        let operation = if mutable { crate::ir::ARRAY_STRING_AT_MUT } else { crate::ir::ARRAY_STRING_AT };
                        *init = call(operation, vec![
                            ident(&array.storage, operand_at), int(array.len, operand_at),
                            ident(&prefix, operand_at), key,
                        ], ref_span);
                    }
                    names.insert(name.clone());
                    lowered.push(lowered_stmt);
                    continue;
                }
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
                    rewrite_expr(&mut key, &arrays, &names, &loans, defs)?;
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
                if matches!(a.element.as_ref(), Type::Named { name, args, .. } if name == "String" && args.is_empty()) {
                    let Some(layout) = owned_word_aggregate_layout(&ty, defs, i64::MAX as u64) else {
                        return Err(error("invalid owned Array layout", a.span));
                    };
                    let original = name.clone();
                    let storage = format!("$array_storage_{}", span.start);
                    let words = layout.words as i64;
                    lower_owned_literal(init, &storage, words, *span, &arrays, &names, &loans, defs, &mut lowered)?;
                    arrays.insert(original.clone(), Binding { storage, len: words, layout: Rc::new(layout),
                        elem: "String", frozen: *frozen });
                    names.insert(original);
                    continue;
                }
                let Some(layout) = word_aggregate_layout(&ty, defs, i64::MAX as u64) else {
                    return Err(error("Array requires a concrete scalar-only inline aggregate layout", a.span));
                };
                let words = layout.words as i64;
                let uniform = uniform_scalar(&layout);
                let at = init.span();
                let mut values = Vec::new();
                flatten_literal(init.clone(), &layout, &names, &mut values)?;
                for (_, e) in &mut values { rewrite_expr(e, &arrays, &names, &loans, defs)?; }
                let original = name.clone();
                let storage = format!("$array_storage_{}", span.start);
                let mut operands = vec![int(words, a.span)];
                if let Some(elem) = uniform {
                    operands.extend(values.into_iter().map(|(_, e)| e));
                    *init = call(&typed_op(INIT, elem), operands, at);
                } else {
                    for (elem, value) in values {
                        operands.push(int(word_tag(elem), value.span()));
                        operands.push(value);
                    }
                    *init = call(MIXED_INIT, operands, at);
                }
                let b = Binding { storage: storage.clone(), len: words, layout: Rc::new(layout),
                    elem: uniform.unwrap_or("Int"), frozen: *frozen };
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
            Stmt::Let { name, ty, init, span, .. } => {
                if arrays.contains_key(name) || loans.contains_key(name) {
                    return Err(error("cannot shadow a local Array", *span));
                }
                if let Some((b, mut key, at)) = owned_index(init, &arrays) {
                    // Only a fresh explicit owner binding is enabled. In
                    // particular do not silently turn a borrowed use in an
                    // arbitrary expression into a destructive move.
                    if names.contains(name) {
                        return Err(error("String Array take requires a fresh let binding", *span));
                    }
                    if ty.as_ref().is_some_and(|t| !matches!(t, Type::Named { name, args, .. }
                        if name == "String" && args.is_empty())) {
                        return Err(error("String Array take requires an owned String binding", *span));
                    }
                    check_access(&b, &loans, true, constant_index(&key, b.len), at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans, defs)?;
                    let prefix = crate::ir::owned_array_prefix_name(&b.storage);
                    // The operands before key are scalar reads. The take
                    // happens only after key evaluation succeeds.
                    *init = call(crate::ir::ARRAY_STRING_TAKE, vec![
                        ident(&b.storage, at), int(b.len, at), ident(&prefix, at), key,
                    ], at);
                } else {
                    rewrite_expr(init, &arrays, &names, &loans, defs)?;
                }
                names.insert(name.clone());
            }
            Stmt::Assign { target, value, span } => {
                // RHS precedes the index, including if either reads this array.
                rewrite_expr(value, &arrays, &names, &loans, defs)?;
                if let Some((b, mut key, at)) = owned_index(target, &arrays) {
                    check_access(&b, &loans, true, constant_index(&key, b.len), at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans, defs)?;
                    // Evaluate the RHS into a real owned local before evaluating
                    // the index. A failing try in the index releases that local
                    // and the unchanged array via the common drop elaborator.
                    // Neither operand is duplicated; the final call moves only
                    // the RHS local and leaves the initialized prefix unchanged.
                    let owner = format!("$array_replace_owner_{}", span.start);
                    let index = format!("$array_replace_index_{}", span.start);
                    let rhs_at = Span { end: value.span().start, ..value.span() };
                    let key_at = Span { end: key.span().start, ..key.span() };
                    lowered.push(Stmt::Let { name: owner.clone(), ty: None, init: value.clone(),
                        frozen: true, stack: false, span: rhs_at });
                    // Preserve literal index evidence for move-flow. A
                    // dynamic index still runs exactly once after the RHS.
                    let index_arg = if matches!(&key, Expr::Int { .. }) {
                        key
                    } else {
                        lowered.push(Stmt::Let { name: index.clone(), ty: None, init: key,
                            frozen: true, stack: false, span: key_at });
                        ident(&index, key_at)
                    };
                    let use_at = Span { start: span.end, ..*span };
                    *st = Stmt::Expr(call(crate::ir::ARRAY_STRING_REPLACE, vec![
                        ident(&b.storage, at), int(b.len, at), index_arg, ident(&owner, use_at),
                    ], *span));
                } else if let Some(loan) = deref_loan(target, &loans) {
                    if !loan.mutable {
                        return Err(borrow_error("cannot write through a shared Array element loan", target.span()));
                    }
                    let at = target.span();
                    *st = Stmt::Expr(call(&typed_op(SET, loan.array.elem), vec![value.clone(), ident(&loan.array.storage, at),
                        int(loan.array.len, at), ident(&loan.index, at)], *span));
                } else if let Some((b, mut key, at)) = index(target, &arrays) {
                    check_access(&b, &loans, true, constant_index(&key, b.len), at)?;
                    rewrite_expr(&mut key, &arrays, &names, &loans, defs)?;
                    *st = Stmt::Expr(call(&typed_op(SET, b.elem), vec![value.clone(), ident(&b.storage, at), int(b.len, at), key], *span));
                } else if matches!(target, Expr::Unary { op: UnOp::Deref, expr, .. }
                    if matches!(expr.as_ref(), Expr::Ident { name, .. } if names.contains(name) && !arrays.contains_key(name) && !loans.contains_key(name))) {
                    // Preserve the ordinary cell assignment. Common type
                    // and loan checks enforce &mut, RHS transfer and NLL;
                    // IR drops the old String before writing the new word.
                } else if let Expr::Ident { name, .. } = target {
                    if arrays.contains_key(name) || loans.contains_key(name) {
                        return Err(error("cannot replace or alias a whole local Array", *span));
                    }
                    names.insert(name.clone());
                } else {
                    return Err(error("only scalar local or Array subscript assignments are enabled", *span));
                }
            }
            Stmt::Expr(e) => rewrite_expr(e, &arrays, &names, &loans, defs)?,
            Stmt::Return { value, .. } => {
                if let Some(v) = value { rewrite_expr(v, &arrays, &names, &loans, defs)?; }
            }
            Stmt::While { cond, body, .. } => {
                rewrite_expr(cond, &arrays, &names, &loans, defs)?;
                rewrite_block(body, &arrays, &names, &loans, defs)?;
            }
            Stmt::Break { .. } => {}
            _ => return Err(error("unsupported statement in local Array function", block.span)),
        }
        lowered.push(statement);
    }
    if let Some(e) = block.tail.as_mut() { rewrite_expr(e, &arrays, &names, &loans, defs)?; }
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
    let defs = crate::layout::collect_struct_defs(p);
    for item in &mut p.items {
        if let Item::Fn(f) = item { rewrite_function(f, &defs)?; }
    }
    let value = serde_json::to_value(&*p)
        .map_err(|_| error("cannot inspect experimental Array AST", Span::default()))?;
    if residual_array(&value) {
        return Err(error("Array type is not enabled outside a local inline literal declaration", Span::default()));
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
