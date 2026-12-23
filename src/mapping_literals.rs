//! Contextual mapping literal expansion before ownership/effects and
//! monomorphization. The parser marker must never reach code generation.
use std::collections::HashMap;
use crate::ast::*;
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{infer_program_with_env, TypeEnv};
use crate::parser::MAPPING_LITERAL;
use crate::span::Span;

type ExprTypes = HashMap<(u32, u32), Type>;

fn is_literal(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_LITERAL))
}

fn is_marker(e: &Expr, marker: &str) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == marker))
}

thread_local! {
    /// The map type of each comprehension local (`$comp_*`) of the program being lowered.
    static COMPREHENSIONS: std::cell::RefCell<HashMap<String, Type>> = Default::default();
}

pub(crate) fn has_literals(program: &Program) -> bool {
    program.items.iter().any(|item| {
        let Item::Fn(f) = item else { return false };
        let mut b = f.body.clone();
        let mut found = false;
        crate::specialize::walk_block(&mut b, &mut |e| found |= is_literal(e)
            || is_marker(e, crate::comprehensions::COMP_EMPTY), &mut |_| {});
        found
    })
}

pub(crate) fn lower(program: &mut Program, env: &TypeEnv) -> DiagResult<()> {
    if !has_literals(program) { return Ok(()); }
    let mut preliminary = env.clone();
    preliminary.mapping_syntax = true;
    let inferred = infer_program_with_env(program, &preliminary)?;
    let comprehensions = preliminary.comprehensions.borrow().clone();
    COMPREHENSIONS.with(|c| *c.borrow_mut() = comprehensions);
    let per_fn: HashMap<_, ExprTypes> = inferred.expr_types_by_fn.into_iter()
        .map(|(f, entries)| (f.name, entries.into_iter()
            .map(|e| ((e.span_start, e.span_end), e.ty)).collect()))
        .collect();
    for item in &mut program.items {
        let Item::Fn(f) = item else { continue };
        if let Some(types) = per_fn.get(&f.name) {
            lower_block(&mut f.body, types)?;
        }
    }
    if has_literals(program) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "mapping literal remains in an unsupported expression context", Span::default())]);
    }
    Ok(())
}

fn ident(name: &str, span: Span) -> Expr {
    Expr::Ident { name: name.into(), span }
}

fn call(name: &str, type_args: Vec<TypeArg>, args: Vec<Expr>, span: Span) -> Expr {
    Expr::Call { func: Box::new(ident(name, span)), type_args, args, span }
}

fn binding(name: String, ty: Option<Type>, init: Expr, span: Span) -> Stmt {
    Stmt::Let { name, ty, init, frozen: false, stack: false, span }
}

fn point(span: Span, at: u32) -> Span {
    Span { start: at, end: at, ..span }
}

/// Expand direct literal values to ordinary statements in the containing
/// scope, not an opaque expression block (which would obscure moves/drops).
/// Argument/condition literals are deliberately gated until expression
/// temporaries can be hoisted without changing evaluation order.
fn materialize(e: &mut Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes) -> DiagResult<()> {
    if !is_literal(e) { return visit_expr(e, types); }
    let Expr::Call { args, span, .. } = e else { unreachable!() };
    let span = *span;
    let err = |message: &str| vec![Diagnostic::new(ErrorCode::EType, message, span)];
    let ty = types.get(&(span.start, span.end)).cloned()
        .ok_or_else(|| err("mapping literal has no resolved construction type"))?;
    let Type::Named { name, args: parameters, .. } = &ty else {
        return Err(err("mapping literal requires an owned named builder type"));
    };
    if args.len() % 2 != 0 { return Err(err("invalid mapping literal entries")); }
    let builtin = name == "Dict";
    // '$' is not a SAL identifier character: these temporaries cannot capture
    // or shadow names in the user's program.
    let map = format!("$map_{}_{}", span.start, span.end);
    let generic_args: Vec<TypeArg> = parameters.iter().cloned().map(TypeArg::Type).collect();
    let open = point(span, span.start);
    let empty = if builtin { "dict_new".into() } else { format!("{name}__build_empty") };
    prefix.push(binding(map.clone(), Some(ty.clone()), call(&empty, generic_args.clone(), vec![], open), open));

    for (i, pair) in std::mem::take(args).chunks_exact(2).enumerate() {
        let mut key = pair[0].clone();
        let mut value = pair[1].clone();
        visit_expr(&mut key, types)?;
        let key_span = key.span();
        let value_span = value.span();
        let mut entry_span = Span::merge(key_span, value_span);
        // Shorthand key and value share one source token. The insert call
        // must not overwrite that value's span-keyed type with Unit/Self.
        if entry_span == value_span {
            entry_span.start = entry_span.start.saturating_sub(1);
        }
        // Insertion owns keys. Bind each key once before its value so
        // nested literal construction preserves source evaluation order.
        if !builtin || is_literal(&value) {
            let key_name = format!("{map}_key_{i}");
            prefix.push(binding(key_name.clone(), None, key, key_span));
            let use_span = point(key_span, key_span.end);
            key = ident(&key_name, use_span);
        }
        materialize(&mut value, prefix, types)?;
        let receiver = ident(&map, point(value_span, value_span.end));
        if builtin {
            prefix.push(Stmt::Expr(call("dict_put", vec![], vec![receiver, key, value], entry_span)));
        } else {
            // Ordinary consuming call: all ownership/effect checking happens
            // on the lowered AST, exactly as with a hand-written builder.
            let insert = format!("{name}__build_insert");
            prefix.push(Stmt::Assign {
                target: ident(&map, entry_span),
                value: call(&insert, generic_args.clone(), vec![receiver, key, value], entry_span),
                span: entry_span,
            });
        }
    }
    *e = ident(&map, span);
    Ok(())
}

fn lower_block(block: &mut Block, types: &ExprTypes) -> DiagResult<()> {
    let mut out = Vec::new();
    for mut statement in std::mem::take(&mut block.stmts) {
        match &mut statement {
            Stmt::Let { name, ty, init, .. } if is_marker(init, crate::comprehensions::COMP_EMPTY) => {
                let span = init.span();
                let t = match ty.clone() {
                    Some(t) => t,
                    None => COMPREHENSIONS.with(|c| c.borrow().get(name.as_str()).cloned()).ok_or_else(|| vec![
                        Diagnostic::new(ErrorCode::EType, "dictionary comprehension has no resolved type", span)])?,
                };
                COMPREHENSIONS.with(|c| c.borrow_mut().insert(name.clone(), t.clone()));
                let Type::Named { name: tn, args: parameters, .. } = &t else {
                    return Err(vec![Diagnostic::new(ErrorCode::EType, "dictionary comprehension requires an owned named builder type", span)]);
                };
                let generic_args: Vec<TypeArg> = parameters.iter().cloned().map(TypeArg::Type).collect();
                let empty = if tn == "Dict" { "dict_new".to_string() } else { format!("{tn}__build_empty") };
                *init = call(&empty, generic_args, vec![], span);
                *ty = Some(t);
            }
            Stmt::Expr(e) if is_marker(e, crate::comprehensions::COMP_PUT) => {
                let Expr::Call { args, span, .. } = e else { unreachable!() };
                let span = *span;
                let mut args = std::mem::take(args);
                for a in &mut args { visit_expr(a, types)?; }
                let map = match &args[0] { Expr::Ident { name, .. } => name.clone(), _ => String::new() };
                let t = COMPREHENSIONS.with(|c| c.borrow().get(&map).cloned()).ok_or_else(|| vec![
                    Diagnostic::new(ErrorCode::EType, "dictionary comprehension has no resolved type", span)])?;
                let Type::Named { name: tn, args: parameters, .. } = &t else { unreachable!() };
                if tn == "Dict" {
                    out.push(Stmt::Expr(call("dict_put", vec![], args, span)));
                } else {
                    let generic_args: Vec<TypeArg> = parameters.iter().cloned().map(TypeArg::Type).collect();
                    let target = args[0].clone();
                    out.push(Stmt::Assign {
                        target,
                        value: call(&format!("{tn}__build_insert"), generic_args, args, span),
                        span,
                    });
                }
                continue;
            }
            Stmt::Let { init, .. } => materialize(init, &mut out, types)?,
            Stmt::Assign { target, value, .. } => {
                visit_expr(target, types)?;
                // Restrict expansion to local assignments: arbitrary places
                // require preserving evaluation order of receiver/index.
                if matches!(target, Expr::Ident { .. }) {
                    materialize(value, &mut out, types)?;
                } else {
                    visit_expr(value, types)?;
                }
            }
            Stmt::Return { value: Some(value), .. } => materialize(value, &mut out, types)?,
            Stmt::Expr(e) => visit_expr(e, types)?,
            Stmt::While { cond, body, .. } => {
                visit_expr(cond, types)?;
                lower_block(body, types)?;
            }
            _ => {}
        }
        out.push(statement);
    }
    if let Some(tail) = &mut block.tail {
        materialize(tail, &mut out, types)?;
    }
    block.stmts = out;
    Ok(())
}

fn visit_expr(e: &mut Expr, types: &ExprTypes) -> DiagResult<()> {
    if is_literal(e) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "bind a mapping literal to a local before using it in this expression", e.span())]);
    }
    match e {
        Expr::Call { func, args, .. } => {
            visit_expr(func, types)?;
            for a in args { visit_expr(a, types)?; }
        }
        Expr::Field { base, .. } => visit_expr(base, types)?,
        Expr::Binary { left, right, .. } => {
            visit_expr(left, types)?;
            visit_expr(right, types)?;
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } =>
            visit_expr(expr, types)?,
        Expr::Lambda { body, .. } => visit_expr(body, types)?,
        Expr::Block(b) | Expr::On { body: b, .. } => lower_block(b, types)?,
        Expr::TensorLit { rows, .. } => {
            for row in rows { for c in row { visit_expr(c, types)?; } }
        }
        Expr::Match { scrutinee, arms, .. } => {
            visit_expr(scrutinee, types)?;
            for a in arms { visit_expr(&mut a.body, types)?; }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            visit_expr(cond, types)?;
            lower_block(then_block, types)?;
            for a in elsifs {
                visit_expr(&mut a.cond, types)?;
                lower_block(&mut a.body, types)?;
            }
            if let Some(b) = else_block { lower_block(b, types)?; }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_literal_lowers_to_existing_dict_operations() {
        let mut p = crate::parser::parse("fn main() -> Int ! alloc\n    let d: Dict[String, Int] = {port: 80, port: 42}\n    d.len()\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        assert!(!has_literals(&p));
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert_eq!(f.body.stmts.len(), 4);
        assert!(matches!(&f.body.stmts[0], Stmt::Let { init: Expr::Call { func, .. }, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_new")));
        for s in &f.body.stmts[1..3] {
            assert!(matches!(s, Stmt::Expr(Expr::Call { func, .. })
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_put")));
        }
    }

    #[test]
    fn contextual_immutable_builder_does_not_route_through_dict() {
        let mut p = crate::parser::parse(include_str!("../tests/lang/mapping/literal_custom_frozen_bool_map.sal")).unwrap();
        crate::methods::desugar_method_defs(&mut p).unwrap();
        let env = crate::infer::type_env_of_program(&p);
        crate::protocols::check_program_protocols(&p, &env).unwrap();
        lower(&mut p, &env).unwrap();
        let mut body = p.items.iter().find_map(|i| match i {
            Item::Fn(f) if f.name == "main" => Some(f.body.clone()),
            _ => None,
        }).unwrap();
        let mut calls = Vec::new();
        crate::specialize::walk_block(&mut body, &mut |e| {
            if let Expr::Call { func, .. } = e {
                if let Expr::Ident { name, .. } = func.as_ref() {
                    calls.push(name.clone());
                }
            }
        }, &mut |_| {});
        assert!(calls.iter().any(|n| n == "FrozenBoolMap__build_empty"));
        assert_eq!(calls.iter().filter(|n| n.as_str() == "FrozenBoolMap__build_insert").count(), 2);
        assert!(!calls.iter().any(|n| n == "dict_new" || n == "dict_put"));
    }

    #[test]
    fn empty_without_context_is_rejected() {
        let mut p = crate::parser::parse("fn main() -> Int ! alloc\n    d = {}\n    0\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        assert!(lower(&mut p, &env).is_err());
    }
}
