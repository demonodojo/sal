//! Símbolos (`:nombre`, subplan 19): the closed table of a program.
//!
//! A symbol is the address of the rodata global `sal.sym.<hex>` (see `llvm::symbol_global`),
//! which every module that writes it emits as `linkonce_odr`. `Symbol.from(&s)` looks a name
//! up in the table of every symbol the program writes; only the root module sees the whole
//! graph, so it is the one that emits that table (`LlvmOptions::program_symbols`).
use std::collections::BTreeSet;

use crate::ast::*;

/// The names of every symbol written in `progs`: literals (the parser's `__symbol("…")`),
/// `match` patterns and constants, in function bodies, provided protocol bodies and constants.
pub fn program_symbols(progs: &[&Program]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for prog in progs {
        for item in &prog.items {
            match item {
                Item::Fn(f) => {
                    let mut body = f.body.clone();
                    collect_block(&mut body, &mut out);
                }
                Item::Protocol(p) => {
                    for m in &p.methods {
                        if let Some(b) = &m.body {
                            let mut body = b.clone();
                            collect_block(&mut body, &mut out);
                        }
                    }
                }
                Item::Const(c) => {
                    let mut value = c.value.clone();
                    crate::specialize::walk_expr(&mut value, &mut |e| note_expr(e, &mut out), &mut |_| {});
                }
                _ => {}
            }
        }
    }
    out
}

fn collect_block(b: &mut Block, out: &mut BTreeSet<String>) {
    crate::specialize::walk_block(b, &mut |e| note_expr(e, out), &mut |_| {});
}

fn note_expr(e: &Expr, out: &mut BTreeSet<String>) {
    match e {
        Expr::Call { func, args, .. } => {
            if let (Expr::Ident { name, .. }, [Expr::String { value, .. }]) = (func.as_ref(), args.as_slice()) {
                if name == "__symbol" {
                    out.insert(value.clone());
                }
            }
        }
        Expr::Match { arms, .. } => {
            for arm in arms {
                note_pattern(&arm.pattern, out);
            }
        }
        _ => {}
    }
}

fn note_pattern(p: &Pattern, out: &mut BTreeSet<String>) {
    match p {
        Pattern::Symbol(name, _) => {
            out.insert(name.clone());
        }
        Pattern::Variant { args, .. } => {
            for a in args {
                note_pattern(a, out);
            }
        }
        _ => {}
    }
}
