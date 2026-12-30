use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diag::{Diagnostic, ErrorCode, DiagResult};
use crate::effects::{expr_uses_alloc, fn_body_uses_alloc};
use crate::string_expr::StringEnv;

pub fn is_stack_type(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    is_stack_type_rec(ty, structs, &mut HashSet::new())
}

fn is_stack_type_rec(
    ty: &Type,
    structs: &HashMap<String, StructDef>,
    visiting: &mut HashSet<String>,
) -> bool {
    match ty {
        Type::Qualified { name, args, .. } | Type::Named { name, args, .. } => {
            if !args.is_empty() {
                return false;
            }
            match name.as_str() {
                "Int" | "Float" | "Bool" | "Unit" | "Symbol" => true,
                "String" | "List" | "Dict" | "Tensor" | "any" => false,
                _ => {
                    if !visiting.insert(name.clone()) {
                        return false;
                    }
                    // Releasing a struct with `Drop` runs user code: it is not a stack type
                    // (subplan 20, D2).
                    let ok = structs.get(name).is_some_and(|def| {
                        !def.has_drop()
                            && def
                                .fields
                                .iter()
                                .all(|f| is_stack_type_rec(&f.ty, structs, visiting))
                    });
                    visiting.remove(name);
                    ok
                }
            }
        }
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
        Type::Ref { .. } => true,
    }
}

pub fn type_uses_heap(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    !is_stack_type(ty, structs)
}

pub fn layout_c_field_ok(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. }
            if args.is_empty() && matches!(name.as_str(), "Int" | "Float" | "Bool")
    )
}

pub fn check_layout_structs(prog: &Program) -> DiagResult<()> {
    for item in &prog.items {
        if let Item::Struct(s) = item {
            if !s.layout_c {
                continue;
            }
            for f in &s.fields {
                if !layout_c_field_ok(&f.ty) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        "@layout(c) struct fields must be Int, Float or Bool",
                        f.span,
                    )]);
                }
            }
        }
    }
    Ok(())
}

/// `@stack let` must bind a stack type and must not allocate to build it.
pub fn check_stack_lets(prog: &Program, env: &StringEnv) -> DiagResult<()> {
    let structs = collect_structs(prog);
    for item in &prog.items {
        if let Item::Fn(f) = item {
            check_block_stack_lets(&f.body, &structs, env)?;
        }
    }
    Ok(())
}

fn check_block_stack_lets(
    b: &Block,
    structs: &HashMap<String, StructDef>,
    env: &StringEnv,
) -> DiagResult<()> {
    for st in &b.stmts {
        match st {
            Stmt::Let { name, ty, init, stack: true, span, .. } => {
                // The written type, or the one infer gave the value (SPEC «Atributos»: the type
                // is a stack type, which a struct with `Drop` is not).
                let sp = init.span();
                let inferred = env.types.get(&(sp.start, sp.end));
                let heap_ty = ty.as_ref().or(inferred).is_some_and(|t| type_uses_heap(t, structs));
                if heap_ty || expr_uses_alloc(init, env) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("@stack `{name}` cannot hold a heap value"),
                        *span,
                    )]);
                }
            }
            Stmt::While { body, .. } => check_block_stack_lets(body, structs, env)?,
            _ => {}
        }
    }
    Ok(())
}

pub fn check_arena_fns(prog: &Program) -> DiagResult<()> {
    let structs = collect_structs(prog);
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        if f.arena && f.no_heap {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                "@arena function cannot be @no_heap",
                f.span,
            )]);
        }
        if f.arena && type_uses_heap(&f.ret, &structs) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                "@arena function cannot return a heap type",
                f.span,
            )]);
        }
        // What an @arena fn stores in a `&mut List`/`&mut Dict` parameter is deep-copied out
        // of its pages: a copy of a value with `Drop` would release twice (subplan 20, D9).
        if f.arena {
            if let Some(p) = f.params.iter().find(|p| matches!(&p.ty, Type::Ref { mutable: true, inner, .. }
                if matches!(inner.as_ref(), Type::Named { name, args, .. }
                    if matches!(name.as_str(), "List" | "Dict") && args.iter().any(|a| holds_drop(a, &structs, &mut Vec::new())))))
            {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    "@arena function cannot store values with `Drop` in a parameter",
                    p.span,
                )]);
            }
        }
        // SPEC «Hilos»: what a thread receives must outlive the arena's pages.
        if f.arena {
            if let Some(at) = spawn_span(&f.body) {
                return Err(vec![Diagnostic::new(ErrorCode::EType, "@arena function cannot start a thread", at)]);
            }
        }
    }
    Ok(())
}

/// Whether `ty` holds a struct with `Drop` (itself, a field or a container element).
fn holds_drop(ty: &Type, structs: &HashMap<String, StructDef>, seen: &mut Vec<String>) -> bool {
    let (Type::Named { name, args, .. } | Type::Qualified { name, args, .. }) = ty else { return false };
    if args.iter().any(|a| holds_drop(a, structs, seen)) {
        return true;
    }
    if seen.contains(name) {
        return false;
    }
    seen.push(name.clone());
    let found = structs.get(name).is_some_and(|d| d.has_drop() || d.fields.iter().any(|f| holds_drop(&f.ty, structs, seen)));
    seen.pop();
    found
}

/// The span of a `Thread.spawn` (already `thread_spawn(…)`) in `b`, if any.
fn spawn_span(b: &Block) -> Option<crate::span::Span> {
    let mut found = None;
    let mut body = b.clone();
    crate::specialize::walk_block(
        &mut body,
        &mut |e: &mut Expr| {
            if let Expr::Call { func, span, .. } = e {
                if found.is_none() && matches!(func.as_ref(), Expr::Ident { name, .. } if name == "thread_spawn") {
                    found = Some(*span);
                }
            }
        },
        &mut |_s: &mut Stmt| {},
    );
    found
}

pub fn check_no_heap_fns(prog: &Program, env: &StringEnv) -> DiagResult<()> {
    let structs = collect_structs(prog);
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        if !f.no_heap {
            continue;
        }
        if type_uses_heap(&f.ret, &structs) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                "@no_heap function cannot return a heap type",
                f.span,
            )]);
        }
        for p in &f.params {
            if type_uses_heap(&p.ty, &structs) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("@no_heap function cannot take heap parameter `{}`", p.name),
                    p.span,
                )]);
            }
        }
        if fn_body_uses_alloc(f, env) {
            return Err(vec![Diagnostic::new(
                ErrorCode::EType,
                "@no_heap function body cannot allocate",
                f.span,
            )]);
        }
        check_block_no_heap_types(&f.body, &structs)?;
    }
    Ok(())
}

fn check_block_no_heap_types(b: &Block, structs: &HashMap<String, StructDef>) -> DiagResult<()> {
    for st in &b.stmts {
        match st {
            Stmt::Let { ty: Some(t), span, .. } if type_uses_heap(t, structs) => {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    "@no_heap function cannot bind a heap type",
                    *span,
                )]);
            }
            Stmt::While { body, .. } => check_block_no_heap_types(body, structs)?,
            _ => {}
        }
    }
    Ok(())
}

fn collect_structs(prog: &Program) -> HashMap<String, StructDef> {
    let mut m = HashMap::new();
    for item in &prog.items {
        if let Item::Struct(s) = item {
            m.insert(s.name.clone(), s.clone());
        }
    }
    m
}
