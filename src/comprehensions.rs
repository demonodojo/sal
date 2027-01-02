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
//! Inside an expression the map is built just before the statement (`Hoist`), as a literal, when
//! that is the order the program says; otherwise it is `E_TYPE`.
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::parser::{MAPPING_COMPREHENSION, MAPPING_LITERAL, MAPPING_SPREAD, SEQUENCE_LITERAL};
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
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_LITERAL || name == SEQUENCE_LITERAL))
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
            BIND_FIRST, Span::default()));
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

const BIND_FIRST: &str = "bind a dictionary comprehension to a local before using it in this expression";

/// Where a map built by statements (a literal, a union, a comprehension) inside an expression may
/// go: just before the statement, while nothing evaluated earlier in it has an effect (`ok`) or
/// reads a name the map could change (`reads`, SPEC «Literales»).
struct Hoist<'a> {
    out: &'a mut Vec<Stmt>,
    ok: bool,
    reads: Vec<String>,
}

/// Calls `f` on the direct parts of `e`, and on those of the statements of its blocks; the flag
/// says that the part is the iterable of a `for`.
fn each_part(e: &Expr, f: &mut dyn FnMut(&Expr, bool)) {
    fn in_block(b: &Block, f: &mut dyn FnMut(&Expr, bool)) {
        for st in &b.stmts {
            match st {
                Stmt::Let { init, .. } => f(init, false),
                Stmt::Expr(e) => f(e, false),
                Stmt::Assign { target, value, .. } => {
                    f(target, false);
                    f(value, false);
                }
                Stmt::Return { value: Some(v), .. } => f(v, false),
                Stmt::While { cond, body, .. } => {
                    f(cond, false);
                    in_block(body, f);
                }
                Stmt::For { iter, body, .. } => {
                    match &**iter {
                        ForIter::Range { start, end } => {
                            f(start, true);
                            f(end, true);
                        }
                        ForIter::Ref(e) | ForIter::Value(e) => f(e, true),
                    }
                    in_block(body, f);
                }
                Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => in_block(body, f),
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            f(t, false);
        }
    }
    match e {
        Expr::Call { func, args, .. } => {
            // The name of the function called is not a read.
            if !matches!(func.as_ref(), Expr::Ident { .. }) {
                f(func, false);
            }
            args.iter().for_each(|a| f(a, false));
        }
        Expr::Field { base, .. } => f(base, false),
        Expr::Binary { left, right, .. } => {
            f(left, false);
            f(right, false);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => f(expr, false),
        Expr::Lambda { body, .. } => f(body, false),
        Expr::Block(b) | Expr::On { body: b, .. } => in_block(b, f),
        Expr::TensorLit { rows, .. } => rows.iter().flatten().for_each(|c| f(c, false)),
        Expr::Match { scrutinee, arms, .. } => {
            f(scrutinee, false);
            arms.iter().for_each(|a| f(&a.body, false));
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            f(cond, false);
            in_block(then_block, f);
            for a in elsifs {
                f(&a.cond, false);
                in_block(&a.body, f);
            }
            if let Some(b) = else_block {
                in_block(b, f);
            }
        }
        _ => {}
    }
}

/// The names `e` reads, added to `out`.
pub(crate) fn names_read(e: &Expr, out: &mut Vec<String>) {
    if let Expr::Ident { name, .. } = e {
        out.push(name.clone());
    }
    each_part(e, &mut |x, _| names_read(x, out));
}

/// True when `e` hands one of `reads` to a call, a `&`/`&mut` or a loop. Built ahead of the
/// statement, `e` could change it before it is read, or read it after it moved:
/// `f(n, {a: bump(&mut n)})` reads `n` first. Another plain read (`{a: n}`) changes nothing.
pub(crate) fn touches(e: &Expr, reads: &[String]) -> bool {
    fn mentions(e: &Expr, reads: &[String]) -> bool {
        let mut names = Vec::new();
        names_read(e, &mut names);
        names.iter().any(|n| reads.contains(n))
    }
    if reads.is_empty() {
        return false;
    }
    let hands_over = match e {
        Expr::Call { func, .. } => !matches!(func.as_ref(), Expr::Ident { name, .. } if name.starts_with('$')),
        Expr::Unary { op, .. } => matches!(op, UnOp::Ref | UnOp::RefMut),
        _ => false,
    };
    if hands_over {
        return mentions(e, reads);
    }
    let mut found = false;
    each_part(e, &mut |x, iterable| found |= if iterable { mentions(x, reads) } else { touches(x, reads) });
    found
}

/// Evaluates nothing with an effect. A `|` may be a map union, which is lowered later and may
/// call `put`; a literal of such entries only builds a `Dict`.
fn is_inert(e: &Expr) -> bool {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. }
        | Expr::String { .. } | Expr::Ident { .. } => true,
        Expr::Field { base, .. } => is_inert(base),
        Expr::Unary { expr, .. } => is_inert(expr),
        Expr::Binary { op: BinOp::Bor, .. } => false,
        Expr::Binary { left, right, .. } => is_inert(left) && is_inert(right),
        Expr::Call { func, args, .. } => matches!(func.as_ref(), Expr::Ident { name, .. }
            if name == MAPPING_LITERAL || name == MAPPING_SPREAD || name == SEQUENCE_LITERAL) && args.iter().all(is_inert),
        _ => false,
    }
}

/// `ret` is the type the tail of `b` returns (the function's, for its body).
fn block(b: &mut Block, ret: Option<&Type>, errs: &mut Vec<Diagnostic>) {
    let mut out = Vec::new();
    for mut st in std::mem::take(&mut b.stmts) {
        match &mut st {
            Stmt::Let { ty, init, .. } if is_comprehension(init) => {
                let e = expand_one(take(init), ty.clone(), &mut out, errs);
                *init = e;
            }
            Stmt::Assign { target: Expr::Ident { .. }, value, .. } if is_comprehension(value) => {
                let e = expand_one(take(value), None, &mut out, errs);
                *value = e;
            }
            Stmt::Return { value: Some(v), .. } if is_comprehension(v) => {
                let e = expand_one(take(v), ret.cloned(), &mut out, errs);
                *v = e;
            }
            _ => stmt(&mut st, &mut out, errs),
        }
        out.push(st);
    }
    if let Some(t) = &mut b.tail {
        if is_comprehension(t) {
            let e = expand_one(take(t), ret.cloned(), &mut out, errs);
            **t = e;
        } else {
            first(t, &mut out, errs);
        }
    }
    b.stmts = out;
}

fn take(e: &mut Expr) -> Expr {
    std::mem::replace(e, Expr::Unit { span: Span::default() })
}

/// An expression a statement evaluates first: its comprehensions may be built before it.
fn first(e: &mut Expr, out: &mut Vec<Stmt>, errs: &mut Vec<Diagnostic>) {
    expr(e, &mut Hoist { out, ok: true, reads: Vec::new() }, errs);
}

/// An expression no comprehension can leave.
fn fixed(e: &mut Expr, errs: &mut Vec<Diagnostic>) {
    expr(e, &mut Hoist { out: &mut Vec::new(), ok: false, reads: Vec::new() }, errs);
}

fn stmt(st: &mut Stmt, out: &mut Vec<Stmt>, errs: &mut Vec<Diagnostic>) {
    match st {
        Stmt::Let { init: e, .. } | Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => first(e, out, errs),
        Stmt::Assign { target, value, .. } => {
            fixed(target, errs);
            // As a literal: a map stored into a place is bound to a local first.
            if matches!(target, Expr::Ident { .. }) {
                first(value, out, errs);
            } else {
                fixed(value, errs);
            }
        }
        Stmt::While { cond, body, .. } => {
            fixed(cond, errs);
            block(body, None, errs);
        }
        Stmt::For { iter, body, .. } => {
            match &mut **iter {
                ForIter::Range { start, end } => {
                    let mut h = Hoist { out, ok: true, reads: Vec::new() };
                    expr(start, &mut h, errs);
                    expr(end, &mut h, errs);
                }
                ForIter::Ref(e) | ForIter::Value(e) => first(e, out, errs),
            }
            block(body, None, errs);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => block(body, None, errs),
        _ => {}
    }
}

/// Builds the comprehensions of `e` before its statement (`Hoist`), and reaches the blocks nested
/// in it (an `if` or `match` value, a lambda…).
fn expr(e: &mut Expr, h: &mut Hoist<'_>, errs: &mut Vec<Diagnostic>) {
    if is_comprehension(e) {
        if !h.ok || touches(e, &h.reads) {
            // Built where it stands, in a block whose value is the map: something with an effect
            // is evaluated before it, or its part may not run or runs many times.
            let span = e.span();
            let mut stmts = Vec::new();
            let mut map = expand_one(take(e), None, &mut stmts, errs);
            if let Expr::Ident { span: at, .. } = &mut map { *at = point(span, span.end); }
            *e = Expr::Block(Block { stmts, tail: Some(Box::new(map)), span });
            return;
        }
        *e = expand_one(take(e), None, h.out, errs);
        return;
    }
    match e {
        Expr::Ident { name, .. } => h.reads.push(name.clone()),
        Expr::Call { func, args, .. } => {
            let inert = matches!(func.as_ref(), Expr::Ident { name, .. }
                if name == MAPPING_LITERAL || name == MAPPING_SPREAD || name == SEQUENCE_LITERAL);
            if !matches!(func.as_ref(), Expr::Ident { .. }) {
                expr(func, h, errs);
            }
            args.iter_mut().for_each(|a| expr(a, h, errs));
            h.ok &= inert;
        }
        Expr::Field { base, .. } => expr(base, h, errs),
        Expr::Binary { op, left, right, .. } => {
            let op = *op;
            expr(left, h, errs);
            let after_left = h.ok;
            if matches!(op, BinOp::And | BinOp::Or) {
                h.ok = false;
            }
            expr(right, h, errs);
            h.ok = match op {
                BinOp::And | BinOp::Or => after_left && is_inert(right),
                BinOp::Bor => false,
                _ => h.ok,
            };
        }
        Expr::Unary { expr: x, .. } => expr(x, h, errs),
        Expr::To { expr: x, .. } | Expr::Try { expr: x, .. } => {
            expr(x, h, errs);
            h.ok = false;
        }
        Expr::Lambda { body, .. } => fixed(body, errs),
        Expr::Block(b) | Expr::On { body: b, .. } => {
            block(b, None, errs);
            h.ok = false;
        }
        Expr::Match { scrutinee, arms, .. } => {
            expr(scrutinee, h, errs);
            h.ok = false;
            for a in arms {
                fixed(&mut a.body, errs);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr(cond, h, errs);
            h.ok = false;
            block(then_block, None, errs);
            for a in elsifs {
                fixed(&mut a.cond, errs);
                block(&mut a.body, None, errs);
            }
            if let Some(b) = else_block {
                block(b, None, errs);
            }
        }
        Expr::TensorLit { rows, .. } => rows.iter_mut().flatten().for_each(|c| expr(c, h, errs)),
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
    // is a literal or a comprehension, or holds a comprehension, is built by statements, so the
    // key is bound first to keep the order of evaluation.
    let mut body = Vec::new();
    let key_span = key.span();
    let value_span = value.span();
    let mut value = value;
    let mut built = Vec::new();
    fixed(&mut key, errs);
    if is_comprehension(&value) {
        value = expand_one(value, None, &mut built, errs);
    } else {
        first(&mut value, &mut built, errs);
        if is_literal(&value) {
            let value_name = format!("{map}_value");
            built.push(Stmt::Let { name: value_name.clone(), ty: None, init: value, frozen: false, stack: false, span: value_span });
            value = ident(&value_name, point(value_span, value_span.end));
        }
    }
    if !built.is_empty() {
        let key_name = format!("{map}_key");
        body.push(Stmt::Let { name: key_name.clone(), ty: None, init: key, frozen: false, stack: false, span: key_span });
        key = ident(&key_name, point(key_span, key_span.end));
        body.append(&mut built);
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
                    fixed(start, errs);
                    fixed(end, errs);
                }
                ForIter::Ref(e) | ForIter::Value(e) => fixed(e, errs),
            }
            clauses_exprs(body, errs);
        }
        Some(Stmt::Expr(Expr::If { cond, then_block, .. })) => {
            fixed(cond, errs);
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
