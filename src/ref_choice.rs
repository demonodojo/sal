// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! The structs whose `&mut` a program chooses with an `if` or a `match`
//! (`r = if c { &mut p } else { &mut q }`).
//!
//! `r` is the address of one of them, so a struct kept in registers will not do: the write through
//! `r` would reach a copy. They stay heap blocks, as the ones a fn returns by reference
//! (`scalarize::stays_block`). Mirror: selfhost/ir/ref_choice.sal.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::infer::InferOutput;
use crate::modules::ModuleGraph;

/// The `&mut place` that `e` may be worth, when it is an `if` or a `match`.
fn leaves<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    let tail = |b: &'a Block, out: &mut Vec<&'a Expr>| {
        if let Some(t) = &b.tail {
            leaves(t, out);
        }
    };
    match e {
        Expr::If { then_block, elsifs, else_block, .. } => {
            tail(then_block, out);
            elsifs.iter().for_each(|x| tail(&x.body, out));
            if let Some(b) = else_block {
                tail(b, out);
            }
        }
        Expr::Match { arms, .. } => arms.iter().for_each(|a| leaves(&a.body, out)),
        Expr::Block(b) => tail(b, out),
        Expr::Unary { op: UnOp::RefMut, expr, .. } => out.push(expr),
        _ => {}
    }
}

/// The places chosen by reference anywhere in `prog`.
fn chosen(prog: &Program) -> Vec<Expr> {
    let mut found = Vec::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            let mut body = f.body.clone();
            crate::specialize::walk_block(
                &mut body,
                &mut |e| {
                    if matches!(e, Expr::If { .. } | Expr::Match { .. }) {
                        let mut out = Vec::new();
                        leaves(e, &mut out);
                        found.extend(out.into_iter().cloned());
                    }
                },
                &mut |_| {},
            );
        }
    }
    found
}

fn chosen_structs(places: &[Expr], types: &HashMap<(u32, u32), Type>, out: &mut HashSet<String>) {
    for p in places {
        let mut ty = types.get(&(p.span().start, p.span().end));
        while let Some(Type::Ref { inner, .. }) = ty {
            ty = Some(inner);
        }
        if let Some(Type::Named { name, .. }) = ty {
            out.insert(name.clone());
        }
    }
}

/// Records the structs of a single program. Must run before any `agg_struct` of it.
pub fn note_program(prog: &Program, infer: &InferOutput) {
    let places = chosen(prog);
    let mut out = HashSet::new();
    if !places.is_empty() {
        let env = crate::string_expr::StringEnv::from_program(prog).with_infer(infer);
        chosen_structs(&places, &env.types, &mut out);
    }
    crate::scalarize::set_ref_chosen(out);
}

/// Records the structs of a module graph: the layout of a struct is the same in every module.
pub fn note_graph(graph: &ModuleGraph, target: crate::target::Target) {
    let mut out = HashSet::new();
    for m in &graph.order {
        let places = chosen(&m.program);
        if places.is_empty() {
            continue;
        }
        // A module that does not type is reported by the pass that infers it.
        if let Ok(infer) = crate::modules::infer_module(m, graph, target) {
            let env = crate::string_expr::StringEnv::from_program(&m.program).with_infer(&infer);
            chosen_structs(&places, &env.types, &mut out);
        }
    }
    crate::scalarize::set_ref_chosen(out);
}
