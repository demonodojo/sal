//! Contextual mapping literal expansion before ownership/effects and
//! monomorphization. The parser marker must never reach code generation.
use std::collections::HashMap;
use crate::ast::*;
use crate::comprehensions::{names_read, touches};
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{infer_program_with_env, TypeEnv};
use crate::parser::MAPPING_LITERAL;
use crate::span::Span;

type ExprTypes = HashMap<(u32, u32), Type>;

fn is_literal(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_LITERAL || name == crate::parser::SEQUENCE_LITERAL))
}

fn is_marker(e: &Expr, marker: &str) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == marker))
}

thread_local! {
    /// The map type of each comprehension local (`$comp_*`) of the program being lowered.
    static COMPREHENSIONS: std::cell::RefCell<HashMap<String, Type>> = Default::default();
}

fn is_spread(e: &Expr) -> bool { is_marker(e, crate::parser::MAPPING_SPREAD) }

/// A `|` (a map union once typed) or a `|=` anywhere in the program: the preliminary inference
/// tells which `|` are unions (SPEC «Diccionarios», unión).
pub(crate) fn has_unions(program: &Program) -> bool {
    program.items.iter().any(|item| {
        let Item::Fn(f) = item else { return false };
        let mut b = f.body.clone();
        let mut found = false;
        crate::specialize::walk_block(&mut b, &mut |e| found |= is_marker(e, crate::parser::MAPPING_UNION_ASSIGN)
            || matches!(e, Expr::Binary { op: BinOp::Bor, .. }), &mut |_| {});
        found
    })
}

fn has_union_assign(program: &Program) -> bool {
    program.items.iter().any(|item| {
        let Item::Fn(f) = item else { return false };
        let mut b = f.body.clone();
        let mut found = false;
        crate::specialize::walk_block(&mut b, &mut |e| found |= is_marker(e, crate::parser::MAPPING_UNION_ASSIGN), &mut |_| {});
        found
    })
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
    if !has_literals(program) && !has_unions(program) { return Ok(()); }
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
            "collection literal remains in an unsupported expression context", Span::default())]);
    }
    if has_union_assign(program) {
        return Err(vec![Diagnostic::new(ErrorCode::EType,
            "`|=` remains in an unsupported context", Span::default())]);
    }
    Ok(())
}

/// The map type of `e` when it is a map union `a | b` (its preliminary type is a map).
fn union_type<'a>(e: &Expr, types: &'a ExprTypes) -> Option<&'a Type> {
    let Expr::Binary { op: BinOp::Bor, span, .. } = e else { return None };
    types.get(&(span.start, span.end)).filter(|t| matches!(t, Type::Named { name, args, .. }
        if !(args.is_empty() && name == "Int")))
}

/// `a | b` (SPEC «Diccionarios», unión) as statements in the containing scope: `$union = a`
/// moves the left map (its storage is the result), then `dict_update($union, b)` moves the right
/// one in, its entries in order, the right value winning. A chain `a | b | c` nests to the left.
fn materialize_union(e: &mut Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes) -> DiagResult<()> {
    let ty = union_type(e, types).cloned().expect("checked union");
    let Expr::Binary { left, right, span, .. } = e else { unreachable!() };
    let span = *span;
    if union_type(left, types).is_some() {
        materialize_union(left, prefix, types)?;
    } else {
        materialize(left, prefix, types)?;
    }
    let map = format!("$union_{}_{}", span.start, span.end);
    let left = std::mem::replace(left.as_mut(), Expr::Unit { span });
    // The left operand is evaluated, and moves, before anything the right one builds.
    prefix.push(binding(map.clone(), Some(ty.clone()), left, point(span, span.start)));
    materialize_value(right, prefix, types)?;
    let right = std::mem::replace(right.as_mut(), Expr::Unit { span });
    let right_span = right.span();
    let receiver = ident(&map, point(right_span, right_span.end));
    // The call gets a span of its own, from the left operand to the start of the right one
    // (`a |`, which no source expression covers): the span→type table would otherwise type the
    // `Unit` call as the map and drop its result.
    let call_span = Span { start: span.start, end: right_span.start, ..span };
    let source = types.get(&(right_span.start, right_span.end)).cloned().ok_or_else(|| vec![
        Diagnostic::new(ErrorCode::EType, "map union has no resolved right operand type", right_span)])?;
    if is_dict(&ty) && is_dict(&source) {
        prefix.push(Stmt::Expr(call("dict_update", vec![], vec![receiver, right], call_span)));
    } else {
        let mut spans = SyntheticSpans::at(right_span, types);
        let target = Expr::Unary { op: UnOp::RefMut, expr: Box::new(receiver), span: spans.next() };
        drain(right, source, &ty, Sink::Put(target), &mut spans, prefix)?;
    }
    *e = ident(&map, span);
    Ok(())
}

fn is_dict(t: &Type) -> bool {
    matches!(t, Type::Named { name, args, .. } if name == "Dict" && args.len() == 2)
}

/// Spans for the statements a drain generates: all end at the drained operand's end, the program
/// point of the bootstrap's borrow checker (`span.end`), and each has its own key in the
/// span→type tables. Their starts go down from that end, skipping the start of every typed
/// expression that ends there too (the operand and its rightmost parts), so none takes a source
/// expression's key. A start past the end (start > end) is no good: the drops pass would no
/// longer see the moves inside the generated loop.
pub(crate) struct SyntheticSpans {
    like: Span,
    next_start: u32,
    taken: std::collections::HashSet<u32>,
    /// The first span, for the `put` / `build_insert` call: the closest start to the operand, so
    /// that its specialization is ordered after the source calls before it, as in the selfhost.
    sink: Span,
}

impl SyntheticSpans {
    pub(crate) fn at(source: Span, types: &ExprTypes) -> Self {
        let taken = types.keys().filter(|(_, end)| *end == source.end).map(|(start, _)| *start).collect();
        let mut spans = SyntheticSpans { like: source, next_start: source.end, taken, sink: source };
        spans.sink = spans.next();
        spans
    }

    pub(crate) fn next(&mut self) -> Span {
        loop {
            self.next_start = self.next_start.saturating_sub(1);
            if !self.taken.contains(&self.next_start) || self.next_start == 0 {
                break;
            }
        }
        self.taken.insert(self.next_start);
        Span { start: self.next_start, end: self.like.end, ..self.like }
    }
}

/// Where a drained map puts its entries: `dict_put`, `T.put` through `&mut` receiver, or the builder local
/// of a literal (`m = T.build_insert(m, k, v)`).
enum Sink {
    Put(Expr),
    Build(String),
}

/// P8b (SPEC «Diccionarios», unión y expansión): the entries of the map `source` go, in its
/// order, into `target`. A map with IterableMapping gives them with `into_entries` (`drain_map`).
/// A `Dict` going into a map of another type is walked itself: a snapshot of its keys
/// (`dict_keys`, reversed, so that `list_pop` hands them over first to last), and for each, `dict_pop` moves the value out and `put` /
/// `build_insert` moves key and value in. The key always exists, so this `dict_pop` (on a
/// `$drain_` local, a name no program can write) has no `panic` effect (`crate::effects`).
/// The emptied `Dict` and the snapshot are released at the end of the scope, as any local.
fn drain(source: Expr, source_ty: Type, target: &Type, sink: Sink, spans: &mut SyntheticSpans, prefix: &mut Vec<Stmt>) -> DiagResult<()> {
    let at = spans.like;
    let Type::Named { name: tn, args: parameters, .. } = peel(target) else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "map union requires a named map type", at)]);
    };
    let generic_args: Vec<TypeArg> = parameters.iter().cloned().map(TypeArg::Type).collect();
    let src = format!("{DRAIN_PREFIX}{}_{}", at.start, at.end);
    if !is_dict(&source_ty) {
        return drain_map(source, &source_ty, tn, generic_args, sink, &src, spans, prefix);
    }
    let keys = format!("{src}_keys");
    let key = format!("{src}_k");
    let value = format!("{src}_v");
    prefix.push(binding(src.clone(), Some(source_ty), source, spans.next()));
    let snapshot = call("dict_keys", vec![], vec![ident(&src, spans.next())], spans.next());
    prefix.push(binding(keys.clone(), None, snapshot, spans.next()));
    prefix.push(Stmt::Expr(call("list_reverse", vec![], vec![ident(&keys, spans.next())], spans.next())));
    let len = call("list_len", vec![], vec![ident(&keys, spans.next())], spans.next());
    let cond = Expr::Binary { op: BinOp::Gt, left: Box::new(len), right: Box::new(Expr::Int { value: 0, span: spans.next() }), span: spans.next() };
    let mut body = Vec::new();
    let pop_key = call("list_pop", vec![], vec![ident(&keys, spans.next())], spans.next());
    body.push(binding(key.clone(), None, pop_key, spans.next()));
    let pop_value = call("dict_pop", vec![], vec![ident(&src, spans.next()), ident(&key, spans.next())], spans.next());
    body.push(binding(value.clone(), None, pop_value, spans.next()));
    let entry = vec![ident(&key, spans.next()), ident(&value, spans.next())];
    body.push(sink_entry(tn, generic_args, sink, entry, spans));
    let span = spans.next();
    prefix.push(Stmt::While { cond, body: Block { stmts: body, tail: None, span }, span });
    Ok(())
}

/// One drained entry goes into the map `tn`.
fn sink_entry(tn: &str, generic_args: Vec<TypeArg>, sink: Sink, entry: Vec<Expr>, spans: &mut SyntheticSpans) -> Stmt {
    match sink {
        Sink::Put(receiver) => {
            let mut args = vec![receiver];
            args.extend(entry);
            if tn == "Dict" {
                return Stmt::Expr(call("dict_put", vec![], args, spans.sink));
            }
            Stmt::Expr(call(&format!("{tn}__put"), generic_args, args, spans.sink))
        }
        Sink::Build(map) => {
            let mut args = vec![ident(&map, spans.next())];
            args.extend(entry);
            let insert = call(&format!("{tn}__build_insert"), generic_args, args, spans.sink);
            Stmt::Assign { target: ident(&map, spans.next()), value: insert, span: spans.next() }
        }
    }
}

/// `source`, a map with IterableMapping, hands over its entries: `$drain = T.into_entries(source)`,
/// reversed so that `list_pop` gives them first to last, and each one's key and value move into
/// the target. Its calls are ordinary ones, with the effects of the methods.
#[allow(clippy::too_many_arguments)]
fn drain_map(
    source: Expr, source_ty: &Type, tn: &str, generic_args: Vec<TypeArg>, sink: Sink, src: &str,
    spans: &mut SyntheticSpans, prefix: &mut Vec<Stmt>,
) -> DiagResult<()> {
    let Type::Named { name: sn, args, .. } = source_ty else {
        return Err(vec![Diagnostic::new(ErrorCode::EType, "map union requires a named map type", spans.like)]);
    };
    let source_args: Vec<TypeArg> = args.iter().cloned().map(TypeArg::Type).collect();
    let item = format!("{src}_e");
    let taken = call(&format!("{sn}__into_entries"), source_args, vec![source], spans.next());
    prefix.push(binding(src.to_string(), None, taken, spans.next()));
    prefix.push(Stmt::Expr(call("list_reverse", vec![], vec![ident(src, spans.next())], spans.next())));
    let len = call("list_len", vec![], vec![ident(src, spans.next())], spans.next());
    let cond = Expr::Binary { op: BinOp::Gt, left: Box::new(len), right: Box::new(Expr::Int { value: 0, span: spans.next() }), span: spans.next() };
    let pop = call("list_pop", vec![], vec![ident(src, spans.next())], spans.next());
    let mut body = vec![binding(item.clone(), None, pop, spans.next())];
    let mut part = |field: &str| Expr::Field { base: Box::new(ident(&item, spans.next())), field: field.into(), span: spans.next() };
    let entry = vec![part("key"), part("value")];
    body.push(sink_entry(tn, generic_args, sink, entry, spans));
    let span = spans.next();
    prefix.push(Stmt::While { cond, body: Block { stmts: body, tail: None, span }, span });
    Ok(())
}

/// The binding a literal lowers to (`$map_S_E`, and its keys `$map_S_E_key_i`; not the
/// `$map_slot_` of a nested path): building a literal has effect `alloc` (SPEC «Literales»), also
/// when no construction call is left (`{...m, k: v}` starts as `m` and only puts).
pub(crate) fn is_literal_binding(name: &str) -> bool {
    name.strip_prefix("$map_").or_else(|| name.strip_prefix("$seq_"))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// The local a drain moves its `Dict` into: a `dict_pop` on it cannot miss.
pub(crate) const DRAIN_PREFIX: &str = "$drain_";

fn peel(t: &Type) -> &Type {
    let mut t = t;
    while let Type::Ref { inner, .. } = t { t = inner; }
    t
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
/// A value evaluated first where it stands (of a binding, an assignment to a local, a `return`, a
/// tail, the right operand of a union): a map union, or anything `materialize` takes.
fn materialize_value(e: &mut Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes) -> DiagResult<()> {
    if union_type(e, types).is_some() { return materialize_union(e, prefix, types); }
    materialize(e, prefix, types)
}

/// Construct a list with ordinary checked operations, immediately inserting
/// each element before evaluating the next one. Reuse the surrounding
/// literal hoist/block machinery so conditional execution is preserved.
fn materialize_sequence(e: &mut Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes) -> DiagResult<()> {
    let Expr::Call { args, span, .. } = e else { unreachable!() };
    let span = *span;
    let err = |message: &str| vec![Diagnostic::new(ErrorCode::EType, message, span)];
    let ty = types.get(&(span.start, span.end)).cloned()
        .ok_or_else(|| err("sequence literal has no resolved construction type"))?;
    let Type::Named { name, args: parameters, .. } = &ty else {
        return Err(err("sequence literal requires an owned named builder type"));
    };
    let builtin = name == "List";
    let constructor = if builtin { "list_new".into() } else { format!("{name}__build_empty") };
    let append = format!("{name}__build_append");
    let local = format!("$seq_{}_{}", span.start, span.end);
    let open = point(span, span.start);
    let generic_args: Vec<TypeArg> = parameters.iter().cloned().map(TypeArg::Type).collect();
    prefix.push(binding(local.clone(), Some(ty), call(&constructor, generic_args.clone(), vec![], open), open));
    for mut value in std::mem::take(args) {
        let source = value.span();
        materialize_value(&mut value, prefix, types)?;
        // Do not share the element's type-table entry with the Unit-valued push.
        let mut spans = SyntheticSpans::at(source, types);
        let receiver = ident(&local, point(source, source.end));
        let push_span = spans.next();
        if builtin {
            prefix.push(Stmt::Expr(call("list_push", vec![], vec![receiver, value], push_span)));
        } else {
            prefix.push(Stmt::Assign {
                target: ident(&local, push_span),
                value: call(&append, generic_args.clone(), vec![receiver, value], push_span),
                span: push_span,
            });
        }
    }
    *e = ident(&local, span);
    Ok(())
}

fn materialize(e: &mut Expr, prefix: &mut Vec<Stmt>, types: &ExprTypes) -> DiagResult<()> {
    if is_marker(e, crate::parser::SEQUENCE_LITERAL) {
        return materialize_sequence(e, prefix, types);
    }
    if !is_literal(e) { return hoist_expr(e, &mut Hoist::new(prefix, true), types); }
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
    let entries = std::mem::take(args);
    // A first spread entry (`{...d, k: v}`) of the literal's own type is the start of the map:
    // `d` moves in whole. One of another type is drained into an empty map.
    let first_spread = entries.first().is_some_and(is_spread)
        && entries.get(1).and_then(|v| types.get(&(v.span().start, v.span().end)))
            .is_none_or(|t| crate::protocols::types_equal_modulo_span(t, &ty));
    if !first_spread {
        prefix.push(binding(map.clone(), Some(ty.clone()), call(&empty, generic_args.clone(), vec![], open), open));
    }

    for (i, pair) in entries.chunks_exact(2).enumerate() {
        if is_spread(&pair[0]) {
            let mut value = pair[1].clone();
            materialize(&mut value, prefix, types)?;
            let value_span = value.span();
            if i == 0 && first_spread {
                prefix.push(binding(map.clone(), Some(ty.clone()), value, open));
                continue;
            }
            let source = types.get(&(value_span.start, value_span.end)).cloned().ok_or_else(|| vec![
                Diagnostic::new(ErrorCode::EType, "spread has no resolved map type", value_span)])?;
            if !builtin || !is_dict(&source) {
                // From or into another map type: the entries go in with `build_insert` or `put`.
                let mut spans = SyntheticSpans::at(value_span, types);
                let sink = if builtin { Sink::Put(ident(&map, spans.next())) } else { Sink::Build(map.clone()) };
                drain(value, source, &ty, sink, &mut spans, prefix)?;
            } else {
                // A later spread puts the entries of a `Dict` in order (`update`): a key that is
                // already there keeps its place and takes the new value.
                let receiver = ident(&map, point(value_span, value_span.end));
                prefix.push(Stmt::Expr(call("dict_update", vec![], vec![receiver, value], Span::merge(pair[0].span(), value_span))));
            }
            continue;
        }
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
            // Moved at the insertion, after the value: from the end of the key, where no source
            // expression starts, to the end of the value.
            let use_span = Span { start: key_span.end, end: value_span.end.max(key_span.end), ..key_span };
            key = ident(&key_name, use_span);
        }
        if is_literal(&value) {
            materialize(&mut value, prefix, types)?;
        } else {
            // A literal inside the value is built before the put, so the key must not be left
            // to evaluate after it (`{[k()]: f({b: 1})}`).
            let ok = matches!(key, Expr::Ident { .. }) || is_inert(&key);
            let mut h = Hoist::new(prefix, ok);
            names_read(&key, &mut h.reads);
            hoist_expr(&mut value, &mut h, types)?;
        }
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
                let mut value = args.pop().expect("a comprehension entry");
                for a in &mut args { visit_expr(a, types)?; }
                // As the value of a literal's entry: the key counts as evaluated before.
                let mut h = Hoist::new(&mut out, args.last().is_some_and(is_inert));
                args.iter().skip(1).for_each(|key| names_read(key, &mut h.reads));
                hoist_expr(&mut value, &mut h, types)?;
                args.push(value);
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
            Stmt::Expr(e) if is_marker(e, crate::parser::MAPPING_UNION_ASSIGN) => {
                // `t |= v` (SPEC «Diccionarios», unión): `update`, which moves `v` in.
                let Expr::Call { args, span, .. } = e else { unreachable!() };
                let span = *span;
                let mut args = std::mem::take(args);
                let target_span = args[0].span();
                let target_ty = types.get(&(target_span.start, target_span.end)).cloned().ok_or_else(|| vec![
                    Diagnostic::new(ErrorCode::EType, "`|=` has no resolved target type", target_span)])?;
                visit_expr(&mut args[0], types)?;
                // A union or a literal there ends up as the local that holds it: its type is read first.
                let right_span = args[1].span();
                materialize(&mut args[1], &mut out, types)?;
                let source = types.get(&(right_span.start, right_span.end)).cloned().ok_or_else(|| vec![
                    Diagnostic::new(ErrorCode::EType, "`|=` has no resolved right operand type", right_span)])?;
                if is_dict(peel(&target_ty)) && is_dict(&source) {
                    out.push(Stmt::Expr(call("dict_update", vec![], args, span)));
                } else {
                    let right = args.pop().expect("two operands");
                    let place = args.pop().expect("two operands");
                    let mut spans = SyntheticSpans::at(right_span, types);
                    // Through a `&mut T` the receiver is the reference itself; otherwise a loan.
                    let receiver = if matches!(target_ty, Type::Ref { mutable: true, .. }) {
                        place
                    } else {
                        Expr::Unary { op: UnOp::RefMut, expr: Box::new(place), span: spans.next() }
                    };
                    drain(right, source, &target_ty, Sink::Put(receiver), &mut spans, &mut out)?;
                }
                continue;
            }
            Stmt::Let { init, .. } => materialize_value(init, &mut out, types)?,
            Stmt::Assign { target, value, .. } => {
                visit_expr(target, types)?;
                // Restrict expansion to local assignments: arbitrary places
                // require preserving evaluation order of receiver/index.
                if matches!(target, Expr::Ident { .. }) {
                    materialize_value(value, &mut out, types)?;
                } else {
                    // A literal stored into a place (`s.m = {…}`, `d.k = {…}`) is bound to a
                    // local first: the place may be a mapping path, lowered on its own.
                    hoist_expr(value, &mut Hoist::new(&mut out, false), types)?;
                }
            }
            Stmt::Return { value: Some(value), .. } => materialize_value(value, &mut out, types)?,
            Stmt::Expr(e) => hoist_expr(e, &mut Hoist::new(&mut out, true), types)?,
            Stmt::While { cond, body, .. } => {
                hoist_expr(cond, &mut Hoist::new(&mut out, false), types)?;
                lower_block(body, types)?;
            }
            _ => {}
        }
        out.push(statement);
    }
    if let Some(tail) = &mut block.tail {
        materialize_value(tail, &mut out, types)?;
    }
    block.stmts = out;
    Ok(())
}

/// A literal inside an expression (an argument, an operand, the scrutinee or the condition of an
/// `if`, a struct constructor) is built just before its statement, into a `$map_` local that the
/// expression then reads (SPEC «Diccionarios», «Literales»). That is only the order the program
/// says when nothing is evaluated before it in the statement, or only what has no effect of its
/// own: `ok` says so, from the start of the statement in evaluation order. Where a part may not
/// run, or runs many times (the right side of `&&`/`||`, an `elsif`, an arm, a `while` condition,
/// a lambda), the literal cannot leave it: E_TYPE, and it is bound to a local first. A map union
/// (`union_type`) follows the same rule, and a comprehension its copy in `crate::comprehensions`.
struct Hoist<'a> {
    prefix: &'a mut Vec<Stmt>,
    ok: bool,
    /// The names read so far in the statement (`crate::comprehensions::touches`).
    reads: Vec<String>,
}

impl<'a> Hoist<'a> {
    fn new(prefix: &'a mut Vec<Stmt>, ok: bool) -> Self {
        Hoist { prefix, ok, reads: Vec::new() }
    }
}

/// An expression that evaluates nothing with an effect: building a literal before it changes
/// nothing the program can see.
fn is_inert(e: &Expr) -> bool {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. }
        | Expr::String { .. } | Expr::Ident { .. } => true,
        Expr::Field { base, .. } => is_inert(base),
        Expr::Unary { expr, .. } => is_inert(expr),
        Expr::Binary { left, right, .. } => is_inert(left) && is_inert(right),
        _ => false,
    }
}

/// The end of the last part of `e`.
fn last_offset(e: &mut Expr) -> u32 {
    let mut end = 0;
    crate::specialize::walk_expr(e, &mut |x| end = end.max(x.span().end), &mut |_| {});
    end
}

/// Builds the map where it stands, in a block whose value is the map: something with an effect
/// is evaluated before it in the statement, or its part may not run or runs many times.
fn build_in_place(e: &mut Expr, types: &ExprTypes) -> DiagResult<()> {
    let span = e.span();
    let end = last_offset(e);
    let mut stmts = Vec::new();
    materialize_value(e, &mut stmts, types)?;
    let mut tail = std::mem::replace(e, Expr::Unit { span });
    if let Expr::Ident { span, .. } = &mut tail { *span = point(*span, end + 1); }
    *e = Expr::Block(Block { stmts, tail: Some(Box::new(tail)), span: Span { end, ..span } });
    Ok(())
}

fn hoist_expr(e: &mut Expr, h: &mut Hoist<'_>, types: &ExprTypes) -> DiagResult<()> {
    let union = union_type(e, types).is_some();
    if union || is_literal(e) {
        if !h.ok || touches(e, &h.reads) {
            return build_in_place(e, types);
        }
        // The span of `a | b` is its operator. The local the expression reads instead goes after
        // the right operand, where the borrow checker sees the union already built (one past the end, the
        // `$union` of its `dict_update`).
        let end = last_offset(e);
        materialize_value(e, h.prefix, types)?;
        if let (true, Expr::Ident { span, .. }) = (union, &mut *e) { *span = point(*span, end + 1); }
        return Ok(());
    }
    match e {
        Expr::Ident { name, .. } => h.reads.push(name.clone()),
        Expr::Call { func, args, .. } => {
            if !matches!(func.as_ref(), Expr::Ident { .. }) { hoist_expr(func, h, types)?; }
            for a in args { hoist_expr(a, h, types)?; }
            h.ok = false;
        }
        Expr::Field { base, .. } => hoist_expr(base, h, types)?,
        Expr::Binary { op: BinOp::And | BinOp::Or, left, right, .. } => {
            hoist_expr(left, h, types)?;
            let after_left = h.ok;
            h.ok = false;
            hoist_expr(right, h, types)?;
            h.ok = after_left && is_inert(right);
        }
        Expr::Binary { left, right, .. } => {
            hoist_expr(left, h, types)?;
            hoist_expr(right, h, types)?;
        }
        Expr::Unary { expr, span, .. } => {
            let union = union_type(expr, types).is_some();
            hoist_expr(expr, h, types)?;
            // `&(a | b)` lends the union once it is built (see above). The `)` leaves room for a
            // span of its own.
            if union {
                let built = expr.span().end;
                *span = Span { start: built, end: built + 1, ..*span };
            }
        }
        Expr::To { expr, .. } | Expr::Try { expr, .. } => {
            hoist_expr(expr, h, types)?;
            h.ok = false;
        }
        Expr::Lambda { body, .. } => {
            let mut inner = Hoist::new(h.prefix, false);
            hoist_expr(body, &mut inner, types)?;
        }
        Expr::Block(b) | Expr::On { body: b, .. } => {
            lower_block(b, types)?;
            h.ok = false;
        }
        Expr::TensorLit { rows, .. } => {
            for row in rows { for c in row { hoist_expr(c, h, types)?; } }
        }
        Expr::Match { scrutinee, arms, .. } => {
            hoist_expr(scrutinee, h, types)?;
            h.ok = false;
            for a in arms { hoist_expr(&mut a.body, h, types)?; }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            hoist_expr(cond, h, types)?;
            h.ok = false;
            lower_block(then_block, types)?;
            for a in elsifs {
                hoist_expr(&mut a.cond, h, types)?;
                lower_block(&mut a.body, types)?;
            }
            if let Some(b) = else_block { lower_block(b, types)?; }
        }
        _ => {}
    }
    Ok(())
}

fn visit_expr(e: &mut Expr, types: &ExprTypes) -> DiagResult<()> {
    if is_literal(e) || union_type(e, types).is_some() { return build_in_place(e, types); }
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

#[cfg(test)]
mod sequence_literal_lowering_tests {
    use super::*;

    #[test]
    fn typed_and_nested_lists_lower_to_list_operations() {
        let mut p = crate::parser::parse("fn main() -> Int ! alloc\n    let xs: List[List[Int]] = [[], [1, 2]]\n    xs.len()\n").unwrap();
        let env = crate::infer::type_env_of_program(&p);
        lower(&mut p, &env).unwrap();
        assert!(!has_literals(&p));
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        let mut body = f.body.clone();
        let (mut news, mut pushes) = (0, 0);
        crate::specialize::walk_block(&mut body, &mut |e| {
            if let Expr::Call { func, .. } = e {
                if let Expr::Ident { name, .. } = func.as_ref() {
                    if name == "list_new" { news += 1; }
                    if name == "list_push" { pushes += 1; }
                }
            }
        }, &mut |_| {});
        assert_eq!((news, pushes), (3, 4));
    }

    #[test]
    fn sequence_literal_rejects_mixed_elements_and_untyped_empty() {
        for expr in ["[1, true]", "[]"] {
            let mut p = crate::parser::parse(&format!("fn main() -> Int ! alloc\n    xs = {expr}\n    0\n")).unwrap();
            let env = crate::infer::type_env_of_program(&p);
            assert!(lower(&mut p, &env).is_err(), "{expr}");
        }
    }
}
