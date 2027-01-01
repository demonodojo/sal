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

pub(crate) fn is_op(name: &str) -> bool {
    matches!(name, INIT | GET | SET)
}

#[derive(Clone)]
struct Binding {
    storage: String,
    len: i64,
    frozen: bool,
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

fn is_int(t: &Type) -> bool {
    matches!(t, Type::Named { name, args, .. } if name == "Int" && args.is_empty())
}

fn binding(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<Binding> {
    if let Expr::Ident { name, .. } = e {
        arrays.get(name).cloned()
    } else {
        None
    }
}

fn index(e: &Expr, arrays: &HashMap<String, Binding>) -> Option<(Binding, Expr, Span)> {
    let Expr::Call { func, args, type_args, span } = e else { return None };
    if !type_args.is_empty() || args.len() != 2
        || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::MAPPING_INDEX) {
        return None;
    }
    Some((binding(&args[0], arrays)?, args[1].clone(), *span))
}

fn rewrite_expr(e: &mut Expr, arrays: &HashMap<String, Binding>, names: &HashSet<String>) -> DiagResult<()> {
    if let Some((b, mut key, span)) = index(e, arrays) {
        rewrite_expr(&mut key, arrays, names)?;
        *e = call(GET, vec![ident(&b.storage, span), int(b.len, span), key], span);
        return Ok(());
    }
    let at = e.span();
    match e {
        Expr::Ident { name, .. } if arrays.contains_key(name) => {
            Err(error("local Array cannot escape, be copied, borrowed or passed as a value", at))
        }
        Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. }
        | Expr::Unit { .. } | Expr::Ident { .. } => Ok(()),
        Expr::String { parts, .. } if parts.is_empty() => Ok(()),
        Expr::Binary { left, right, .. } => {
            rewrite_expr(left, arrays, names)?;
            rewrite_expr(right, arrays, names)
        }
        Expr::Unary { op: UnOp::Neg | UnOp::Not, expr, .. } => rewrite_expr(expr, arrays, names),
        Expr::Call { func, type_args, args, .. } => {
            if let Expr::Field { base, field, .. } = func.as_ref() {
                if let Some(b) = binding(base, arrays) {
                    if field == "len" && args.is_empty() && type_args.is_empty() {
                        *e = int(b.len, at);
                        return Ok(());
                    }
                    return Err(error("local Array currently supports only [] and len()", at));
                }
            }
            // Direct scalar calls only. Do not let a lambda, indirect
            // invocation, thread intrinsic or other syntax capture storage.
            if !matches!(func.as_ref(), Expr::Ident { name, .. }
                if !name.starts_with('$') && !arrays.contains_key(name)
                && name != "thread_spawn" && name != "thread_join")
            {
                return Err(error("unsupported call in a local Array function", at));
            }
            for a in args { rewrite_expr(a, arrays, names)?; }
            Ok(())
        }
        Expr::Block(b) => rewrite_block(b, arrays, names),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            rewrite_expr(cond, arrays, names)?;
            rewrite_block(then_block, arrays, names)?;
            for arm in elsifs {
                rewrite_expr(&mut arm.cond, arrays, names)?;
                rewrite_block(&mut arm.body, arrays, names)?;
            }
            if let Some(b) = else_block { rewrite_block(b, arrays, names)?; }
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
    rewrite_block(&mut f.body, &HashMap::new(), &names)
}

fn rewrite_block(block: &mut Block, outer_arrays: &HashMap<String, Binding>, outer_names: &HashSet<String>) -> DiagResult<()> {
    // Each lexical block starts with the visible outer bindings. Only
    // scalar values can cross its boundary; newly declared arrays do not.
    let mut arrays = outer_arrays.clone();
    let mut names = outer_names.clone();
    for st in &mut block.stmts {
        match st {
            Stmt::Let { name, ty: Some(Type::Array(a)), init, frozen, stack, span } => {
                if names.contains(name) {
                    return Err(error("local Array must have a fresh binding", *span));
                }
                let FixedArrayLength::Literal(n) = a.length else {
                    return Err(error("local Array requires a concrete length", a.span));
                };
                if !is_int(&a.element) {
                    return Err(error("only local Array[Int,N] storage is enabled", a.span));
                }
                if crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_none() {
                    return Err(error("Array layout exceeds target object size", a.span));
                }
                let at = init.span();
                let Expr::Call { func, args, type_args, .. } = init else {
                    return Err(error("local Array requires a sequence literal initializer", at));
                };
                if !type_args.is_empty() || !matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::parser::SEQUENCE_LITERAL) {
                    return Err(error("local Array requires a sequence literal initializer", at));
                }
                if u64::try_from(args.len()).ok() != Some(n) {
                    return Err(error("Array literal length mismatch", at));
                }
                let mut values = std::mem::take(args);
                for e in &mut values { rewrite_expr(e, &arrays, &names)?; }
                let original = name.clone();
                let storage = format!("$array_storage_{}", span.start);
                let mut operands = Vec::with_capacity(values.len() + 1);
                operands.push(int(n as i64, a.span));
                operands.extend(values);
                *init = call(INIT, operands, at);
                let b = Binding { storage: storage.clone(), len: n as i64, frozen: *frozen };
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
                if arrays.contains_key(name) {
                    return Err(error("cannot shadow a local Array", *span));
                }
                rewrite_expr(init, &arrays, &names)?;
                names.insert(name.clone());
            }
            Stmt::Assign { target, value, span } => {
                // RHS precedes the index, including if either reads this array.
                rewrite_expr(value, &arrays, &names)?;
                if let Some((b, mut key, at)) = index(target, &arrays) {
                    if b.frozen {
                        return Err(vec![Diagnostic::new(ErrorCode::EBorrow, "cannot modify a frozen Array", at)]);
                    }
                    rewrite_expr(&mut key, &arrays, &names)?;
                    *st = Stmt::Expr(call(SET, vec![value.clone(), ident(&b.storage, at), int(b.len, at), key], *span));
                } else if let Expr::Ident { name, .. } = target {
                    if arrays.contains_key(name) {
                        return Err(error("cannot replace or alias a whole local Array", *span));
                    }
                    names.insert(name.clone());
                } else {
                    return Err(error("only scalar local or Array subscript assignments are enabled", *span));
                }
            }
            Stmt::Expr(e) => rewrite_expr(e, &arrays, &names)?,
            Stmt::Return { value, .. } => {
                if let Some(v) = value { rewrite_expr(v, &arrays, &names)?; }
            }
            Stmt::While { cond, body, .. } => {
                rewrite_expr(cond, &arrays, &names)?;
                rewrite_block(body, &arrays, &names)?;
            }
            Stmt::Break { .. } => {}
            _ => return Err(error("unsupported statement in local Array function", block.span)),
        }
    }
    if let Some(e) = block.tail.as_mut() { rewrite_expr(e, &arrays, &names)?; }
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
        return Err(error("Array type is not enabled outside a local Int literal declaration", Span::default()));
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
