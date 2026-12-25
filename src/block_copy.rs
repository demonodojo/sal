// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! The copies of a `Copy` struct that lives in a block (SPEC «Memoria»: a `Copy` value is copied
//! where it is used by value).
//!
//! A flat struct of two or more fields is normally kept in registers and copied by reading its
//! fields. One that some fn returns by reference, or that some struct holds by reference, stays a
//! heap block (`scalarize::stays_block`): there, `q = o.p` would name the block of `o`, and both
//! would release it. This pass writes the copy (`struct_clone`) at each use by value, so every
//! name, field and element owns its own block. It runs first in `drops::desugar_moves`.
//!
//! A user fn borrows its by-value arguments (the caller releases them), so a call copies nothing;
//! a parameter that the body writes is copied on entry instead.
//!
//! Mirror: selfhost/ir/block_copy.sal.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::span::Span;

type Types = HashMap<(u32, u32), Type>;

thread_local! {
    /// The `Copy` structs of the module graph that stay blocks, set by `copy_blocks`.
    static BLOCKS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
}

/// Whether `ty` is, by value, a `Copy` struct that lives in a block.
pub fn is_block(ty: &Type) -> bool {
    matches!(ty, Type::Named { name, args, .. } if args.is_empty() && BLOCKS.with(|b| b.borrow().contains(name)))
}

struct Copies<'a> {
    types: &'a Types,
    user_fns: HashSet<String>,
}

/// Whether `name` is a `Copy` struct of two or more fields that lives in a heap block.
pub fn is_copy_block(name: &str, structs: &HashMap<String, StructDef>) -> bool {
    let named = Type::Named { name: name.to_string(), args: vec![], span: Default::default() };
    structs.get(name).is_some_and(|sd| sd.type_params.is_empty() && sd.fields.len() > 1 && !sd.frame)
        && crate::scalarize::agg_struct(&named, structs).is_none()
        && crate::ownership::is_copy_type_ext(&named, structs)
}

pub fn copy_blocks(prog: &mut Program, types: &Types, structs: &HashMap<String, StructDef>, callees: &[&FnDef]) {
    let blocks: HashSet<String> = structs.keys().filter(|n| is_copy_block(n, structs)).cloned().collect();
    let none = blocks.is_empty();
    BLOCKS.with(|b| *b.borrow_mut() = blocks);
    if none {
        return;
    }
    let user_fns = prog
        .items
        .iter()
        .filter_map(|i| if let Item::Fn(f) = i { Some(f.name.clone()) } else { None })
        .chain(callees.iter().map(|f| f.name.clone()))
        .collect();
    let cx = Copies { types, user_fns };
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            cx.fn_def(f);
        }
    }
}

/// A struct or variant constructor, or a builtin that stores its argument.
fn keeps_args(callee: &str) -> bool {
    matches!(
        callee,
        "list_push" | "list_set" | "dict_put" | "dict_get_or" | "dict_pop_or" | "dict_setdefault" | "chan_send" | "mutex_new"
    ) || callee.rsplit("__").next().is_some_and(|n| n.starts_with(|c: char| c.is_ascii_uppercase()))
}

fn is_place(e: &Expr) -> bool {
    matches!(e, Expr::Ident { .. } | Expr::Field { .. } | Expr::Unary { op: UnOp::Deref, .. })
}

fn root_name(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident { name, .. } => Some(name),
        Expr::Field { base, .. } => root_name(base),
        _ => None,
    }
}

impl Copies<'_> {
    /// `e` stands where a value is taken: a place of a block struct becomes its copy.
    fn take(&self, e: &mut Expr) {
        match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                self.take_tail(then_block);
                for ei in elsifs {
                    self.take_tail(&mut ei.body);
                }
                if let Some(b) = else_block {
                    self.take_tail(b);
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms {
                    self.take(&mut a.body);
                }
            }
            Expr::Block(b) => self.take_tail(b),
            _ if is_place(e) => {
                let span = e.span();
                if self.types.get(&(span.start, span.end)).is_some_and(|t| is_block(t)) {
                    *e = clone_of(e.clone(), span);
                }
            }
            _ => {}
        }
    }

    fn take_tail(&self, b: &mut Block) {
        if let Some(t) = &mut b.tail {
            self.take(t);
        }
    }

    fn fn_def(&self, f: &mut FnDef) {
        let by_value = is_block(&f.ret);
        crate::specialize::walk_block(
            &mut f.body,
            &mut |e| {
                if let Expr::Call { func, args, .. } = e {
                    let Expr::Ident { name, .. } = func.as_ref() else { return };
                    if !self.user_fns.contains(name) && keeps_args(name) {
                        args.iter_mut().for_each(|a| self.take(a));
                    }
                }
            },
            &mut |st| match st {
                Stmt::Let { ty, init, .. } if !matches!(ty, Some(Type::Ref { .. })) => self.take(init),
                Stmt::Assign { value, .. } => self.take(value),
                Stmt::Return { value: Some(v), .. } if by_value => self.take(v),
                _ => {}
            },
        );
        if by_value {
            self.take_tail(&mut f.body);
        }
        self.own_written_params(f);
    }

    /// `fn f(p: P)` that writes `p`: the body works on a copy, the argument stays the caller's.
    fn own_written_params(&self, f: &mut FnDef) {
        let names: HashSet<String> = f.params.iter().filter(|p| is_block(&p.ty)).map(|p| p.name.clone()).collect();
        if names.is_empty() {
            return;
        }
        // Where each written parameter is first written: the span its copy is typed by.
        let written = std::cell::RefCell::new(HashMap::<String, Span>::new());
        let note = |target: &Expr| {
            let mut root = target;
            while let Expr::Field { base, .. } = root {
                root = base;
            }
            if let Some(n) = root_name(root).filter(|n| names.contains(*n)) {
                written.borrow_mut().entry(n.to_string()).or_insert(root.span());
            }
        };
        crate::specialize::walk_block(
            &mut f.body,
            &mut |e| {
                if let Expr::Unary { op: UnOp::RefMut, expr, .. } = e {
                    note(expr);
                }
            },
            &mut |st| {
                if let Stmt::Assign { target, .. } = st {
                    note(target);
                }
            },
        );
        let written = written.into_inner();
        let mut copies = Vec::new();
        for p in &mut f.params {
            let Some(span) = written.get(&p.name) else { continue };
            let arg = format!("{}__arg", p.name);
            copies.push(Stmt::Let {
                name: std::mem::replace(&mut p.name, arg.clone()),
                ty: Some(p.ty.clone()),
                init: clone_of(Expr::Ident { name: arg, span: *span }, *span),
                frozen: false,
                stack: false,
                span: p.span,
            });
        }
        f.body.stmts.splice(0..0, copies);
    }
}

/// The type argument of a copy this pass writes. The program did not ask for it, so it is not an
/// `alloc` of the fn that holds it (SPEC «Efectos»): where the struct lives is not its business.
const IMPLICIT: &str = "$copy";

/// Whether the `struct_clone` with these type arguments is one this pass wrote.
pub fn is_implicit(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, .. })] if name == IMPLICIT)
}

fn clone_of(e: Expr, span: Span) -> Expr {
    Expr::Call {
        func: Box::new(Expr::Ident { name: "struct_clone".into(), span }),
        type_args: vec![TypeArg::Type(Type::Named { name: IMPLICIT.into(), args: vec![], span })],
        args: vec![e],
        span,
    }
}
