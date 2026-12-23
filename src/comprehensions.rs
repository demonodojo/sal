//! Dictionary comprehensions (SPEC «Diccionarios: literales, índices y operadores»,
//! comprensiones; subplan python-dictionaries P7).
//!
//! The parser leaves `{key: value for x in it if c}` as a `$mapping_comprehension` marker whose
//! third argument is a block with the clauses as nested `for` / `if` and an empty innermost body.
//! `expand` runs first in `desugar_for`, so the loops it writes are ordinary `for` statements:
//!
//! ```text
//! d = {[k]: v for x in it if c}        let $comp_S = $comprehension_empty()
//!                               ==>    for x in it
//!                                          if c
//!                                              $comprehension_put($comp_S, k, v)
//!                                      d = $comp_S
//! ```
//!
//! The map gets the declared type of a `let` (or the return type of the function for a `return`
//! or the tail of its body); otherwise the preliminary inference of `mapping_literals::lower`
//! takes `K` and `V` from the first `$comprehension_put`, as a literal takes them from its first
//! entry, and lowers both markers to `dict_new` / `dict_put` or the `MappingBuilder` calls.
//! A comprehension anywhere else is `E_TYPE`, like a literal.
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::parser::{MAPPING_COMPREHENSION, MAPPING_LITERAL};
use crate::span::Span;

pub(crate) const COMP_EMPTY: &str = "$comprehension_empty";
pub(crate) const COMP_PUT: &str = "$comprehension_put";

/// Adds `delta` to the offsets of every span in `x`; `line` and `col` stay.
pub(crate) fn shift_node<T: Serialize + DeserializeOwned>(x: &mut T, delta: i64) {
    fn go(v: &mut serde_json::Value, d: i64) {
        match v {
            serde_json::Value::Object(o) => {
                let is_span = o.len() == 4
                    && ["start", "end", "line", "col"].iter().all(|k| o.contains_key(*k));
                if is_span {
                    for k in ["start", "end"] {
                        if let Some(x) = o.get(k).and_then(|x| x.as_i64()) {
                            o.insert(k.into(), serde_json::Value::from((x + d).max(0)));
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
    if delta == 0 {
        return;
    }
    let Ok(mut v) = serde_json::to_value(&*x) else { return };
    go(&mut v, delta);
    if let Ok(y) = serde_json::from_value(v) {
        *x = y;
    }
}

pub(crate) fn is_comprehension(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_COMPREHENSION))
}

fn is_literal(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_LITERAL))
}

/// True when some body of `prog` still holds a comprehension.
pub fn has_comprehensions(prog: &Program) -> bool {
    // The marker as a callee (`"name":"$mapping_comprehension"`), not a String that spells it.
    let needle = format!("\"name\":\"{MAPPING_COMPREHENSION}\"");
    serde_json::to_string(prog).map(|s| s.contains(&needle)).unwrap_or(false)
}

fn ident(name: &str, span: Span) -> Expr {
    Expr::Ident { name: name.to_string(), span }
}

fn call(name: &str, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Call { func: Box::new(ident(name, span)), type_args: Vec::new(), args, span }
}

fn point(span: Span, at: u32) -> Span {
    Span { start: at, end: at, ..span }
}

/// Rewrites every comprehension of `prog` to statements (see the module comment).
pub fn expand(prog: &mut Program) -> DiagResult<()> {
    if !has_comprehensions(prog) {
        return Ok(());
    }
    let mut errs = Vec::new();
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                let ret = f.ret.clone();
                block(&mut f.body, Some(&ret), &mut errs);
            }
            Item::Protocol(p) => {
                for m in &mut p.methods {
                    let ret = m.ret.clone();
                    if let Some(b) = m.body.as_mut() {
                        block(b, Some(&ret), &mut errs);
                    }
                }
            }
            _ => {}
        }
    }
    if errs.is_empty() && has_comprehensions(prog) {
        errs.push(Diagnostic::new(ErrorCode::EType,
            "bind a dictionary comprehension to a local before using it in this expression", Span::default()));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

/// `ret` is the type the tail of `b` returns (the function's, for its body).
fn block(b: &mut Block, ret: Option<&Type>, errs: &mut Vec<Diagnostic>) {
    let mut out = Vec::new();
    for mut st in std::mem::take(&mut b.stmts) {
        match &mut st {
            Stmt::Let { ty, init, .. } if is_comprehension(init) => {
                let e = expand_one(std::mem::replace(init, Expr::Unit { span: Span::default() }), ty.clone(), &mut out, errs);
                *init = e;
            }
            Stmt::Assign { target: Expr::Ident { .. }, value, .. } if is_comprehension(value) => {
                let e = expand_one(std::mem::replace(value, Expr::Unit { span: Span::default() }), None, &mut out, errs);
                *value = e;
            }
            Stmt::Return { value: Some(v), .. } if is_comprehension(v) => {
                let e = expand_one(std::mem::replace(v, Expr::Unit { span: Span::default() }), ret.cloned(), &mut out, errs);
                *v = e;
            }
            _ => stmt(&mut st, ret, errs),
        }
        out.push(st);
    }
    if let Some(t) = &mut b.tail {
        if is_comprehension(t) {
            let e = expand_one(std::mem::replace(&mut **t, Expr::Unit { span: Span::default() }), ret.cloned(), &mut out, errs);
            **t = e;
        } else {
            expr(t, ret, errs);
        }
    }
    b.stmts = out;
}

fn stmt(st: &mut Stmt, ret: Option<&Type>, errs: &mut Vec<Diagnostic>) {
    match st {
        Stmt::Let { init, .. } => expr(init, ret, errs),
        Stmt::Expr(e) => expr(e, ret, errs),
        Stmt::Assign { target, value, .. } => {
            expr(target, ret, errs);
            expr(value, ret, errs);
        }
        Stmt::Return { value: Some(v), .. } => expr(v, ret, errs),
        Stmt::While { cond, body, .. } => {
            expr(cond, ret, errs);
            block(body, None, errs);
        }
        Stmt::For { iter, body, .. } => {
            match &mut **iter {
                ForIter::Range { start, end } => {
                    expr(start, ret, errs);
                    expr(end, ret, errs);
                }
                ForIter::Ref(e) | ForIter::Value(e) => expr(e, ret, errs),
            }
            block(body, None, errs);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => block(body, None, errs),
        _ => {}
    }
}

/// Reaches the blocks nested in `e` (an `if` or `match` value, a lambda…); a comprehension
/// left in `e` itself stays for the error of `expand`.
fn expr(e: &mut Expr, ret: Option<&Type>, errs: &mut Vec<Diagnostic>) {
    if is_comprehension(e) {
        errs.push(Diagnostic::new(ErrorCode::EType,
            "bind a dictionary comprehension to a local before using it in this expression", e.span()));
        return;
    }
    match e {
        Expr::Call { func, args, .. } => {
            expr(func, ret, errs);
            args.iter_mut().for_each(|a| expr(a, ret, errs));
        }
        Expr::Field { base, .. } => expr(base, ret, errs),
        Expr::Binary { left, right, .. } => {
            expr(left, ret, errs);
            expr(right, ret, errs);
        }
        Expr::Unary { expr: x, .. } | Expr::To { expr: x, .. } | Expr::Try { expr: x, .. } => expr(x, ret, errs),
        Expr::Lambda { body, .. } => expr(body, None, errs),
        Expr::Block(b) | Expr::On { body: b, .. } => block(b, None, errs),
        Expr::Match { scrutinee, arms, .. } => {
            expr(scrutinee, ret, errs);
            for a in arms {
                expr(&mut a.body, None, errs);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr(cond, ret, errs);
            block(then_block, None, errs);
            for a in elsifs {
                expr(&mut a.cond, ret, errs);
                block(&mut a.body, None, errs);
            }
            if let Some(b) = else_block {
                block(b, None, errs);
            }
        }
        _ => {}
    }
}

/// Pushes the statements that build comprehension `e` into `out` and returns the local that
/// holds the map. `ty` is the map's type when the context fixes it.
fn expand_one(e: Expr, ty: Option<Type>, out: &mut Vec<Stmt>, errs: &mut Vec<Diagnostic>) -> Expr {
    let Expr::Call { mut args, span, .. } = e else { unreachable!() };
    let Some(Expr::Block(mut clauses)) = args.pop() else { unreachable!() };
    let value = args.pop().expect("comprehension value");
    let mut key = args.pop().expect("comprehension key");
    let map = format!("$comp_{}_{}", span.start, span.end);
    let open = point(span, span.start);
    out.push(Stmt::Let { name: map.clone(), ty, init: call(COMP_EMPTY, Vec::new(), open), frozen: false, stack: false, span: open });

    // The body of the innermost clause: the key, then the value, then the insertion. A value that
    // is itself a literal or a comprehension is built by statements, so the key is bound first to
    // keep the order of evaluation.
    let mut body = Vec::new();
    let key_span = key.span();
    let value_span = value.span();
    let mut value = value;
    if is_comprehension(&value) || is_literal(&value) {
        let key_name = format!("{map}_key");
        body.push(Stmt::Let { name: key_name.clone(), ty: None, init: key, frozen: false, stack: false, span: key_span });
        key = ident(&key_name, point(key_span, key_span.end));
        if is_comprehension(&value) {
            value = expand_one(value, None, &mut body, errs);
        } else {
            let value_name = format!("{map}_value");
            body.push(Stmt::Let { name: value_name.clone(), ty: None, init: value, frozen: false, stack: false, span: value_span });
            value = ident(&value_name, point(value_span, value_span.end));
        }
    } else {
        expr(&mut key, None, errs);
        expr(&mut value, None, errs);
    }
    let entry = Span::merge(key_span, value_span);
    body.push(Stmt::Expr(call(COMP_PUT, vec![ident(&map, point(value_span, value_span.end)), key, value], entry)));

    // Conditions and iterables may hold blocks of their own.
    clauses_exprs(&mut clauses, errs);
    fill_innermost(&mut clauses, body);
    out.extend(clauses.stmts);
    ident(&map, span)
}

fn clauses_exprs(b: &mut Block, errs: &mut Vec<Diagnostic>) {
    match b.stmts.first_mut() {
        Some(Stmt::For { iter, body, .. }) => {
            match &mut **iter {
                ForIter::Range { start, end } => {
                    expr(start, None, errs);
                    expr(end, None, errs);
                }
                ForIter::Ref(e) | ForIter::Value(e) => expr(e, None, errs),
            }
            clauses_exprs(body, errs);
        }
        Some(Stmt::Expr(Expr::If { cond, then_block, .. })) => {
            expr(cond, None, errs);
            clauses_exprs(then_block, errs);
        }
        _ => {}
    }
}

fn fill_innermost(b: &mut Block, body: Vec<Stmt>) {
    match b.stmts.first_mut() {
        Some(Stmt::For { body: inner, .. }) => fill_innermost(inner, body),
        Some(Stmt::Expr(Expr::If { then_block, .. })) => fill_innermost(then_block, body),
        _ => b.stmts = body,
    }
}
