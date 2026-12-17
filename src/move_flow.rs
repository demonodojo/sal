// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Use after move (`E_MOVED`) for `check_borrows`, as Rust's borrow checker finds it: a forward
//! dataflow over the fn of the places that may be moved at each point. The walk of
//! `borrowck.rs` decides which use moves (by type, parameter and builtin) and records it as an
//! event keyed by the span of the use; this pass replays those events in evaluation order. The
//! branches of an `if` / `match` and the right of `&&` / `||` join with a union, a `while` runs to a
//! fixed point (a value moved in one iteration and used in the next is moved), a `return` or a
//! `break` ends its path, and an assignment to a place initializes it again.

use std::collections::HashMap;

use crate::ast::*;
use crate::diag::{Diagnostic, ErrorCode};
use crate::span::Span;

/// What a use does to its place (the event kinds of `borrowck.rs`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UseKind {
    Move,
    Read,
    /// A call that mutates the place through autoref, or an assignment.
    Mutation,
}

/// The events of one fn, by the span of the use: `(place, kind)` in the order they happened.
pub(crate) type Uses = HashMap<(u32, u32), Vec<(String, UseKind)>>;

#[derive(Clone, Default, PartialEq)]
struct State {
    /// Places that may be moved here, with the span of a move.
    moved: Vec<(String, Span)>,
    /// No path reaches this point (after a `return` or a `break`).
    dead: bool,
}

impl State {
    fn join(&mut self, o: &State) {
        if o.dead {
            return;
        }
        if self.dead {
            *self = o.clone();
            return;
        }
        for m in &o.moved {
            if !self.moved.iter().any(|x| x.0 == m.0) {
                self.moved.push(m.clone());
            }
        }
    }

    /// The place is initialized again: it and every field of it hold a value.
    fn init(&mut self, place: &str) {
        let pre = format!("{place}.");
        self.moved.retain(|(m, _)| m != place && !m.starts_with(&pre));
    }
}

struct Flow<'a> {
    uses: &'a Uses,
    st: State,
    /// The states that leave the innermost loops by `break`.
    breaks: Vec<State>,
    diags: Vec<Diagnostic>,
    /// Per span, how many of its events were replayed: the desugaring reuses spans (the
    /// `enum_take(t, i)` of an arm has the scrutinee's), and each node takes the next one, in the
    /// order the borrow checker walked them.
    cursor: HashMap<(u32, u32), usize>,
}

/// The `E_MOVED` diagnostics of `f`, given the uses the borrow checker recorded.
pub(crate) fn check(f: &FnDef, uses: &Uses) -> Vec<Diagnostic> {
    let mut fl = Flow { uses, st: State::default(), breaks: Vec::new(), diags: Vec::new(), cursor: HashMap::new() };
    fl.block(&f.body);
    fl.diags.sort_by_key(|d| (d.span.start, d.span.end));
    fl.diags.dedup_by_key(|d| (d.span.start, d.span.end));
    fl.diags
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
}

impl Flow<'_> {
    fn check_use(&mut self, place: &str, span: Span) {
        if self.st.dead {
            return;
        }
        if let Some((m, at)) = self.st.moved.iter().find(|(m, _)| overlaps(m, place)) {
            let msg = if m == place {
                format!("use of moved value `{place}` (moved at line {})", at.line)
            } else {
                format!("use of `{place}`, whose `{m}` was moved at line {}", at.line)
            };
            self.diags.push(Diagnostic::new(ErrorCode::EMoved, msg, span));
        }
    }

    /// The next event recorded at `span`.
    fn next_use(&mut self, span: Span) -> Option<(String, UseKind)> {
        let key = (span.start, span.end);
        let evs = self.uses.get(&key)?;
        let i = self.cursor.entry(key).or_insert(0);
        let ev = evs.get(*i).cloned();
        *i += 1;
        ev
    }

    fn apply(&mut self, span: Span) {
        let Some((place, kind)) = self.next_use(span) else { return };
        self.check_use(&place, span);
        if kind == UseKind::Move && !self.st.dead && !self.st.moved.iter().any(|(m, _)| *m == place) {
            self.st.moved.push((place, span));
        }
    }

    fn block(&mut self, b: &Block) {
        for st in &b.stmts {
            self.stmt(st);
        }
        if let Some(t) = &b.tail {
            self.expr(t);
        }
    }

    fn stmt(&mut self, st: &Stmt) {
        match st {
            Stmt::InlineFor { .. } | Stmt::For { .. } | Stmt::Parallel { .. } => {}
            Stmt::Let { name, init, .. } => {
                self.expr(init);
                self.st.init(name);
            }
            Stmt::Assign { target, value, .. } => {
                self.expr(value);
                match target {
                    Expr::Ident { name, .. } => self.st.init(name),
                    Expr::Field { .. } => {
                        if let Some(p) = place_of(target) {
                            self.st.init(&p);
                        }
                    }
                    _ => self.expr(target),
                }
            }
            Stmt::Expr(e) => self.expr(e),
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.expr(v);
                }
                self.st.dead = true;
            }
            Stmt::Break { .. } => {
                let s = self.st.clone();
                if let Some(b) = self.breaks.last_mut() {
                    b.join(&s);
                }
                self.st.dead = true;
            }
            Stmt::While { cond, body, .. } => {
                // The entry of each iteration: what comes in, joined with what the back edge
                // brings, until it does not grow.
                let mut entry = self.st.clone();
                let mut exit;
                let mut rounds = 0;
                let cursor = self.cursor.clone();
                loop {
                    self.cursor = cursor.clone();
                    self.st = entry.clone();
                    self.expr(cond);
                    exit = self.st.clone();
                    self.breaks.push(State { moved: Vec::new(), dead: true });
                    self.block(body);
                    let brk = self.breaks.pop().unwrap_or_default();
                    exit.join(&brk);
                    let mut next = entry.clone();
                    next.join(&self.st);
                    rounds += 1;
                    if next == entry || rounds > 8 {
                        break;
                    }
                    entry = next;
                }
                self.st = exit;
            }
        }
    }

    fn branches(&mut self, before: &State, outs: Vec<State>) {
        let mut acc = State { moved: Vec::new(), dead: true };
        for o in &outs {
            acc.join(o);
        }
        if outs.is_empty() {
            acc = before.clone();
        }
        self.st = acc;
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => {}
            Expr::Ident { span, .. } => self.apply(*span),
            Expr::Field { base, span, .. } => {
                if self.uses.contains_key(&(span.start, span.end)) {
                    self.apply(*span);
                } else {
                    self.expr(base);
                }
            }
            Expr::Unary { op, expr, span } => match op {
                UnOp::Ref | UnOp::RefMut => match place_of(expr) {
                    // A loan of a moved place reads it.
                    Some(p) => self.check_use(&p, *span),
                    None => self.expr(expr),
                },
                _ => self.expr(expr),
            },
            Expr::Call { func, args, span, .. } => {
                if !matches!(func.as_ref(), Expr::Ident { .. }) {
                    self.expr(func);
                }
                for a in args {
                    self.expr(a);
                }
                // The receiver an autoref call mutates (`xs.push(v)`), after the arguments.
                self.apply(Span { start: span.end, end: span.end, ..*span });
            }
            Expr::Binary { op, left, right, .. } => {
                self.expr(left);
                if matches!(op, BinOp::And | BinOp::Or) {
                    let before = self.st.clone();
                    self.expr(right);
                    self.st.join(&before);
                } else {
                    self.expr(right);
                }
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                let mut before = self.st.clone();
                let mut outs = Vec::new();
                self.block(then_block);
                outs.push(std::mem::replace(&mut self.st, before.clone()));
                for el in elsifs {
                    self.expr(&el.cond);
                    // The next condition runs on the path where the earlier ones were false.
                    before = self.st.clone();
                    self.block(&el.body);
                    outs.push(std::mem::replace(&mut self.st, before.clone()));
                }
                match else_block {
                    Some(b) => {
                        self.block(b);
                        outs.push(self.st.clone());
                    }
                    None => outs.push(before.clone()),
                }
                self.branches(&before, outs);
            }
            Expr::Match { scrutinee, arms, .. } => {
                // A place the `match` moves moves in the arms that bind a payload, as Rust moves
                // it by the binding: an arm that binds nothing leaves it whole. The move counts
                // at the end of the arm, after the `enum_take` the desugaring left in it.
                let sp = scrutinee.span();
                let mut moving = Vec::new();
                if place_of(scrutinee).is_some() {
                    if let Some((p, k)) = self.next_use(sp) {
                        self.check_use(&p, sp);
                        if k == UseKind::Move {
                            moving.push(p);
                        }
                    }
                } else {
                    self.expr(scrutinee);
                }
                let before = self.st.clone();
                let mut outs = Vec::new();
                for a in arms {
                    self.st = before.clone();
                    let mut names = Vec::new();
                    pattern_names(&a.pattern, &mut names);
                    for n in &names {
                        self.st.init(n);
                    }
                    self.expr(&a.body);
                    if !names.is_empty() && !self.st.dead {
                        for p in &moving {
                            if !self.st.moved.iter().any(|(m, _)| m == p) {
                                self.st.moved.push((p.clone(), sp));
                            }
                        }
                    }
                    outs.push(self.st.clone());
                }
                self.branches(&before, outs);
            }
            Expr::Block(b) | Expr::On { body: b, .. } => self.block(b),
            Expr::To { expr, .. } | Expr::Try { expr, .. } => self.expr(expr),
            Expr::TensorLit { rows, .. } => {
                for row in rows {
                    for c in row {
                        self.expr(c);
                    }
                }
            }
            // A lambda's body runs where it is called.
            Expr::Lambda { .. } => {}
        }
    }
}

fn place_of(e: &Expr) -> Option<String> {
    match e {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Field { base, field, .. } => place_of(base).map(|p| format!("{p}.{field}")),
        _ => None,
    }
}

fn pattern_names(p: &Pattern, out: &mut Vec<String>) {
    match p {
        Pattern::Ident(n, _) => out.push(n.clone()),
        Pattern::Variant { args, .. } => {
            for a in args {
                pattern_names(a, out);
            }
        }
        _ => {}
    }
}
