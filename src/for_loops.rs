//! `for`: a loop over a range of `Int`s or over the elements of a `List` (SPEC «Bloque», `for`).
//!
//! This pass runs before type checking, after `unroll_inline_for` and before `desugar_break` (so
//! a `break` in the body leaves the `while` written here), and rewrites every `for` with a
//! counter `__forN`, `N` per function:
//!
//! ```text
//! for i in a..b              if true
//!     body                       let __forN: Int = a
//!                                let __forN_end: Int = b
//!                       ==>      while __forN < __forN_end
//!                                    let i = __forN
//!                                    __forN = __forN + 1
//!                                    body
//!
//! for x in &xs               if true
//!     body                       let __forN_xs = &xs
//!                                let __forN = 0
//!                       ==>      while __forN < list_len(__forN_xs)
//!                                    let x = list_get(__forN_xs, __forN)
//!                                    __forN = __forN + 1
//!                                    body
//! ```
//!
//! The `if true` makes the hidden locals (and the loan of `&xs`) end with the loop. The counter
//! advances before the body, so a `break` needs nothing else. `let` gives `x` a binding of its own
//! in each iteration, which shadows an outer name only in the body. `infer` gives the `E_TYPE` of
//! an iterable that is not a `List` (`list_len` of a `__for` local); the `: Int` of the range
//! bounds gives theirs.
//!
//! Spans: the type tables are keyed by `(start, end)` and the borrow checker reads program points
//! from offsets. The nodes of the condition start at `P`, the end of the header (a newline, a
//! space or a comment: no real node starts there), and those of the body at `P + 1` (still blank:
//! the body is on the next line, indented), each with an `end` of its own; the `if true` and the
//! initial `0` start inside the `for` keyword. All of them come after the `&xs` that lends, and
//! before the body, as they run.
//!
//! `for x in xs` takes the same shape with `let __forN_v = xs`. Its meaning depends on the type of
//! `xs`, which this pass does not know: `infer` records it (`TypeEnv::for_iterables`) and
//! `resolve_by_value`, once the program has its final types (after methods, generics and lambdas),
//! rewrites the loop:
//!
//! ```text
//! let __forN_v = xs                 let __forN_own = xs                 # moves xs
//! let __forN = 0                    list_reverse(__forN_own)
//! while __forN < list_len(..)  ==>  let __forN = 0
//!     let x = list_get(.., __forN)  while list_len(__forN_own) > 0
//!     …                                 let x = list_pop(__forN_own)    # x owns the element
//!                                       …
//! ```
//!
//! when `xs` is an owned `List[T]`, and only renames `__forN_v` to `__forN_xs` otherwise (a
//! `&List[T]` is walked as `&xs`; any other type gets the `E_TYPE` of `for` from `infer`). The
//! elements a `break` or a `return` leaves in `__forN_own` go with its glue. `for x in &mut xs` is
//! `E_TYPE` here.
use std::collections::HashMap;

use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::TypeEnv;
use crate::span::Span;

pub fn desugar_for(prog: &mut Program) -> DiagResult<()> {
    crate::comprehensions::expand(prog)?;
    if !has_for(prog) {
        return Ok(());
    }
    let mut cx = Cx { next: 0, errs: Vec::new() };
    for item in &mut prog.items {
        match item {
            Item::Fn(f) => {
                cx.next = 0;
                block(&mut f.body, &mut cx);
            }
            Item::Protocol(p) => {
                for body in p.methods.iter_mut().filter_map(|m| m.body.as_mut()) {
                    cx.next = 0;
                    block(body, &mut cx);
                }
            }
            _ => {}
        }
    }
    if cx.errs.is_empty() {
        Ok(())
    } else {
        Err(cx.errs)
    }
}

/// True when some body of `prog` holds a `for`.
pub fn has_for(prog: &Program) -> bool {
    serde_json::to_string(prog).map(|s| s.contains("\"For\"")).unwrap_or(false)
}

struct Cx {
    next: u32,
    errs: Vec<Diagnostic>,
}

/// Synthetic spans starting at one offset, each with an `end` of its own.
struct At {
    start: u32,
    k: u32,
    line: u32,
    col: u32,
}

impl At {
    fn new(start: u32, like: Span) -> At {
        At { start, k: 0, line: like.line, col: like.col }
    }

    fn take(&mut self) -> Span {
        self.k += 1;
        Span { start: self.start, end: self.start + self.k, line: self.line, col: self.col }
    }
}

fn ident(name: &str, span: Span) -> Expr {
    Expr::Ident { name: name.to_string(), span }
}

fn call(name: &str, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Call { func: Box::new(ident(name, span)), type_args: Vec::new(), args, span }
}

fn let_(name: &str, ty: Option<Type>, init: Expr, span: Span) -> Stmt {
    Stmt::Let { name: name.to_string(), ty, init, frozen: false, stack: false, span }
}

fn int_ty(span: Span) -> Type {
    Type::Named { name: "Int".into(), args: Vec::new(), span }
}

fn block(b: &mut Block, cx: &mut Cx) {
    let stmts = std::mem::take(&mut b.stmts);
    for mut st in stmts {
        stmt(&mut st, cx);
        match st {
            Stmt::For { var, var_span, value, iter, body, span } => {
                if let Some(s) = rewrite(var, var_span, value, *iter, body, span, cx) {
                    b.stmts.push(s);
                }
            }
            other => b.stmts.push(other),
        }
    }
    if let Some(t) = &mut b.tail {
        expr(t, cx);
    }
}

/// Rewrites what is nested in `st` (a `for` keeps its place: `block` replaces it).
fn stmt(st: &mut Stmt, cx: &mut Cx) {
    match st {
        Stmt::Let { init, .. } => expr(init, cx),
        Stmt::Expr(e) => expr(e, cx),
        Stmt::Assign { target, value, .. } => {
            expr(target, cx);
            expr(value, cx);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                expr(v, cx);
            }
        }
        Stmt::Break { .. } => {}
        Stmt::While { cond, body, .. } => {
            expr(cond, cx);
            block(body, cx);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => block(body, cx),
        Stmt::For { iter, body, .. } => {
            match &mut **iter {
                ForIter::Range { start, end } => {
                    expr(start, cx);
                    expr(end, cx);
                }
                ForIter::Ref(e) | ForIter::Value(e) => expr(e, cx),
            }
            block(body, cx);
        }
    }
}

fn expr(e: &mut Expr, cx: &mut Cx) {
    match e {
        Expr::Unit { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. }
        | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            expr(func, cx);
            args.iter_mut().for_each(|a| expr(a, cx));
        }
        Expr::Lambda { body, .. } => expr(body, cx),
        Expr::Binary { left, right, .. } => {
            expr(left, cx);
            expr(right, cx);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. }
        | Expr::Field { base: inner, .. } => expr(inner, cx),
        Expr::Block(b) => block(b, cx),
        Expr::On { body, .. } => block(body, cx),
        Expr::TensorLit { rows, .. } => rows.iter_mut().flatten().for_each(|c| expr(c, cx)),
        Expr::Match { scrutinee, arms, .. } => {
            expr(scrutinee, cx);
            arms.iter_mut().for_each(|a| expr(&mut a.body, cx));
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr(cond, cx);
            block(then_block, cx);
            for arm in elsifs {
                expr(&mut arm.cond, cx);
                block(&mut arm.body, cx);
            }
            if let Some(b) = else_block {
                block(b, cx);
            }
        }
    }
}

/// The `if true` that replaces one `for` (its body already rewritten), or `None` after an error.
fn rewrite(
    var: String,
    var_span: Span,
    value: Option<(String, Span)>,
    iter: ForIter,
    mut body: Block,
    span: Span,
    cx: &mut Cx,
) -> Option<Stmt> {
    // `for k, v in d.items()` walks `d` by value (`resolve_by_value` lends it) and also binds
    // the value of each entry.
    let iter = match (&value, iter) {
        (None, iter) => iter,
        (Some(_), ForIter::Value(Expr::Call { func, args, .. }))
            if args.is_empty() && matches!(func.as_ref(), Expr::Field { field, .. } if field == "items") =>
        {
            match *func {
                Expr::Field { base, .. } => ForIter::Value(*base),
                _ => unreachable!(),
            }
        }
        (Some(_), iter) => {
            let at = match &iter {
                ForIter::Range { start, .. } => start.span(),
                ForIter::Ref(e) | ForIter::Value(e) => e.span(),
            };
            cx.errs.push(Diagnostic::new(
                ErrorCode::EType,
                "`for k, v in` walks the entries of a `Dict`: write `for k, v in d.items()`",
                at,
            ));
            return None;
        }
    };
    cx.next += 1;
    let n = format!("__for{}", cx.next);
    let mut pre = At::new(span.start + 1, span);
    let mut cond_at = At::new(span.end, span);
    let mut body_at = At::new(span.end + 1, span);
    let mut out = Vec::new();
    let (cond, first) = match iter {
        ForIter::Range { start, end } => {
            let end_name = format!("{n}_end");
            out.push(let_(&n, Some(int_ty(start.span())), start, pre.take()));
            out.push(let_(&end_name, Some(int_ty(end.span())), end, pre.take()));
            let cond = Expr::Binary {
                op: BinOp::Lt,
                left: Box::new(ident(&n, cond_at.take())),
                right: Box::new(ident(&end_name, cond_at.take())),
                span: cond_at.take(),
            };
            (cond, let_(&var, None, ident(&n, body_at.take()), var_span))
        }
        ForIter::Value(xs) if matches!(xs, Expr::Unary { op: UnOp::RefMut, .. }) => {
            cx.errs.push(Diagnostic::new(
                ErrorCode::EType,
                "`for x in &mut xs` is not supported: walk the indices with `for i in 0..xs.len()`",
                xs.span(),
            ));
            return None;
        }
        // `for x in xs` and `for x in &xs`: `__forN_v` until `resolve_by_value` knows whether
        // `xs` is a `List` (by value it consumes it), a `&List[T]` (walked as `&xs`) or a `Dict`
        // or `&Dict` (lent, its keys walked in insertion order).
        ForIter::Ref(xs) | ForIter::Value(xs) => {
            let xs_name = format!("{n}_v");
            let xs_span = xs.span();
            out.push(let_(&xs_name, None, xs, span));
            out.push(let_(&n, None, Expr::Int { value: 0, span: pre.take() }, pre.take()));
            // The call carries the line of the iterable: its `E_TYPE` points there.
            let mut len_at = At::new(span.end, xs_span);
            len_at.k = 10;
            let cond = Expr::Binary {
                op: BinOp::Lt,
                left: Box::new(ident(&n, cond_at.take())),
                right: Box::new(call("list_len", vec![ident(&xs_name, cond_at.take())], len_at.take())),
                span: cond_at.take(),
            };
            let get = call("list_get", vec![ident(&xs_name, body_at.take()), ident(&n, body_at.take())], body_at.take());
            (cond, let_(&var, None, get, var_span))
        }
    };
    let entry_value = value.map(|(name, at)| {
        let xs_name = format!("{n}_v");
        let get = call(DICT_ITER_VALUE, vec![ident(&xs_name, body_at.take()), ident(&n, body_at.take())], body_at.take());
        let_(&name, None, get, at)
    });
    let step = Stmt::Assign {
        target: ident(&n, body_at.take()),
        value: Expr::Binary {
            op: BinOp::Add,
            left: Box::new(ident(&n, body_at.take())),
            right: Box::new(Expr::Int { value: 1, span: body_at.take() }),
            span: body_at.take(),
        },
        span: body_at.take(),
    };
    if let Some(t) = body.tail.take() {
        body.stmts.push(Stmt::Expr(*t));
    }
    body.stmts.splice(0..0, std::iter::once(first).chain(entry_value).chain(std::iter::once(step)));
    let end = body.span.end.max(span.end);
    out.push(Stmt::While { cond, body, span: cond_at.take() });
    let whole = Span { start: span.start, end, line: span.line, col: span.col };
    Some(Stmt::Expr(Expr::If {
        cond: Box::new(Expr::Bool { value: true, span: pre.take() }),
        then_block: Block { stmts: out, tail: None, span: whole },
        elsifs: Vec::new(),
        else_block: None,
        span: Span { start: span.start, end: span.start + 1, line: span.line, col: span.col },
    }))
}

/// Rewrites each `for x in xs` (`__forN_v`) by the type `infer` gives `xs` (see the top of the
/// file). The program must already have its final types: methods resolved, generics and lambdas
/// specialized.
pub fn resolve_by_value(prog: &mut Program, env: &TypeEnv) {
    if !has_by_value(prog) {
        return;
    }
    env.for_iterables.borrow_mut().clear();
    // The errors are those of the program; the final inference reports them.
    let _ = crate::infer::infer_program_with_env(prog, env);
    let seen = std::mem::take(&mut *env.for_iterables.borrow_mut());
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            let owned: HashMap<String, Walk> = seen
                .iter()
                .filter(|((func, _), _)| *func == f.name)
                .map(|((_, var), ty)| (var.clone(), Walk::of(ty)))
                .collect();
            by_value_block(&mut f.body, &owned);
        }
    }
}

/// How `resolve_by_value` rewrites one `for x in xs`, by the type of `xs`.
#[derive(Clone)]
enum Walk {
    /// An owned `List`: consumed, each element moved out with `list_pop`.
    OwnedList,
    /// A `Dict` (`owned`) or a reference to one: lent for the loop, its entries read in
    /// insertion order with the `$dict_iter_*` cursor.
    Dict { owned: bool },
    /// A map with `IterableMapping`, or a reference to one (`lower_map_walks`).
    Map(std::rc::Rc<MapWalk>),
    /// Anything else (a `&List[T]`): walked as `&xs` (or rejected by `infer`).
    Lent,
}

impl Walk {
    fn of(ty: &Type) -> Walk {
        let is = |t: &Type, n: &str| matches!(t, Type::Named { name, .. } if name == n);
        match ty {
            t if is(t, "List") => Walk::OwnedList,
            t if is(t, "Dict") => Walk::Dict { owned: true },
            Type::Ref { inner, .. } if is(inner, "Dict") => Walk::Dict { owned: false },
            _ => Walk::Lent,
        }
    }
}

/// The calls that walk a map with `IterableMapping`.
struct MapWalk {
    owned: bool,
    /// The type's name and arguments, for `T.key_at`…
    name: String,
    args: Vec<Type>,
    /// A `Copy` key or value is read out of the reference the method gives.
    copy_key: bool,
    copy_value: bool,
}

impl MapWalk {
    fn call(&self, method: &str, args: Vec<Expr>, span: Span) -> Expr {
        Expr::Call {
            func: Box::new(ident(&format!("{}__{method}", self.name), span)),
            type_args: self.args.iter().cloned().map(TypeArg::Type).collect(),
            args,
            span,
        }
    }
}

/// Whether `prog` declares the protocol a map needs to be walked.
pub fn has_map_walks(prog: &Program) -> bool {
    prog.items.iter().any(|i| matches!(i, Item::Protocol(p) if p.name.ends_with("IterableMapping")))
}

/// Rewrites each `for` over a map with `IterableMapping` (SPEC «Bloque», `for`), while methods and
/// generics are still to be resolved, so that the calls written here make their instances:
///
/// ```text
/// let __forN_xs = &m
/// let __forN = m.first_position()
/// while __forN >= 0
///     let k = __forN_xs.key_at(__forN)
///     let v = __forN_xs.value_at(__forN)               # `for k, v in m.items()`
///     __forN = __forN_xs.next_position(__forN)
///     body
/// ```
pub fn lower_map_walks(prog: &mut Program, env: &TypeEnv) {
    if !has_by_value(prog) {
        return;
    }
    env.for_iterables.borrow_mut().clear();
    crate::infer::infer_each_fn(prog, env);
    let seen = std::mem::take(&mut *env.for_iterables.borrow_mut());
    for item in &mut prog.items {
        let Item::Fn(f) = item else { continue };
        let maps: HashMap<String, Walk> = seen
            .iter()
            .filter(|((func, _), _)| *func == f.name)
            .filter_map(|((_, var), ty)| {
                let map = crate::mapping_access::iterable(env, ty, f.span).ok().flatten()?;
                Some((var.clone(), Walk::Map(std::rc::Rc::new(MapWalk {
                    owned: !matches!(ty, Type::Ref { .. }),
                    copy_key: crate::infer::map_walk_copies(&map.key, env),
                    copy_value: crate::infer::map_walk_copies(&map.value, env),
                    name: map.name,
                    args: map.args,
                }))))
            })
            .collect();
        if !maps.is_empty() {
            by_value_block(&mut f.body, &maps);
        }
    }
}

/// The names of the `$dict_iter_*` cursor (`infer::infer_dict_iter`).
const DICT_ITER_END: &str = "$dict_iter_end";
const DICT_ITER_NEXT: &str = "$dict_iter_next";
const DICT_ITER_KEY: &str = "$dict_iter_key";
const DICT_ITER_VALUE: &str = "$dict_iter_value";

/// `for k in d` over a `Dict`, once `__forN_v` is `__forN_xs` (`i` its `let`): lends an owned
/// `d` (`&d`), starts `__forN` at the first live position and steps it to the next one.
///
/// ```text
/// let __forN_xs = &d
/// let __forN = $dict_iter_next(__forN_xs, 0)
/// while __forN < $dict_iter_end(__forN_xs)
///     let k = $dict_iter_key(__forN_xs, __forN)
///     let v = $dict_iter_value(__forN_xs, __forN)      # `for k, v in d.items()`
///     __forN = $dict_iter_next(__forN_xs, __forN + 1)
///     body
/// ```
///
/// A map with `IterableMapping` (`map`) has the same shape, with its own methods.
fn dict_cursor(b: &mut Block, i: usize, xs: &str, base: &str, owned: bool, map: Option<&MapWalk>) {
    // Spans: the header nodes start at the third offset of the `for` keyword (its first two
    // start the `if true` and the hidden `let`s), the step at the second offset after the
    // header (the body's start at the first); their ends stay short, inside the loop.
    let Stmt::Let { init, span, .. } = &mut b.stmts[i] else { return };
    let mut at = At::new(span.start + 2, *span);
    if owned {
        let inner = std::mem::replace(init, Expr::Unit { span: *span });
        *init = Expr::Unary { op: UnOp::Ref, expr: Box::new(inner), span: at.take() };
    }
    let Some(Stmt::Let { name, init, span, .. }) = b.stmts.get_mut(i + 1) else { return };
    if name != base {
        return;
    }
    let zero = std::mem::replace(init, Expr::Unit { span: *span });
    let xs_at = at.take();
    *init = match map {
        Some(m) => m.call("first_position", vec![ident(xs, xs_at)], at.take()),
        None => call(DICT_ITER_NEXT, vec![ident(xs, xs_at), zero], at.take()),
    };
    // The loop follows (after the flag `desugar_break` sets up when its body breaks).
    let Some(Stmt::While { body, .. }) = b.stmts[i + 2..].iter_mut().find(|st| matches!(st, Stmt::While { .. })) else {
        return;
    };
    dict_step(body, xs, base, map);
}

/// Steps `__forN` to the next live position: `__forN = $dict_iter_next(xs, __forN + 1)`. The
/// step is the first statement after the bindings, or inside the `if` that `desugar_break`
/// wraps the body in when it holds a `break`. True once it is found.
fn dict_step(b: &mut Block, xs: &str, base: &str, map: Option<&MapWalk>) -> bool {
    for st in &mut b.stmts {
        match st {
            Stmt::Assign { target: Expr::Ident { name, .. }, value, span } if name == base => {
                let mut at = At::new(span.start + 1, *span);
                let step = std::mem::replace(value, Expr::Unit { span: *span });
                let xs_at = at.take();
                *value = match map {
                    Some(m) => {
                        let here = ident(base, at.take());
                        m.call("next_position", vec![ident(xs, xs_at), here], at.take())
                    }
                    None => call(DICT_ITER_NEXT, vec![ident(xs, xs_at), step], at.take()),
                };
                return true;
            }
            Stmt::Expr(e) => {
                if dict_step_in(e, xs, base, map) {
                    return true;
                }
            }
            _ => {}
        }
    }
    b.tail.as_deref_mut().is_some_and(|t| dict_step_in(t, xs, base, map))
}

/// The blocks of an `if` (or a block) that may hold the step.
fn dict_step_in(e: &mut Expr, xs: &str, base: &str, map: Option<&MapWalk>) -> bool {
    match e {
        Expr::If { then_block, elsifs, else_block, .. } => {
            dict_step(then_block, xs, base, map)
                || elsifs.iter_mut().any(|arm| dict_step(&mut arm.body, xs, base, map))
                || else_block.as_mut().is_some_and(|b| dict_step(b, xs, base, map))
        }
        Expr::Block(inner) => dict_step(inner, xs, base, map),
        _ => false,
    }
}

/// A `__forN_v` that reached the final inference: some path did not call `resolve_by_value`.
pub fn unresolved(env: &TypeEnv) -> DiagResult<()> {
    match env.for_iterables.borrow().keys().next() {
        None => Ok(()),
        Some((f, v)) => Err(vec![Diagnostic::new(
            ErrorCode::EInternal,
            format!("`for` by value was not resolved (`{v}` in `{f}`)"),
            Span::default(),
        )]),
    }
}

fn has_by_value(prog: &Program) -> bool {
    let Ok(text) = serde_json::to_string(prog) else { return false };
    text.match_indices("\"__for").any(|(i, _)| {
        let rest = &text[i + 6..];
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        digits > 0 && rest[digits..].starts_with("_v\"")
    })
}

/// `owned`: each `__forN_v` of the fn, and how its iterable is walked. A name `infer` never
/// reached (a fn it stopped before) stays `__forN_v`: the final inference stops there too.
fn by_value_block(b: &mut Block, owned: &HashMap<String, Walk>) {
    let mut i = 0;
    while i < b.stmts.len() {
        if let Stmt::Let { name, span, .. } = &b.stmts[i] {
            if let Some(walk) = owned.get(name.as_str()).cloned() {
                let var = name.clone();
                let base = var.trim_end_matches("_v").to_string();
                let span = *span;
                let is_owned = matches!(walk, Walk::OwnedList);
                let new_name = if is_owned { format!("{base}_own") } else { format!("{base}_xs") };
                if let Stmt::Let { name, .. } = &mut b.stmts[i] {
                    *name = new_name.clone();
                }
                if is_owned {
                    let mut at = At::new(span.start + 1, span);
                    at.k = 20;
                    let reverse = call("list_reverse", vec![ident(&new_name, at.take())], at.take());
                    b.stmts.insert(i + 1, Stmt::Expr(reverse));
                }
                let dict = matches!(walk, Walk::Dict { .. });
                let map = match &walk {
                    Walk::Map(m) => Some(m.clone()),
                    _ => None,
                };
                match &walk {
                    Walk::Dict { owned } => dict_cursor(b, i, &new_name, &base, *owned, None),
                    Walk::Map(m) => dict_cursor(b, i, &new_name, &base, m.owned, Some(m)),
                    _ => {}
                }
                let sub = Subst { var, base, to: new_name, owned: is_owned, dict, map };
                for st in &mut b.stmts[i + 1..] {
                    stmt_exprs(st, &mut |e| sub.apply(e));
                }
                if let Some(t) = &mut b.tail {
                    each_expr(t, &mut |e| sub.apply(e));
                }
            }
        }
        stmt_blocks(&mut b.stmts[i], owned);
        i += 1;
    }
    if let Some(t) = &mut b.tail {
        expr_blocks(t, owned);
    }
}

struct Subst {
    var: String,
    base: String,
    to: String,
    owned: bool,
    /// A `Dict`: `list_len(v)` becomes `$dict_iter_end(xs)` and `list_get(v, __forN)`
    /// `$dict_iter_key(xs, __forN)`.
    dict: bool,
    /// A map with `IterableMapping`: `__forN < list_len(v)` becomes `__forN >= 0`, and the reads
    /// of the entry, its `key_at` and `value_at`.
    map: Option<std::rc::Rc<MapWalk>>,
}

impl Subst {
    /// One node: by value, `__forN < list_len(v)` becomes `list_len(own) > 0` and
    /// `list_get(v, __forN)` becomes `list_pop(own)`; every other `v` is renamed.
    fn apply(&self, e: &mut Expr) {
        let is = |e: &Expr, n: &str| matches!(e, Expr::Ident { name, .. } if name == n);
        let callee = |e: &Expr| match e {
            Expr::Call { func, .. } => match func.as_ref() {
                Expr::Ident { name, .. } => Some(name.clone()),
                _ => None,
            },
            _ => None,
        };
        if self.owned {
            if let Expr::Binary { op: BinOp::Lt, left, right, span } = e {
                if is(left, &self.base) && callee(right).as_deref() == Some("list_len") {
                    let zero = Expr::Int { value: 0, span: left.span() };
                    let len = std::mem::replace(right.as_mut(), Expr::Unit { span: *span });
                    *e = Expr::Binary { op: BinOp::Gt, left: Box::new(len), right: Box::new(zero), span: *span };
                }
            }
            if let Expr::Call { func, args, .. } = e {
                if matches!(func.as_mut(), Expr::Ident { name, .. } if name == "list_get")
                    && args.len() == 2
                    && is(&args[0], &self.var)
                    && is(&args[1], &self.base)
                {
                    if let Expr::Ident { name, .. } = func.as_mut() {
                        *name = "list_pop".into();
                    }
                    args.truncate(1);
                }
            }
        }
        if let Some(map) = &self.map {
            if let Expr::Binary { op: op @ BinOp::Lt, left, right, .. } = e {
                if is(left, &self.base) && callee(right).as_deref() == Some("list_len") {
                    *op = BinOp::Ge;
                    let at = right.span();
                    **right = Expr::Int { value: 0, span: at };
                }
            }
            let read = match callee(e).as_deref() {
                Some("list_get") => Some(("key_at", map.copy_key)),
                Some(DICT_ITER_VALUE) => Some(("value_at", map.copy_value)),
                _ => None,
            };
            if let (Some((method, copy)), Expr::Call { args, span, .. }) = (read, &mut *e) {
                if args.len() == 2 && is(&args[0], &self.var) && is(&args[1], &self.base) {
                    let at = *span;
                    let entry = map.call(method, std::mem::take(args), at);
                    *e = if copy {
                        // The read gets a span of its own: the call keeps the one it had.
                        let end = Span { end: at.end + 8, ..at };
                        Expr::Unary { op: UnOp::Deref, expr: Box::new(entry), span: end }
                    } else {
                        entry
                    };
                }
            }
        }
        if self.dict {
            if let Expr::Call { func, args, .. } = e {
                if args.first().is_some_and(|a| is(a, &self.var)) {
                    if let Expr::Ident { name, .. } = func.as_mut() {
                        match name.as_str() {
                            "list_len" => *name = DICT_ITER_END.into(),
                            "list_get" if args.len() == 2 && is(&args[1], &self.base) => *name = DICT_ITER_KEY.into(),
                            _ => {}
                        }
                    }
                }
            }
        }
        if let Expr::Ident { name, .. } = e {
            if *name == self.var {
                *name = self.to.clone();
            }
        }
    }
}

/// Calls `f` on every expression of `st`, outermost first.
fn stmt_exprs(st: &mut Stmt, f: &mut dyn FnMut(&mut Expr)) {
    match st {
        Stmt::Let { init, .. } => each_expr(init, f),
        Stmt::Expr(e) => each_expr(e, f),
        Stmt::Assign { target, value, .. } => {
            each_expr(target, f);
            each_expr(value, f);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                each_expr(v, f);
            }
        }
        Stmt::Break { .. } => {}
        Stmt::While { cond, body, .. } => {
            each_expr(cond, f);
            block_exprs(body, f);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } | Stmt::For { body, .. } => block_exprs(body, f),
    }
}

fn block_exprs(b: &mut Block, f: &mut dyn FnMut(&mut Expr)) {
    for st in &mut b.stmts {
        stmt_exprs(st, f);
    }
    if let Some(t) = &mut b.tail {
        each_expr(t, f);
    }
}

fn each_expr(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    f(e);
    match e {
        Expr::Unit { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. }
        | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            each_expr(func, f);
            args.iter_mut().for_each(|a| each_expr(a, f));
        }
        Expr::Lambda { body, .. } => each_expr(body, f),
        Expr::Binary { left, right, .. } => {
            each_expr(left, f);
            each_expr(right, f);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. }
        | Expr::Field { base: inner, .. } => each_expr(inner, f),
        Expr::Block(b) | Expr::On { body: b, .. } => block_exprs(b, f),
        Expr::TensorLit { rows, .. } => rows.iter_mut().flatten().for_each(|c| each_expr(c, f)),
        Expr::Match { scrutinee, arms, .. } => {
            each_expr(scrutinee, f);
            arms.iter_mut().for_each(|a| each_expr(&mut a.body, f));
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            each_expr(cond, f);
            block_exprs(then_block, f);
            for arm in elsifs {
                each_expr(&mut arm.cond, f);
                block_exprs(&mut arm.body, f);
            }
            if let Some(b) = else_block {
                block_exprs(b, f);
            }
        }
    }
}

/// The blocks nested in `st` (and in its expressions), for `by_value_block`.
fn stmt_blocks(st: &mut Stmt, owned: &HashMap<String, Walk>) {
    match st {
        Stmt::Let { init, .. } => expr_blocks(init, owned),
        Stmt::Expr(e) => expr_blocks(e, owned),
        Stmt::Assign { target, value, .. } => {
            expr_blocks(target, owned);
            expr_blocks(value, owned);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                expr_blocks(v, owned);
            }
        }
        Stmt::Break { .. } => {}
        Stmt::While { cond, body, .. } => {
            expr_blocks(cond, owned);
            by_value_block(body, owned);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } | Stmt::For { body, .. } => by_value_block(body, owned),
    }
}

fn expr_blocks(e: &mut Expr, owned: &HashMap<String, Walk>) {
    match e {
        Expr::Unit { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. }
        | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            expr_blocks(func, owned);
            args.iter_mut().for_each(|a| expr_blocks(a, owned));
        }
        Expr::Lambda { body, .. } => expr_blocks(body, owned),
        Expr::Binary { left, right, .. } => {
            expr_blocks(left, owned);
            expr_blocks(right, owned);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. }
        | Expr::Field { base: inner, .. } => expr_blocks(inner, owned),
        Expr::Block(b) | Expr::On { body: b, .. } => by_value_block(b, owned),
        Expr::TensorLit { rows, .. } => rows.iter_mut().flatten().for_each(|c| expr_blocks(c, owned)),
        Expr::Match { scrutinee, arms, .. } => {
            expr_blocks(scrutinee, owned);
            arms.iter_mut().for_each(|a| expr_blocks(&mut a.body, owned));
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr_blocks(cond, owned);
            by_value_block(then_block, owned);
            for arm in elsifs {
                expr_blocks(&mut arm.cond, owned);
                by_value_block(&mut arm.body, owned);
            }
            if let Some(b) = else_block {
                by_value_block(b, owned);
            }
        }
    }
}
