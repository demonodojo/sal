// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Use after move (`E_MOVED`) for `check_borrows`, as Rust's borrow checker finds it: a forward
//! dataflow over the fn of the places that may be moved at each point. The walk of
//! `borrowck.rs` decides which use moves (by type, parameter and builtin) and records it as an
//! event keyed by the span of the use; this pass replays those events in evaluation order. The
//! branches of an `if` / `match` and the right of `&&` / `||` join with a union, a `while` runs to a
//! fixed point (a value moved in one iteration and used in the next is moved), a `return` or a
//! `break` ends its path, and an assignment to a place initializes it again.
//!
//! The same walk keeps the places moved on every path (`must`, joined by intersection) and
//! records the locals that leave their scope moved on some paths only (`cond_moved`): those are
//! the ones `elaborate_drops` releases behind a drop flag; a local moved on every path that
//! reaches the end of its scope is not released there at all, as Rust elaborates its drops.
//! The failure of a `try` is one more way out: a local that still holds its value there (not
//! moved yet, or moved into an argument of a call that will not run) and is moved on the way
//! that goes on is moved on some paths only too.

use std::collections::{HashMap, HashSet};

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
    /// Places moved on every path that reaches this point.
    must: Vec<String>,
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
        self.must.retain(|m| o.must.contains(m));
    }

    fn dead() -> State {
        State { moved: Vec::new(), must: Vec::new(), dead: true }
    }

    fn moves(&mut self, place: &str, span: Span) {
        if self.dead {
            return;
        }
        if !self.moved.iter().any(|(m, _)| m == place) {
            self.moved.push((place.to_string(), span));
        }
        if !self.must.iter().any(|m| m == place) {
            self.must.push(place.to_string());
        }
    }

    /// The whole local `name` is moved on some path here but not on all of them.
    fn maybe_only(&self, name: &str) -> bool {
        !self.dead && self.moved.iter().any(|(m, _)| m == name) && !self.must.iter().any(|m| m == name)
    }

    /// The place is initialized again: it and every field of it hold a value.
    fn init(&mut self, place: &str) {
        let pre = format!("{place}.");
        self.moved.retain(|(m, _)| m != place && !m.starts_with(&pre));
        self.must.retain(|m| m != place && !m.starts_with(&pre));
    }
}

struct Flow<'a> {
    uses: &'a Uses,
    /// Follow the flag of a rewritten `break` (`__brkN`, `loops.rs`) as the `break` it was:
    /// `__brkN = 1` leaves the loop, and `if __brkN == 0` always runs. The releases go by the
    /// rewritten body, whose paths all reach the end of each block, so `exits` does not.
    breaks_leave: bool,
    st: State,
    /// The states that leave the innermost loops by `break`.
    breaks: Vec<State>,
    diags: Vec<Diagnostic>,
    /// Per span, how many of its events were replayed: the desugaring reuses spans (the
    /// `enum_take(t, i)` of an arm has the scrutinee's), and each node takes the next one, in the
    /// order the borrow checker walked them.
    cursor: HashMap<(u32, u32), usize>,
    /// Whole locals that leave their scope (or are bound again) moved on some paths only.
    cond_moved: HashSet<String>,
    /// The locals each open block binds, innermost last.
    scopes: Vec<Vec<String>>,
    /// Whole locals moved into an argument of a call whose arguments are still being evaluated:
    /// the call has not run, so a `try` that fails there leaves them with their owner.
    pending: Vec<String>,
    /// Locals that hold their value where a `try` fails, since their last binding.
    exit_alive: HashSet<String>,
    /// Whole locals (parameters included) that some way out of their scope leaves not moved for
    /// sure: the ones not here and moved are moved on every path, and Rust elides their drop.
    exit_live: HashSet<String>,
    /// Per `return` and failing `try` (its span), the locals bound there that no path to it has
    /// moved: they still own their value, whatever moves them elsewhere.
    owned_at: OwnedAt,
}

/// The locals each way out of a fn leaves owned, by the span of the `return` or `try`.
pub(crate) type OwnedAt = HashMap<(u32, u32), HashSet<String>>;

/// What the walk of a fn says about the ways out of its scopes.
pub(crate) struct Exits {
    /// The locals that leave their scope moved on some paths only.
    pub cond_moved: HashSet<String>,
    /// Those that some way out leaves not moved for sure.
    pub exit_live: HashSet<String>,
    pub owned_at: OwnedAt,
}

/// The `E_MOVED` diagnostics of `f`, given the uses the borrow checker recorded.
pub(crate) fn check(f: &FnDef, uses: &Uses) -> Vec<Diagnostic> {
    run(f, uses, true).diags
}

/// How the locals of `f` leave their scopes.
pub(crate) fn exits(f: &FnDef, uses: &Uses) -> Exits {
    let fl = run(f, uses, false);
    Exits { cond_moved: fl.cond_moved, exit_live: fl.exit_live, owned_at: fl.owned_at }
}

/// The flag `loops.rs` gives a loop with a `break`.
fn is_break_flag(name: &str) -> bool {
    name.strip_prefix("__brk").is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// `__brkN == 0`.
fn is_flag_clear(e: &Expr) -> bool {
    matches!(e, Expr::Binary { op: BinOp::Eq, left, right, .. }
        if matches!(left.as_ref(), Expr::Ident { name, .. } if is_break_flag(name))
            && matches!(right.as_ref(), Expr::Int { value: 0, .. }))
}

fn run<'a>(f: &FnDef, uses: &'a Uses, breaks_leave: bool) -> Flow<'a> {
    let mut fl = Flow {
        uses,
        breaks_leave,
        st: State::default(),
        breaks: Vec::new(),
        diags: Vec::new(),
        cursor: HashMap::new(),
        cond_moved: HashSet::new(),
        scopes: Vec::new(),
        pending: Vec::new(),
        exit_alive: HashSet::new(),
        exit_live: HashSet::new(),
        owned_at: HashMap::new(),
    };
    // The parameters are in scope until the fn ends.
    fl.scopes.push(f.params.iter().map(|p| p.name.clone()).collect());
    fl.block(&f.body);
    fl.exit_all();
    fl.diags.sort_by_key(|d| (d.span.start, d.span.end));
    fl.diags.dedup_by_key(|d| (d.span.start, d.span.end));
    fl
}

// A disjoint compiler-only place namespace: taking a slot does not move
// the scalar backing identity. A dynamic index is the synthetic root,
// overlapping every slot; a literal store cannot clear that root.
fn array_place(storage: &str) -> String {
    format!("$array_slots.{storage}")
}

fn array_slot(storage: &str, index: &Expr) -> (String, bool) {
    let root = array_place(storage);
    if let Expr::Int { value, .. } = index {
        return (format!("{root}.{value}"), true);
    }
    (root, false)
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
        if kind == UseKind::Move {
            self.st.moves(&place, span);
        }
    }

    /// Every whole local moved on some paths only, where the path leaves (`return`, `break`,
    /// the end of the fn): it may still own its value there.
    fn exit_all(&mut self) {
        if self.st.dead {
            return;
        }
        for (m, _) in &self.st.moved {
            if !m.contains('.') && (!self.st.must.contains(m) || self.exit_alive.contains(m)) {
                self.cond_moved.insert(m.clone());
            }
        }
        for s in &self.scopes {
            for n in s {
                if !self.st.must.contains(n) {
                    self.exit_live.insert(n.clone());
                }
            }
        }
    }

    /// The way out at `span` leaves these locals owned. A loop body is walked until its state does
    /// not grow, so what each round finds is intersected.
    fn note_owned(&mut self, span: Span) {
        if self.st.dead {
            return;
        }
        let moved = &self.st.moved;
        let owned: HashSet<String> = self.scopes.iter().flatten()
            .filter(|n| !moved.iter().any(|(m, _)| m == *n))
            .cloned()
            .collect();
        self.owned_at.entry((span.start, span.end))
            .and_modify(|o| o.retain(|n| owned.contains(n)))
            .or_insert(owned);
    }

    /// `name` goes out of scope, or is bound again, here.
    fn exit(&mut self, name: &str) {
        let moved = !self.st.dead && self.st.moved.iter().any(|(m, _)| m == name);
        if self.st.maybe_only(name) || moved && self.exit_alive.contains(name) {
            self.cond_moved.insert(name.to_string());
        }
        if !self.st.dead && !self.st.must.iter().any(|m| m == name) {
            self.exit_live.insert(name.to_string());
        }
        self.exit_alive.remove(name);
    }

    /// Where a `try` fails: a way out of the fn, with the locals moved into the arguments of the
    /// calls around it still owned (the calls do not run).
    fn try_exit(&mut self, span: Span) {
        if self.st.dead {
            return;
        }
        let saved = self.st.clone();
        for n in &self.pending {
            self.st.init(n);
        }
        self.exit_all();
        self.note_owned(span);
        for s in &self.scopes {
            for n in s {
                if !self.st.moved.iter().any(|(m, _)| m == n) {
                    self.exit_alive.insert(n.clone());
                }
            }
        }
        self.st = saved;
    }

    // Internal operations run after their arguments. They change the
    // slot state, not the ordinary ownership of the Int storage handle.
    // These synthetic places must not participate in drop publication.
    fn array_call(&mut self, func: &Expr, args: &[Expr], span: Span) {
        if !self.breaks_leave || self.st.dead || args.len() != 4 { return; }
        let Expr::Ident { name, .. } = func else { return };
        let Expr::Ident { name: storage, .. } = &args[0] else { return };
        if matches!(name.as_str(), crate::ir::ARRAY_STRING_TAKE | crate::ir::ARRAY_STRING_AT | crate::ir::ARRAY_STRING_AT_MUT) {
            let (place, _) = array_slot(storage, &args[3]);
            self.check_use(&place, span);
            if name == crate::ir::ARRAY_STRING_TAKE {
                self.st.moves(&place, span);
            }
        } else if name == crate::ir::ARRAY_STRING_REPLACE {
            let (place, exact) = array_slot(storage, &args[2]);
            // Replacing an unproven index might initialize any slot,
            // but establishes no particular slot as definitely live.
            if exact { self.st.init(&place); }
        }
    }

    fn block(&mut self, b: &Block) {
        self.scopes.push(Vec::new());
        for st in &b.stmts {
            self.stmt(st);
        }
        if let Some(t) = &b.tail {
            self.expr(t);
        }
        // A local out of scope is gone: nothing after its block can move or use it.
        for n in self.scopes.pop().unwrap_or_default() {
            self.exit(&n);
            self.st.init(&n);
            if self.breaks_leave && n.starts_with("$array_storage_") { self.st.init(&array_place(&n)); }
        }
    }

    fn bind(&mut self, name: &str) {
        // The local belongs to the block that bound it first: an assignment in an inner block
        // writes the outer local, and its old value leaves there.
        if self.scopes.iter().any(|s| s.iter().any(|n| n == name)) {
            self.exit(name);
        } else if let Some(s) = self.scopes.last_mut() {
            s.push(name.to_string());
        }
        self.st.init(name);
    }

    fn stmt(&mut self, st: &Stmt) {
        match st {
            Stmt::InlineFor { .. } | Stmt::For { .. } | Stmt::Parallel { .. } => {}
            Stmt::Let { name, init, .. } => {
                self.expr(init);
                self.bind(name);
                if self.breaks_leave && matches!(init, Expr::Call { func, .. }
                    if matches!(func.as_ref(), Expr::Ident { name, .. } if name == crate::ir::ARRAY_STRING_RESERVE)) {
                    self.st.init(&array_place(name));
                }
            }
            Stmt::Assign { target: Expr::Ident { name, .. }, value: Expr::Int { value: 1, .. }, .. }
                if self.breaks_leave && is_break_flag(name) =>
            {
                let s = self.st.clone();
                if let Some(b) = self.breaks.last_mut() {
                    b.join(&s);
                }
                self.st.dead = true;
            }
            Stmt::Assign { target, value, .. } => {
                self.expr(value);
                match target {
                    Expr::Ident { name, .. } => self.bind(name),
                    Expr::Field { .. } => {
                        if let Some(p) = place_of(target) {
                            self.st.init(&p);
                        }
                    }
                    _ => self.expr(target),
                }
            }
            Stmt::Expr(e) => self.expr(e),
            Stmt::Return { value, span } => {
                if let Some(v) = value {
                    self.expr(v);
                }
                self.exit_all();
                self.note_owned(*span);
                self.st.dead = true;
            }
            Stmt::Break { .. } => {
                self.exit_all();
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
                let cursor = self.cursor.clone();
                loop {
                    self.cursor = cursor.clone();
                    self.st = entry.clone();
                    self.expr(cond);
                    // The flag is clear at the test: the loop ends by its `break`s alone.
                    exit = if self.breaks_leave && is_flag_clear(cond) { State::dead() } else { self.st.clone() };
                    self.breaks.push(State::dead());
                    self.block(body);
                    let brk = self.breaks.pop().unwrap_or_default();
                    exit.join(&brk);
                    let mut next = entry.clone();
                    next.join(&self.st);
                    // Union of finitely many syntactic move sites and
                    // intersection of must facts converge monotonically.
                    if next == entry {
                        break;
                    }
                    entry = next;
                }
                self.st = exit;
            }
        }
    }

    fn branches(&mut self, before: &State, outs: Vec<State>) {
        let mut acc = State::dead();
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
                let mark = self.pending.len();
                for a in args {
                    self.expr(a);
                    if let Expr::Ident { name, .. } = a {
                        if self.st.must.contains(name) && !self.pending.contains(name) {
                            self.pending.push(name.clone());
                        }
                    }
                }
                self.pending.truncate(mark);
                // The receiver an autoref call mutates (`xs.push(v)`), after the arguments.
                self.apply(Span { start: span.end, end: span.end, ..*span });
                self.array_call(func, args, *span);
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
            Expr::If { cond, then_block, else_block: None, .. } if self.breaks_leave && is_flag_clear(cond) => {
                self.block(then_block);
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
                    for n in &names {
                        self.exit(n);
                        self.st.init(n);
                    }
                    if !names.is_empty() {
                        for p in &moving {
                            self.st.moves(p, sp);
                        }
                    }
                    outs.push(self.st.clone());
                }
                self.branches(&before, outs);
            }
            Expr::Block(b) | Expr::On { body: b, .. } => self.block(b),
            Expr::To { expr, .. } => self.expr(expr),
            Expr::Try { expr, span, .. } => {
                self.expr(expr);
                self.try_exit(*span);
            }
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

#[cfg(test)]
mod array_slot_flow_tests {
    use super::*;

    // Test the production dataflow on internal AST, without exposing the
    // internal operations to the source parser or depending on codegen.
    fn diagnostics(body: &str) -> Vec<Diagnostic> {
        let source = format!("fn f(i: Int, b: Bool) -> Int\n{body}\n    0\n");
        let p = crate::parser::parse(&source).unwrap();
        let tree = serde_json::to_string(&p).unwrap()
            .replace("\"slot_reserve\"", "\"$array_string_reserve\"")
            .replace("\"slot_take\"", "\"$array_string_take\"")
            .replace("\"slot_replace\"", "\"$array_string_replace\"")
            .replace("\"storage\"", "\"$array_storage_test\"")
            .replace("\"other\"", "\"$array_storage_other\"");
        let p: Program = serde_json::from_str(&tree).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        // Ordinary scalar/owner events are supplied by borrowck in real
        // compilation; the slot transfer effects are replayed separately.
        check(f, &Uses::new())
    }

    #[test]
    fn exact_slot_moves_and_reinitialization() {
        let head = "    let storage = slot_reserve(2)\n";
        for (body, ok) in [
            ("    slot_take(storage, 2, 2, 0)\n    slot_take(storage, 2, 2, 1)", true),
            ("    slot_take(storage, 2, 2, 0)\n    slot_take(storage, 2, 2, 0)", false),
            ("    slot_take(storage, 2, 2, 0)\n    slot_replace(storage, 2, 0, \"x\")\n    slot_take(storage, 2, 2, 0)", true),
            ("    slot_take(storage, 2, 2, 0)\n    slot_replace(storage, 2, 1, \"x\")\n    slot_take(storage, 2, 2, 0)", false),
            ("    slot_take(storage, 2, 2, i)\n    slot_replace(storage, 2, 0, \"x\")\n    slot_take(storage, 2, 2, 0)", false),
            ("    slot_take(storage, 2, 2, 0)\n    slot_replace(storage, 2, i, \"x\")\n    slot_take(storage, 2, 2, 0)", false),
            ("    slot_take(storage, 2, 2, 0)\n    slot_take(storage, 2, 2, i)", false),
            ("    let other = slot_reserve(2)\n    slot_take(storage, 2, 2, i)\n    slot_take(other, 2, 2, 0)", true),
        ] {
            assert_eq!(diagnostics(&format!("{head}{body}")).is_empty(), ok, "{body}");
        }
    }

    #[test]
    fn branch_join_and_loop_backedge_slot_moves() {
        let head = "    let storage = slot_reserve(2)\n";
        for (body, ok) in [
            ("    if b\n        slot_take(storage, 2, 2, 0)\n    slot_take(storage, 2, 2, 0)", false),
            ("    if b\n        slot_take(storage, 2, 2, 0)\n    else\n        slot_take(storage, 2, 2, 0)\n    slot_replace(storage, 2, 0, \"x\")\n    slot_take(storage, 2, 2, 0)", true),
            ("    if b\n        slot_take(storage, 2, 2, 0)\n        return 0\n    slot_take(storage, 2, 2, 0)", true),
            ("    while b\n        slot_take(storage, 2, 2, 0)", false),
            ("    while b\n        slot_take(storage, 2, 2, 0)\n        slot_replace(storage, 2, 0, \"x\")", true),
            ("    while b\n        slot_take(storage, 2, 2, 0)\n    slot_take(storage, 2, 2, 0)", false),
        ] {
            assert_eq!(diagnostics(&format!("{head}{body}")).is_empty(), ok, "{body}");
        }
        assert!(diagnostics("    while b\n        let storage = slot_reserve(2)\n        slot_take(storage, 2, 2, 0)").is_empty());
    }
}
