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
//! `for x in xs` takes the same shape with `let __forN_xs = xs`: it is valid when `xs` is already a
//! `&List[T]`, and `infer` rejects an owned `List` (by value: subplan 18, phase 2) and a
//! `&mut List[T]`. `for x in &mut xs` is `E_TYPE` here.
use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::span::Span;

pub fn desugar_for(prog: &mut Program) -> DiagResult<()> {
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
            Stmt::For { var, var_span, iter, body, span } => {
                if let Some(s) = rewrite(var, var_span, iter, body, span, cx) {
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
            match iter {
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
fn rewrite(var: String, var_span: Span, iter: ForIter, mut body: Block, span: Span, cx: &mut Cx) -> Option<Stmt> {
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
        // `xs` may already be a `&List[T]` (a parameter): `infer` rejects an owned `List`.
        ForIter::Ref(xs) | ForIter::Value(xs) => {
            let xs_name = format!("{n}_xs");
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
    body.stmts.splice(0..0, [first, step]);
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
