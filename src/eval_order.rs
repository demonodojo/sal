// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Evaluation order of the operands beside a hoisted temporary (SPEC «Expresiones»: left to
//! right). `Hoist` (src/drops.rs) binds a temporary ahead of its statement; an operand written
//! before it would then run after it. When that can be told apart, the earlier operand is bound to
//! a local too, in its place. Mirror: `selfhost/ir/eval_order.sal`.

use crate::ast::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

thread_local! {
    /// User fns whose call can be told apart from another by when it runs: they declare an effect
    /// other than `alloc`, or take a `&mut` or a function.
    static OBSERVABLE: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Per user fn, per parameter: `true` for a `&mut T`.
    static MUT_PARAMS: RefCell<HashMap<String, Vec<bool>>> = RefCell::new(HashMap::new());
}

/// Records the facts of the fns a module may call.
pub fn set_fns<'a>(fns: impl Iterator<Item = &'a FnDef>) {
    let mut observable = HashSet::new();
    let mut mut_params = HashMap::new();
    for f in fns {
        let muts: Vec<bool> = f.params.iter().map(|p| matches!(p.ty, Type::Ref { mutable: true, .. })).collect();
        if f.effects.iter().any(|e| *e != Effect::Alloc)
            || muts.contains(&true)
            || f.params.iter().any(|p| matches!(p.ty, Type::Fn { .. }))
        {
            observable.insert(f.name.clone());
        }
        mut_params.insert(f.name.clone(), muts);
    }
    OBSERVABLE.with(|o| *o.borrow_mut() = observable);
    MUT_PARAMS.with(|m| *m.borrow_mut() = mut_params);
}

/// Builtins with an effect other than `alloc` (`scan_expr` in src/effects.rs), and the ones other
/// threads see.
fn observable_builtin(name: &str) -> bool {
    matches!(
        name,
        "load" | "read_file" | "path_readable" | "write_file" | "write_png" | "print_str" | "eprint_str"
            | "copy_file" | "copy_self" | "gated_print_str" | "gated_copy_self" | "clang" | "clang_obj"
            | "link_objs" | "exec_compile" | "gated_exec_compile" | "mkdir_p" | "syscall" | "panic"
            | "dict_at" | "dict_at_mut" | "dict_index" | "dict_pop" | "dict_last_key"
    ) || ["$dict_nested_", "thread_", "chan_", "mutex_", "sem_"].iter().any(|p| name.starts_with(p))
}

/// What running an expression can show or change.
#[derive(Default)]
pub struct Seen {
    observable: bool,
    /// Names it reads or lends.
    names: HashSet<String>,
    /// Names something it calls may change.
    mutated: HashSet<String>,
}

fn root(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident { name, .. } => Some(name),
        Expr::Field { base, .. } => root(base),
        Expr::Unary { op: UnOp::Ref | UnOp::RefMut | UnOp::Deref, expr, .. } => root(expr),
        _ => None,
    }
}

impl Seen {
    fn mutate(&mut self, e: &Expr) {
        if let Some(name) = root(e) {
            self.mutated.insert(name.to_string());
        }
    }

    pub fn stmts(&mut self, stmts: &[Stmt]) {
        for st in stmts {
            match st {
                Stmt::Let { init: e, .. } | Stmt::Expr(e) => self.expr(e),
                Stmt::Assign { target, value, .. } => {
                    self.expr(value);
                    self.expr(target);
                    self.mutate(target);
                }
                Stmt::Return { value, .. } => {
                    self.observable = true;
                    if let Some(v) = value {
                        self.expr(v);
                    }
                }
                Stmt::While { cond, body, .. } => {
                    self.expr(cond);
                    self.block(body);
                }
                _ => {}
            }
        }
    }

    fn block(&mut self, b: &Block) {
        self.stmts(&b.stmts);
        if let Some(t) = &b.tail {
            self.expr(t);
        }
    }

    pub fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Ident { name, .. } => {
                self.names.insert(name.clone());
            }
            Expr::Call { func, args, .. } => {
                if let Expr::Ident { name, .. } = func.as_ref() {
                    self.observable |= observable_builtin(name) || OBSERVABLE.with(|o| o.borrow().contains(name));
                    if crate::ownership::mutates_container(name) || name == "dict_at_mut" {
                        if let Some(a) = args.first() {
                            self.mutate(a);
                        }
                    }
                    let muts = MUT_PARAMS.with(|m| m.borrow().get(name).cloned()).unwrap_or_default();
                    for (a, _) in args.iter().zip(muts).filter(|(_, m)| *m) {
                        self.mutate(a);
                    }
                } else {
                    // A method of `any[P]`: which one runs is not known here.
                    self.observable = true;
                    if let Expr::Field { base, .. } = func.as_ref() {
                        self.mutate(base);
                    }
                    self.expr(func);
                }
                for a in args {
                    self.expr(a);
                }
            }
            Expr::Unary { op, expr, .. } => {
                if *op == UnOp::RefMut {
                    self.mutate(expr);
                }
                self.expr(expr);
            }
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Field { base, .. } => self.expr(base),
            Expr::To { expr, .. } => self.expr(expr),
            // It may leave the fn.
            Expr::Try { expr, .. } => {
                self.observable = true;
                self.expr(expr);
            }
            Expr::Block(b) | Expr::On { body: b, .. } => self.block(b),
            Expr::Match { scrutinee, arms, .. } => {
                self.expr(scrutinee);
                for a in arms {
                    self.expr(&a.body);
                }
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                self.block(then_block);
                for a in elsifs {
                    self.expr(&a.cond);
                    self.block(&a.body);
                }
                if let Some(b) = else_block {
                    self.block(b);
                }
            }
            _ => {}
        }
    }

    pub fn reads(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// Whether running `self` after `later`, instead of before it, can be told apart.
    pub fn must_precede(&self, later: &Seen) -> bool {
        (self.observable && later.observable) || self.names.iter().any(|n| later.mutated.contains(n))
    }
}
