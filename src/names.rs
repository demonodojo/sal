// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! A name is declared once where it is declared (SPEC «Módulos»): the items of a module, the
//! fields of a struct, the variants of an enum and the parameters of a fn; and no type takes the
//! name of a built-in one. Runs right after the parse. Mirror: `selfhost/front/names.sal`.

use std::collections::HashSet;

use crate::ast::{Item, Program};
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::span::Span;

const BUILTIN_TYPES: &[&str] = &[
    "Int", "Float", "Bool", "String", "Symbol", "Unit", "List", "Dict", "Bytes", "Tensor", "Thread", "Semaphore",
    "Mutex", "Channel", "any",
];

pub(crate) fn check(prog: &Program) -> DiagResult<()> {
    let mut items = HashSet::new();
    for item in &prog.items {
        let (name, span, is_type) = match item {
            Item::Fn(f) => (&f.name, f.span, false),
            Item::Const(c) => (&c.name, c.span, false),
            Item::Struct(s) => (&s.name, s.span, true),
            Item::Enum(e) => (&e.name, e.span, true),
            Item::Frame(f) => (&f.name, f.span, true),
            Item::Import(_) | Item::Protocol(_) | Item::Impl(_) => continue,
        };
        if is_type && BUILTIN_TYPES.contains(&name.as_str()) {
            return fail(format!("`{name}` is a built-in type"), span);
        }
        // The methods of a type are `methods::desugar_method_defs`'s: two types share `len`.
        let method = matches!(item, Item::Fn(f) if f.receiver.is_some());
        if !method && !items.insert(name.as_str()) {
            return fail(format!("`{name}` is defined twice"), span);
        }
        match item {
            Item::Fn(f) => once(f.params.iter().map(|p| (p.name.as_str(), p.span)), "parameter", name)?,
            Item::Struct(s) => once(s.fields.iter().map(|x| (x.name.as_str(), x.span)), "field", name)?,
            Item::Enum(e) => once(e.variants.iter().map(|v| (v.name.as_str(), v.span)), "variant", name)?,
            Item::Frame(f) => once(f.columns.iter().map(|c| (c.name.as_str(), c.span)), "field", name)?,
            _ => {}
        }
    }
    Ok(())
}

fn once<'a>(names: impl Iterator<Item = (&'a str, Span)>, what: &str, owner: &str) -> DiagResult<()> {
    let mut seen = HashSet::new();
    for (name, span) in names {
        if name != "_" && !seen.insert(name) {
            return fail(format!("`{owner}` has two {what}s `{name}`"), span);
        }
    }
    Ok(())
}

fn fail(message: String, span: Span) -> DiagResult<()> {
    Err(vec![Diagnostic::new(ErrorCode::EType, message, span)])
}
