//! Borrow checker (`check_borrows`). Moves stay in `ownership.rs` (`E_MOVED`).
//! This pass adds `E_BORROW`: a loan that overlaps a mutation or another
//! exclusive loan, a reference that outlives its referent, and moving a
//! non-`Copy` value out of a reference (`*r`).

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::diag::{Diagnostic, DiagResult, ErrorCode};
use crate::infer::InferOutput;
use crate::span::Span;
use crate::typed::ExprTypeEntry;

/// Parameter from which a function's returned reference is borrowed.
pub fn ref_return_param(f: &FnDef) -> Option<usize> {
    let Type::Ref { lifetime, .. } = &f.ret else { return None };
    if let Some(life) = lifetime {
        return f.params.iter().enumerate().find_map(|(i, p)| match &p.ty {
            Type::Ref { lifetime: Some(param_life), .. } if param_life == life => Some(i),
            _ => None,
        });
    }
    if f.params.first().is_some_and(|p| p.name == "self" && matches!(&p.ty, Type::Ref { .. })) {
        return Some(0);
    }
    let refs: Vec<usize> = f.params.iter().enumerate()
        .filter_map(|(i, p)| matches!(&p.ty, Type::Ref { .. }).then_some(i))
        .collect();
    if refs.len() == 1 { Some(refs[0]) } else { None }
}

#[derive(Clone)]
struct Loan {
    place: String,
    mutable: bool,
    start: u32,
    end: u32,
    span: Span,
    /// Extent of the expression that created the loan (`&p`, or the autoreferenced argument):
    /// a use inside it is the loan itself, not a conflict.
    site: (u32, u32),
    /// End of the scope of the local the loan refers to: the reference must not be used past it.
    referent_end: u32,
    /// Where the reference that holds the loan is used (end offsets). The loan is live at a
    /// point when one of these is still reachable from it.
    uses: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Move,
    /// An assignment to the place, or a call that takes it by `&mut` through autoref.
    Mutation,
    Read,
}

struct Event {
    place: String,
    span: Span,
    kind: EventKind,
}

#[derive(Clone)]
struct Binding {
    ty: Type,
    /// Parameter whose type is already `&T` or `&mut T`: its referent outlives the fn.
    param_ref: bool,
    /// The loans this name holds (a reference, or a value that stores references).
    loans: Vec<usize>,
    scope_end: u32,
    /// Bound by a pattern over a reference (`match &o`): the name borrows the payload, so a
    /// non-`Copy` value does not move out of it.
    from_ref: bool,
    /// The loans of what that pattern matches: the payload's, when it is used as a `&T`.
    lent: Vec<usize>,
}

struct Scope {
    vars: HashMap<String, Binding>,
    end: u32,
}

#[derive(Default)]
struct Src {
    /// `(place, mutable, extent of the borrowing expression)`.
    new: Vec<(String, bool, Span)>,
    shared: Vec<usize>,
}

impl Src {
    fn merge(&mut self, o: Src) {
        self.new.extend(o.new);
        self.shared.extend(o.shared);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Value,
    Shared,
    Mut,
    Unknown,
}

/// `structs` and `sigs` are the program's, borrowed: cloning them for each fn made the check
/// quadratic in the size of the module.
struct Cx<'a> {
    publish_moves: bool,
    types: HashMap<(u32, u32), Type>,
    structs: &'a HashMap<String, StructDef>,
    sigs: &'a HashMap<String, Vec<Type>>,
    ret_params: &'a HashMap<String, usize>,
    ret_refs: bool,
    slot_initializer: Option<(u32, u32)>,
    scopes: Vec<Scope>,
    loans: Vec<Loan>,
    events: Vec<Event>,
    diags: Vec<Diagnostic>,
    /// Each `while`, from its keyword to the end of its body (the statement's span is only the
    /// keyword, and after `desugar_break` the body block carries that span too).
    whiles: Vec<Span>,
    /// The highest source offset walked so far: the end of a loop is this after its body.
    hi: u32,
    /// The branches of each `if` / `match`: control in one never reaches a sibling.
    groups: Vec<Vec<Span>>,
    /// Blocks that end in a `return` (the block, the offset of the `return`).
    diverge: Vec<(Span, u32)>,
    /// Owned locals of the blocks already walked: a branch that lends one of its own
    /// (`r = if c { z = 5; &mut z } …`) leaves a reference to a value that is gone.
    gone: HashSet<String>,
    /// Each use of a payload lent by a `match` (`x`, `&x`), by span: the loans of the referent.
    lent_at: HashMap<(u32, u32), Vec<usize>>,
}

thread_local! {
    /// Parameter types of the fns of the other modules of the graph, by final name.
    static EXTERN_SIGS: std::cell::RefCell<HashMap<String, Vec<Type>>> = std::cell::RefCell::new(HashMap::new());
    /// Parameter index borrowed by each reference-returning function in other modules.
    static EXTERN_REF_RETURNS: std::cell::RefCell<HashMap<String, usize>> = std::cell::RefCell::new(HashMap::new());
}

/// Signatures of the fns this module can call from other modules. Without them a call across
/// modules is only checked by what its arguments say (`&x`, `&mut x`).
/// Whether an arm of a `match` over an owned scrutinee of type `ty` binds a non-`Copy` payload:
/// the `match` then moves the scrutinee (SPEC «Memoria»).
pub(crate) fn match_moves(ty: &Type, arms: &[MatchArm], structs: &HashMap<String, StructDef>) -> bool {
    arms.iter().any(|a| match &a.pattern {
        Pattern::Variant { name, args, .. } => args
            .iter()
            .enumerate()
            .any(|(i, p)| matches!(p, Pattern::Ident(..)) && payload_moves(name, i, ty, structs)),
        _ => false,
    })
}

thread_local! {
    /// Enums of the other modules of the graph, and of the program being checked.
    static EXTERN_ENUMS: std::cell::RefCell<Vec<EnumDef>> = const { std::cell::RefCell::new(Vec::new()) };
    static LOCAL_ENUMS: std::cell::RefCell<Vec<EnumDef>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The enums of every module of the graph: a `match` needs the payload types of a variant.
pub fn set_extern_enums(enums: Vec<EnumDef>) {
    EXTERN_ENUMS.with(|s| *s.borrow_mut() = enums);
}

thread_local! {
    /// The structs of every module of the graph: whether an imported struct is `Copy`.
    static EXTERN_STRUCTS: std::cell::RefCell<Vec<StructDef>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The structs of every module of the graph (a local struct of the same name wins).
pub fn set_extern_structs(structs: Vec<StructDef>) {
    EXTERN_STRUCTS.with(|s| *s.borrow_mut() = structs);
}

/// `name` is an enum of the module graph.
pub(crate) fn is_enum_name(name: &str) -> bool {
    let has = |enums: &Vec<EnumDef>| enums.iter().any(|e| e.name == name);
    LOCAL_ENUMS.with(|s| has(&s.borrow())) || EXTERN_ENUMS.with(|s| has(&s.borrow()))
}

/// A pattern name that is a variant without payload (`None`), not a binding.
fn is_variant_name(n: &str) -> bool {
    let last = n.rsplit("__").next().unwrap_or(n);
    let has = |enums: &Vec<EnumDef>| {
        enums.iter().any(|e| e.variants.iter().any(|v| v.name.rsplit("__").next().unwrap_or(&v.name) == last))
    };
    LOCAL_ENUMS.with(|s| has(&s.borrow())) || EXTERN_ENUMS.with(|s| has(&s.borrow()))
}

/// The type of field `index` of variant `name` in a scrutinee of type `scrut`, with the enum's
/// type parameters replaced by the scrutinee's arguments; `None` when it is not known.
/// The type of the binder `n` in `pat` matched against a value of type `ty`, through nested
/// variant patterns (`Some(Line(n))`).
fn binder_type(pat: &Pattern, ty: &Type, n: &str) -> Option<Type> {
    let Pattern::Variant { name, args, .. } = pat else { return None };
    args.iter().enumerate().find_map(|(i, p)| match p {
        Pattern::Ident(b, _) if b == n => payload_type(name, i, ty),
        Pattern::Variant { .. } => payload_type(name, i, ty).and_then(|ft| binder_type(p, &ft, n)),
        _ => None,
    })
}

fn payload_type(name: &str, index: usize, scrut: &Type) -> Option<Type> {
    let last = name.rsplit("__").next().unwrap_or(name);
    let (sname, sargs) = match scrut {
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => (name.as_str(), args.as_slice()),
        _ => return None,
    };
    let slast = sname.rsplit("__").next().unwrap_or(sname);
    let find = |enums: &Vec<EnumDef>| -> Option<Option<Type>> {
        let e = enums.iter().find(|e| e.name.rsplit("__").next().unwrap_or(&e.name) == slast)?;
        let v = e.variants.iter().find(|v| v.name.rsplit("__").next().unwrap_or(&v.name) == last)?;
        let ft = v.fields.get(index)?;
        if let Type::Named { name: tn, args, .. } = ft {
            if let Some(i) = e.type_params.iter().position(|p| p == tn).filter(|_| args.is_empty()) {
                return Some(sargs.get(i).filter(|a| !is_unknown(a)).cloned());
            }
        }
        Some(Some(ft.clone()))
    };
    LOCAL_ENUMS.with(|s| find(&s.borrow())).or_else(|| EXTERN_ENUMS.with(|s| find(&s.borrow()))).flatten()
}

/// Whether binding field `index` of variant `name` moves a non-`Copy` value out of a scrutinee
/// of type `scrut`. An unknown variant or an unresolved type parameter does not move.
fn payload_moves(name: &str, index: usize, scrut: &Type, structs: &HashMap<String, StructDef>) -> bool {
    let last = name.rsplit("__").next().unwrap_or(name);
    let (sname, sargs) = match scrut {
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => (name.as_str(), args.as_slice()),
        _ => return false,
    };
    let slast = sname.rsplit("__").next().unwrap_or(sname);
    let check = |enums: &Vec<EnumDef>| -> Option<bool> {
        for e in enums {
            let elast = e.name.rsplit("__").next().unwrap_or(&e.name);
            if elast != slast {
                continue;
            }
            let Some(v) = e.variants.iter().find(|v| v.name.rsplit("__").next().unwrap_or(&v.name) == last) else { continue };
            let Some(ft) = v.fields.get(index) else { return Some(false) };
            if let Type::Named { name: tn, args, .. } = ft {
                if args.is_empty() {
                    if let Some(i) = e.type_params.iter().position(|p| p == tn) {
                        return Some(sargs.get(i).is_some_and(|a| !is_unknown(a) && !is_copy(a, structs)));
                    }
                }
            }
            return Some(!is_copy(ft, structs));
        }
        None
    };
    LOCAL_ENUMS
        .with(|s| check(&s.borrow()))
        .or_else(|| EXTERN_ENUMS.with(|s| check(&s.borrow())))
        .unwrap_or(false)
}

pub fn set_extern_sigs(sigs: HashMap<String, Vec<Type>>) {
    EXTERN_SIGS.with(|s| *s.borrow_mut() = sigs);
}

pub fn set_extern_ref_returns(returns: HashMap<String, usize>) {
    EXTERN_REF_RETURNS.with(|s| *s.borrow_mut() = returns);
}

fn collect_ref_return_params(prog: &Program) -> HashMap<String, usize> {
    let mut out = EXTERN_REF_RETURNS.with(|s| s.borrow().clone());
    for item in &prog.items {
        if let Item::Fn(f) = item {
            if let Some(i) = ref_return_param(f) {
                out.insert(f.name.clone(), i);
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    Read,
    Move,
}

fn collect_sigs(prog: &Program) -> HashMap<String, Vec<Type>> {
    let mut sigs = EXTERN_SIGS.with(|s| s.borrow().clone());
    for item in &prog.items {
        if let Item::Fn(f) = item {
            sigs.insert(f.name.clone(), f.params.iter().map(|p| p.ty.clone()).collect());
        }
    }
    sigs
}

/// The borrow checker pass (SPEC «Memoria»): moves (`E_MOVED`), loans that overlap or outlive
/// their referent (`E_BORROW`), and the parameters of `@arena` fns. On success it publishes the
/// moves for `elaborate_drops` and the lowering.
pub fn check_borrows(prog: &Program, infer: &InferOutput) -> DiagResult<()> {
    let modded = crate::ownership::check_moves(prog, infer)?;
    crate::ownership::with_strict_moves(|| check_loans(prog, infer))?;
    publish_moved_locals(prog, infer);
    crate::ownership::check_arena_params(&modded, infer)
}

/// The loans of `prog` as written, before `drops::desugar_moves`: `f(&mut c, &g(&mut c))` becomes
/// `t = g(&mut c)` and `f(&mut c, &t)`, where the two loans of `c` no longer overlap.
pub fn check_written_loans(prog: &Program, infer: &InferOutput) -> DiagResult<()> {
    crate::ownership::with_checked_moves(prog, || check_loans(prog, infer))
}

/// Loans: two that overlap, or one that outlives its referent, are `E_BORROW`.
fn check_loans(prog: &Program, infer: &InferOutput) -> DiagResult<()> {
    let structs = collect_structs(prog);
    let sigs = collect_sigs(prog);
    let ret_params = collect_ref_return_params(prog);
    let mut diags = Vec::new();
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        let entries = infer
            .expr_types_by_fn
            .iter()
            .find(|(fd, _)| fd.name == f.name && fd.span == f.span)
            .or_else(|| infer.expr_types_by_fn.iter().find(|(fd, _)| fd.name == f.name))
            .map(|(_, e)| e.as_slice())
            .unwrap_or(&[]);
        diags.extend(check_fn(f, entries, &structs, &sigs, &ret_params));
    }
    if diags.is_empty() {
        Ok(())
    } else {
        diags.sort_by_key(|d| (d.span.start, d.span.col));
        Err(diags)
    }
}

fn collect_structs(prog: &Program) -> HashMap<String, StructDef> {
    let enums = prog.items.iter().filter_map(|i| if let Item::Enum(e) = i { Some(e.clone()) } else { None }).collect();
    LOCAL_ENUMS.with(|s| *s.borrow_mut() = enums);
    let mut structs: HashMap<String, StructDef> =
        EXTERN_STRUCTS.with(|s| s.borrow().iter().map(|d| (d.name.clone(), d.clone())).collect());
    for item in &prog.items {
        if let Item::Struct(s) = item {
            structs.insert(s.name.clone(), s.clone());
        } else if let Item::Frame(f) = item {
            structs.insert(f.name.clone(), crate::infer::frame_as_struct(f));
        }
    }
    structs
}

/// A move the borrow checker saw: the place and the span of the use that moves it.
#[derive(Clone, Debug)]
pub struct PublishedMove {
    pub place: String,
    pub start: u32,
    pub end: u32,
}

thread_local! {
    /// The moves of each fn of the last checked program (`publish_moved_locals`).
    static PUBLISHED: std::cell::RefCell<Option<HashMap<String, Vec<PublishedMove>>>> = const { std::cell::RefCell::new(None) };
    /// The locals of each fn that leave their scope moved on some paths only (`move_flow`).
    static COND_MOVED: std::cell::RefCell<HashMap<String, HashSet<String>>> = std::cell::RefCell::new(HashMap::new());
    /// The locals of each fn that some way out of their scope leaves not moved for sure.
    static EXIT_LIVE: std::cell::RefCell<HashMap<String, HashSet<String>>> = std::cell::RefCell::new(HashMap::new());
    /// The locals each `return` and failing `try` of each fn leaves owned (`move_flow`).
    static OWNED_AT: std::cell::RefCell<HashMap<String, crate::move_flow::OwnedAt>> = std::cell::RefCell::new(HashMap::new());
}

/// The locals of `fn_name` that no path to the `return` or `try` at `span` has moved, as the last
/// checked program published them; `None` for a way out it did not see.
pub fn published_owned_at(fn_name: &str, span: Span) -> Option<HashSet<String>> {
    OWNED_AT.with(|c| c.borrow().get(fn_name)?.get(&(span.start, span.end)).cloned())
}

/// The locals of `fn_name` that leave their scope moved on some paths only, as the last checked
/// program published them: `elaborate_drops` releases them behind a drop flag.
pub fn published_cond_moved(fn_name: &str) -> HashSet<String> {
    COND_MOVED.with(|c| c.borrow().get(fn_name).cloned().unwrap_or_default())
}

/// The locals of `fn_name` that some way out of their scope leaves not moved for sure, as the
/// last checked program published them: a moved local not among them is moved on every path,
/// and `elaborate_drops` elides its release.
pub fn published_exit_live(fn_name: &str) -> HashSet<String> {
    EXIT_LIVE.with(|c| c.borrow().get(fn_name).cloned().unwrap_or_default())
}

/// Publishes the moves of `prog` for the drops pass and the lowering that come next.
pub fn publish_moved_locals(prog: &Program, infer: &InferOutput) {
    let moved = crate::ownership::with_checked_moves(prog, || moves_by_fn(prog, infer));
    PUBLISHED.with(|p| *p.borrow_mut() = Some(moved));
}

/// The locals `fn_name` moves, whole or in part (the root of each moved place), as published;
/// `None` when no program was checked.
pub fn published_moved_locals(fn_name: &str) -> Option<HashSet<String>> {
    published_moved_places(fn_name)
        .map(|places| places.iter().map(|p| p.split('.').next().unwrap_or("").to_string()).collect())
}

/// The places `fn_name` moves (`x`, `p.name`, `w.p.xs`), as published; `None` when no program
/// was checked. A place without a dot is a local moved whole.
pub fn published_moved_places(fn_name: &str) -> Option<HashSet<String>> {
    PUBLISHED.with(|p| {
        p.borrow().as_ref().map(|m| m.get(fn_name).map(|v| v.iter().map(|m| m.place.clone()).collect()).unwrap_or_default())
    })
}

/// The moves `fn_name` makes, each with the span of the use that moves it, as published.
pub fn published_moves(fn_name: &str) -> Vec<PublishedMove> {
    PUBLISHED.with(|p| p.borrow().as_ref().and_then(|m| m.get(fn_name)).cloned().unwrap_or_default())
}

/// The places `fn_name` moves by a use inside `start..end` (a block of the fn), as published.
pub fn published_moves_within(fn_name: &str, start: u32, end: u32) -> HashSet<String> {
    PUBLISHED.with(|p| {
        p.borrow()
            .as_ref()
            .and_then(|m| m.get(fn_name))
            .map(|v| v.iter().filter(|m| m.start >= start && m.end <= end).map(|m| m.place.clone()).collect())
            .unwrap_or_default()
    })
}

/// The places each function moves (SPEC «Memoria»), per fn name. `elaborate_drops` releases an
/// owned local only when no place rooted at it is moved. Not every move is flow-sensitive yet: a
/// place moved on one path counts as moved on all of them.
pub fn moved_places(prog: &Program, infer: &InferOutput) -> HashMap<String, HashSet<String>> {
    moves_by_fn(prog, infer)
        .into_iter()
        .map(|(f, v)| (f, v.into_iter().map(|m| m.place).collect()))
        .collect()
}

fn moves_by_fn(prog: &Program, infer: &InferOutput) -> HashMap<String, Vec<PublishedMove>> {
    let structs = collect_structs(prog);
    let sigs = collect_sigs(prog);
    let ret_params = collect_ref_return_params(prog);
    let mut out: HashMap<String, Vec<PublishedMove>> = HashMap::new();
    let mut cond: HashMap<String, HashSet<String>> = HashMap::new();
    let mut live: HashMap<String, HashSet<String>> = HashMap::new();
    let mut owned: HashMap<String, crate::move_flow::OwnedAt> = HashMap::new();
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        let entries = infer
            .expr_types_by_fn
            .iter()
            .find(|(fd, _)| fd.name == f.name && fd.span == f.span)
            .or_else(|| infer.expr_types_by_fn.iter().find(|(fd, _)| fd.name == f.name))
            .map(|(_, e)| e.as_slice())
            .unwrap_or(&[]);
        let cx = run_fn(f, entries, &structs, &sigs, &ret_params, true);
        let exits = crate::move_flow::exits(f, &event_uses(&cx.events));
        cond.entry(f.name.clone()).or_default().extend(exits.cond_moved);
        live.entry(f.name.clone()).or_default().extend(exits.exit_live);
        owned.insert(f.name.clone(), exits.owned_at);
        let moves = cx
            .events
            .iter()
            .filter(|m| m.kind == EventKind::Move)
            .map(|m| PublishedMove { place: m.place.clone(), start: m.span.start, end: m.span.end });
        out.entry(f.name.clone()).or_default().extend(moves);
    }
    COND_MOVED.with(|c| *c.borrow_mut() = cond);
    EXIT_LIVE.with(|c| *c.borrow_mut() = live);
    OWNED_AT.with(|c| *c.borrow_mut() = owned);
    out
}

/// The events of a walk, by the span of the use, for `move_flow`.
fn event_uses(events: &[Event]) -> crate::move_flow::Uses {
    let mut uses: crate::move_flow::Uses = HashMap::new();
    for e in events {
        let kind = match e.kind {
            EventKind::Move => crate::move_flow::UseKind::Move,
            EventKind::Read => crate::move_flow::UseKind::Read,
            EventKind::Mutation => crate::move_flow::UseKind::Mutation,
        };
        uses.entry((e.span.start, e.span.end)).or_default().push((e.place.clone(), kind));
    }
    uses
}

fn check_fn(
    f: &FnDef,
    entries: &[ExprTypeEntry],
    structs: &HashMap<String, StructDef>,
    sigs: &HashMap<String, Vec<Type>>,
    ret_params: &HashMap<String, usize>,
) -> Vec<Diagnostic> {
    let cx = run_fn(f, entries, structs, sigs, ret_params, false);
    let uses = event_uses(&cx.events);
    let mut diags = cx.diags;
    diags.extend(crate::move_flow::check(f, &uses));
    diags
}

fn run_fn<'a>(
    f: &FnDef,
    entries: &[ExprTypeEntry],
    structs: &'a HashMap<String, StructDef>,
    sigs: &'a HashMap<String, Vec<Type>>,
    ret_params: &'a HashMap<String, usize>,
    publish_moves: bool,
) -> Cx<'a> {
    let mut types = HashMap::new();
    for e in entries {
        types.insert((e.span_start, e.span_end), e.ty.clone());
    }
    let mut cx = Cx {
        publish_moves,
        types,
        structs,
        sigs,
        ret_params,
        ret_refs: false,
        slot_initializer: None,
        scopes: vec![Scope { vars: HashMap::new(), end: u32::MAX }],
        loans: Vec::new(),
        lent_at: HashMap::new(),
        events: Vec::new(),
        diags: Vec::new(),
        whiles: Vec::new(),
        hi: 0,
        groups: Vec::new(),
        diverge: Vec::new(),
        gone: HashSet::new(),
    };
    cx.ret_refs = cx.ref_carrying(&f.ret);
    for p in &f.params {
        cx.bind(&p.name, p.ty.clone(), is_ref(&p.ty), Vec::new());
    }
    cx.walk_block(&f.body, true);
    cx.finish();
    cx
}

/// A struct or variant constructor (`P(a, b)`, `Some(x)`): its arguments move into the value.
/// Names of another module are qualified (`mod__P`): the last segment decides.
fn is_ctor_name(n: &str, structs: &HashMap<String, StructDef>) -> bool {
    if structs.contains_key(n) {
        return true;
    }
    let last = n.rsplit("__").next().unwrap_or(n);
    last.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

/// `thread_join(name)` in `e` outside any branch, loop or nested block: it runs whenever `e` does.
fn joins_at_top(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Call { func, args, .. } => {
            let direct = matches!(func.as_ref(), Expr::Ident { name: f, .. } if f == "thread_join")
                && matches!(args.first(), Some(Expr::Ident { name: n, .. }) if n == name);
            direct || joins_at_top(func, name) || args.iter().any(|a| joins_at_top(a, name))
        }
        Expr::Binary { left, right, .. } => joins_at_top(left, name) || joins_at_top(right, name),
        Expr::Unary { expr, .. } | Expr::Field { base: expr, .. } => joins_at_top(expr, name),
        _ => false,
    }
}

fn is_ref(ty: &Type) -> bool {
    matches!(ty, Type::Ref { .. })
}

impl Cx<'_> {
    /// A constructor call: not a declared fn, even one whose specialized name ends in a type
    /// (`List__twice__Int`, `pair__Int`).
    fn is_ctor(&self, n: &str) -> bool {
        !self.sigs.contains_key(n) && is_ctor_name(n, self.structs)
    }

    fn ref_of(&self, e: &Expr) -> Option<(String, bool)> {
        ref_of(e)
    }

    fn bind(&mut self, name: &str, ty: Type, param_ref: bool, loans: Vec<usize>) {
        if let Some(scope) = self.scopes.last_mut() {
            let scope_end = scope.end;
            scope.vars.insert(
                name.to_string(),
                Binding { ty, param_ref, loans, scope_end, from_ref: false, lent: Vec::new() },
            );
        }
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes.iter().rev().find_map(|s| s.vars.get(name))
    }

    fn lookup_depth(&self, name: &str) -> Option<usize> {
        self.scopes.iter().rposition(|s| s.vars.contains_key(name))
    }

    fn root_binding(&self, place: &str) -> Option<&Binding> {
        self.lookup(place.split('.').next().unwrap_or(place))
    }

    /// The root of `place` was a local of a block that has ended.
    fn is_gone(&self, place: &str) -> bool {
        self.root_binding(place).is_none() && self.gone.contains(place.split('.').next().unwrap_or(place))
    }

    fn push(&mut self, end: u32) {
        self.scopes.push(Scope { vars: HashMap::new(), end });
    }

    fn pop(&mut self) {
        self.scopes.pop();
    }

    fn ty_of(&self, e: &Expr) -> Option<Type> {
        if let Expr::Ident { name, .. } = e {
            if let Some(b) = self.lookup(name) {
                if !is_unknown(&b.ty) {
                    return Some(b.ty.clone());
                }
            }
        }
        let sp = e.span();
        self.types.get(&(sp.start, sp.end)).cloned()
    }

    fn copy_ty(&self, ty: &Type) -> bool {
        if self.publish_moves && is_unknown(ty) {
            return false;
        }
        is_copy(ty, &self.structs)
    }

    fn bound_ty(&self, anno: &Option<Type>, init: &Expr, span: Span) -> Type {
        let sp = init.span();
        anno.clone()
            .or_else(|| self.types.get(&(sp.start, sp.end)).cloned())
            .or_else(|| self.ty_of(init))
            .unwrap_or_else(|| named("Unknown", span))
    }

    /// A type that is a reference or stores one: a value of it keeps its loans alive.
    fn ref_carrying(&self, ty: &Type) -> bool {
        fn rec(ty: &Type, structs: &HashMap<String, StructDef>, seen: &mut Vec<String>) -> bool {
            match ty {
                Type::Ref { .. } => true,
                Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => {
                    // SPEC «Hilos»: a thread holds what `Thread.spawn` lent it until it is joined.
                    if name == "Thread" && !structs.contains_key(name) {
                        return true;
                    }
                    if args.iter().any(|a| rec(a, structs, seen)) {
                        return true;
                    }
                    if seen.iter().any(|s| s == name) {
                        return false;
                    }
                    let Some(def) = structs.get(name) else { return false };
                    if !def.lifetimes.is_empty() {
                        return true;
                    }
                    seen.push(name.clone());
                    let r = def.fields.iter().any(|f| rec(&f.ty, structs, seen));
                    seen.pop();
                    r
                }
                Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
            }
        }
        rec(ty, &self.structs, &mut Vec::new())
    }

    /// A use of `name` keeps every loan it holds alive up to `end`.
    fn touch(&mut self, name: &str, end: u32) {
        let ids = self.lookup(name).map(|b| b.loans.clone()).unwrap_or_default();
        for id in ids {
            if let Some(l) = self.loans.get_mut(id) {
                l.end = l.end.max(end);
                l.uses.push(end);
                self.hi = self.hi.max(end);
            }
        }
    }

    fn returned_param(&self, fname: &str) -> Option<usize> {
        self.ret_params.get(fname).copied().or_else(|| {
            let suffix = format!("__{fname}");
            let mut found = None;
            for (name, index) in self.ret_params {
                if name.ends_with(&suffix) {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(*index);
                }
            }
            found
        })
    }

    fn param_kind(&self, fname: Option<&str>, i: usize) -> ParamKind {
        let Some(n) = fname else { return ParamKind::Unknown };
        if let Some(sig) = self.sigs.get(n) {
            return match sig.get(i) {
                Some(Type::Ref { mutable: true, .. }) => ParamKind::Mut,
                Some(Type::Ref { .. }) => ParamKind::Shared,
                Some(_) => ParamKind::Value,
                None => ParamKind::Unknown,
            };
        }
        if matches!(n, "$dict_nested_at" | "$dict_nested_index" | "$dict_nested_put" | "$dict_nested_put_owned" | "$dict_nested_has" | "$dict_nested_remove" | "$dict_nested_slot") {
            // Path keys are lent. The owned store's final operand moves
            // via operand_is_moved, before the Shared default is applied.
            return if i == 0 && matches!(n, "$dict_nested_put" | "$dict_nested_put_owned" | "$dict_nested_remove" | "$dict_nested_slot") {
                ParamKind::Mut
            } else { ParamKind::Shared };
        }
        if i < 2 && n == "dict_contains_key" {
            return ParamKind::Shared;
        }
        if i == 0 && crate::ownership::mutates_container(n) {
            return ParamKind::Mut;
        }
        // The key of a dict operation is lent: the dict keeps its own copy (SPEC «Memoria»).
        if i == 1 && matches!(n, "dict_put" | "dict_get" | "dict_has" | "dict_remove" | "dict_at" | "dict_at_mut" | "dict_index" | "dict_get_or" | "dict_pop" | "dict_pop_or" | "dict_setdefault") {
            return ParamKind::Shared;
        }
        if i == 0 && matches!(n, "list_get" | "list_option_get_ref" | "dict_get" | "dict_at" | "dict_index" | "$dict_iter_end" | "$dict_iter_next" | "$dict_iter_key" | "$dict_iter_value" | "dict_get_or") {
            return ParamKind::Shared;
        }
        // SPEC «Hilos»: what `m.enter()` hands out is exclusive until its last use, so the
        // lock cannot be left (`m.leave()` lends `m`) while it is still reachable.
        if i == 0 && matches!(n, "mutex_enter" | "dict_at_mut" | "dict_setdefault" | "list_option_get_mut") {
            return ParamKind::Mut;
        }
        ParamKind::Unknown
    }

    /// The places `e` borrows from when its value is (or stores) a reference.
    fn sources(&self, e: &Expr) -> Src {
        // A lent payload (`x` or `&x` of `match &d`): the arm that binds it may be closed by now.
        let sp = e.span();
        if let Some(ids) = self.lent_at.get(&(sp.start, sp.end)) {
            return Src { new: Vec::new(), shared: ids.clone() };
        }
        match e {
            Expr::Unary { op: op @ (UnOp::Ref | UnOp::RefMut), expr, .. } => match place_of(expr) {
                // A place behind a reference (`&c.xs` with `c: &mut C`) is a reborrow: it lends
                // that place of the referent and keeps the loans the reference holds.
                Some(p) => match self.root_binding(&p) {
                    Some(b) if b.param_ref || is_ref(&b.ty) => Src {
                        new: vec![(p, matches!(op, UnOp::RefMut), e.span())],
                        shared: b.loans.clone(),
                    },
                    Some(_) => Src {
                        new: vec![(p, matches!(op, UnOp::RefMut), e.span())],
                        shared: Vec::new(),
                    },
                    None if self.is_gone(&p) => Src {
                        new: vec![(p, matches!(op, UnOp::RefMut), e.span())],
                        shared: Vec::new(),
                    },
                    None => Src::default(),
                },
                None => self.sources(expr),
            },
            Expr::Ident { name, .. } => Src {
                new: Vec::new(),
                shared: self.lookup(name).map(|b| b.loans.clone()).unwrap_or_default(),
            },
            Expr::Field { base, .. } => {
                if self.ty_of(e).is_some_and(|t| !self.ref_carrying(&t)) {
                    Src::default()
                } else {
                    self.sources(base)
                }
            }
            Expr::Call { func, args, .. } => {
                // A reference returned from a call becomes live at the call boundary, after
                // the temporary argument/receiver borrows used to evaluate that call.
                let result_span = e.span();
                if !self.ty_of(e).is_some_and(|t| self.ref_carrying(&t)) {
                    return Src::default();
                }
                let fname = match func.as_ref() {
                    Expr::Ident { name, .. } => Some(name.as_str()),
                    _ => None,
                };
                if matches!(fname, Some(crate::ir::ARRAY_STRING_AT | crate::ir::ARRAY_STRING_AT_MUT)) {
                    let mut out = Src::default();
                    if let Some(place) = array_loan_place(args, 3) {
                        if self.root_binding(&place).is_some() || self.is_gone(&place) {
                            out.new.push((place, fname == Some(crate::ir::ARRAY_STRING_AT_MUT), result_span));
                        }
                    }
                    return out;
                }
                // Dict slot references originate exclusively in the receiver.
                // The key is read during lookup and never retained by the loan.
                if matches!(fname, Some("dict_at" | "dict_at_mut" | "dict_setdefault" | "$dict_nested_at" | "$dict_nested_slot")) {
                    let Some(receiver) = args.first() else { return Src::default() };
                    let mut out = self.sources(receiver);
                    let place = match receiver {
                        Expr::Unary { op: UnOp::Ref | UnOp::RefMut, expr, .. } => place_of(expr),
                        _ => place_of(receiver),
                    };
                    if let Some(p) = place {
                        if self.root_binding(&p).is_some() {
                            out.new.push((p, matches!(fname, Some("dict_at_mut" | "dict_setdefault" | "$dict_nested_slot")), result_span));
                        }
                    }
                    return out;
                }
                // `thread_spawn(f(a…))`: the thread keeps every loan its arguments carry or make
                // (`&x` lends `x` to the thread), whatever `f` returns.
                if fname == Some("thread_spawn") {
                    let mut out = Src::default();
                    if let Some(Expr::Call { func: inner, args: inner_args, .. }) = args.first() {
                        let iname = match inner.as_ref() {
                            Expr::Ident { name, .. } => Some(name.as_str()),
                            _ => None,
                        };
                        for (i, a) in inner_args.iter().enumerate() {
                            out.merge(self.sources(a));
                            let k = self.param_kind(iname, i);
                            if matches!(k, ParamKind::Shared | ParamKind::Mut) && !matches!(a, Expr::Unary { .. }) {
                                if let Some(p) = place_of(a) {
                                    if self.root_binding(&p).is_some_and(|b| !b.param_ref && !is_ref(&b.ty)) {
                                        out.new.push((p, k == ParamKind::Mut, a.span()));
                                    }
                                }
                            }
                        }
                    }
                    return out;
                }
                let mut out = Src::default();
                let returned_param = fname.and_then(|name| self.returned_param(name));
                for (i, a) in args.iter().enumerate() {
                    if returned_param.is_some_and(|returned| returned != i) {
                        continue;
                    }
                    let pty = fname.and_then(|n| self.sigs.get(n)).and_then(|s| s.get(i));
                    if pty.is_some_and(|pt| !self.ref_carrying(pt)) {
                        continue;
                    }
                    out.merge(self.sources(a));
                    let k = self.param_kind(fname, i);
                    if matches!(k, ParamKind::Shared | ParamKind::Mut) {
                        if let Some(p) = place_of(a) {
                            if self.root_binding(&p).is_some_and(|b| !b.param_ref && !is_ref(&b.ty)) {
                                out.new.push((p, k == ParamKind::Mut, result_span));
                            }
                        }
                    }
                }
                out
            }
            Expr::If { then_block, elsifs, else_block, .. } => {
                let mut out = Src::default();
                if let Some(t) = &then_block.tail {
                    out.merge(self.sources(t));
                }
                for arm in elsifs {
                    if let Some(t) = &arm.body.tail {
                        out.merge(self.sources(t));
                    }
                }
                if let Some(b) = else_block {
                    if let Some(t) = &b.tail {
                        out.merge(self.sources(t));
                    }
                }
                out
            }
            Expr::Match { arms, .. } => {
                let mut out = Src::default();
                for arm in arms {
                    out.merge(self.sources(&arm.body));
                }
                out
            }
            Expr::Block(b) | Expr::On { body: b, .. } => {
                b.tail.as_ref().map(|t| self.sources(t)).unwrap_or_default()
            }
            Expr::To { expr, .. } | Expr::Try { expr, .. } => self.sources(expr),
            _ => Src::default(),
        }
    }

    /// Creates the loans of `src`, live at least up to `end`, and returns every loan id it names.
    fn mint(&mut self, src: Src, end: u32) -> Vec<usize> {
        let mut ids = src.shared;
        for (place, mutable, span) in src.new {
            let referent_end = match self.root_binding(&place) {
                Some(b) if !b.param_ref && !is_ref(&b.ty) => b.scope_end,
                None if self.is_gone(&place) => end.max(span.end),
                _ => u32::MAX,
            };
            self.loans.push(Loan {
                place,
                mutable,
                start: span.start,
                end: end.max(span.end),
                span,
                site: (span.start, span.end),
                referent_end,
                uses: vec![end.max(span.end)],
            });
            ids.push(self.loans.len() - 1);
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// `name = value`: a new local, or an assignment to one in scope. An assignment in the scope
    /// that declared the name replaces its loans; one in an inner scope (a branch, a loop body)
    /// adds to them, since the outer value may still be the old one.
    fn bind_value(&mut self, name: &str, anno: &Option<Type>, value: &Expr, span: Span, limit: u32) {
        let old_slot = self.slot_initializer;
        let at = value.span();
        self.slot_initializer = Some((at.start, at.end));
        self.walk_expr(value, Use::Move, limit);
        self.slot_initializer = old_slot;
        let src = self.sources(value);
        let ids = self.mint(src, value.span().end);
        let ty = self.bound_ty(anno, value, span);
        let cur = self.scopes.len() - 1;
        match self.lookup_depth(name) {
            Some(d) => {
                if let Some(b) = self.scopes[d].vars.get_mut(name) {
                    if d == cur {
                        if !ids.is_empty() {
                            b.param_ref = false;
                        }
                        b.loans = ids;
                        if !is_unknown(&ty) {
                            b.ty = ty;
                        }
                    } else {
                        b.loans.extend(ids);
                    }
                }
            }
            None => {
                self.bind(name, ty, false, ids);
            }
        }
    }

    /// Adds `ids` to the loans the root of `place` holds (a reference stored into it).
    fn attach(&mut self, place: &str, ids: Vec<usize>) {
        if ids.is_empty() {
            return;
        }
        let root = place.split('.').next().unwrap_or(place).to_string();
        if let Some(d) = self.lookup_depth(&root) {
            if let Some(b) = self.scopes[d].vars.get_mut(&root) {
                b.loans.extend(ids);
            }
        }
    }

    /// Whether writing through `e` goes through a shared reference.
    fn behind_shared(&self, e: &Expr) -> bool {
        let shared = |t: Option<Type>| matches!(t, Some(Type::Ref { mutable: false, .. }));
        match e {
            Expr::Ident { .. } => shared(self.ty_of(e)),
            Expr::Field { base, .. } => shared(self.ty_of(base)) || self.behind_shared(base),
            Expr::Unary { op: UnOp::Deref, expr, .. } => shared(self.ty_of(expr)) || self.behind_shared(expr),
            _ => false,
        }
    }

    /// Whether the field chain `e` starts at a call that lends its result (`xs.get(i)`, a fn
    /// `-> &T`), or passes through a reference on the way.
    fn lent_by_call(&self, e: &Expr) -> bool {
        let is_ref_ty = |t: Option<Type>| matches!(t, Some(Type::Ref { .. }));
        match e {
            Expr::Field { base, .. } => is_ref_ty(self.ty_of(e)) || self.lent_by_call(base),
            Expr::Call { func, .. } => {
                is_ref_ty(self.ty_of(e))
                    || matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "list_get" | "list_get_mut" | "list_option_get_ref" | "list_option_get_mut" | "dict_at" | "dict_at_mut" | "dict_setdefault" | "$dict_nested_at" | "$dict_nested_slot"))
            }
            _ => false,
        }
    }

    /// Whether `e` is reached through a reference (`r.f` with `r: &T`, or deeper).
    fn behind_ref(&self, e: &Expr) -> bool {
        let is = |t: Option<Type>| matches!(t, Some(Type::Ref { .. }));
        match e {
            Expr::Ident { name, .. } => is(self.ty_of(e)) || self.lookup(name).is_some_and(|b| b.from_ref),
            Expr::Field { base, .. } => is(self.ty_of(e)) || self.behind_ref(base),
            Expr::Unary { op: UnOp::Ref | UnOp::RefMut, .. } => true,
            _ => false,
        }
    }

    fn event(&mut self, place: String, span: Span, kind: EventKind) {
        self.hi = self.hi.max(span.end);
        self.events.push(Event { place, span, kind });
    }

    fn walk_block(&mut self, b: &Block, fn_tail: bool) {
        self.hi = self.hi.max(b.span.end);
        self.push(b.span.end);
        let limit = b.span.end;
        for st in &b.stmts {
            if let Stmt::Return { span, .. } = st {
                self.diverge.push((b.span, span.start));
            }
            self.walk_stmt(st);
        }
        if let Some(t) = &b.tail {
            self.walk_expr(t, Use::Move, limit);
            if fn_tail {
                self.returned(t);
            }
        }
        self.keep_threads_to_drop(b);
        if let Some(scope) = self.scopes.last() {
            let owned = scope.vars.iter().filter(|(_, v)| !v.param_ref && !is_ref(&v.ty));
            self.gone.extend(owned.map(|(k, _)| k.clone()));
        }
        self.pop();
    }

    /// SPEC «Hilos»: a `Thread` that its block does not join is joined by its glue at the end
    /// of the block, so what it was lent stays borrowed until then. A join inside a branch or a
    /// loop may not run: only one at the top level of the block ends the loans earlier.
    fn keep_threads_to_drop(&mut self, b: &Block) {
        let Some(scope) = self.scopes.last() else { return };
        let threads: Vec<String> = scope
            .vars
            .iter()
            .filter(|(_, v)| {
                matches!(&v.ty, Type::Named { name, .. } if name == "Thread" && !self.structs.contains_key(name))
                    && !v.loans.is_empty()
            })
            .map(|(k, _)| k.clone())
            .collect();
        for name in threads {
            let joined = b.stmts.iter().any(|st| match st {
                Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => joins_at_top(e, &name),
                Stmt::Let { init, .. } => joins_at_top(init, &name),
                Stmt::Assign { value, .. } => joins_at_top(value, &name),
                _ => false,
            }) || b.tail.as_ref().is_some_and(|t| joins_at_top(t, &name));
            if !joined {
                self.touch(&name, b.span.end);
            }
        }
    }

    fn walk_stmt(&mut self, st: &Stmt) {
        let limit = stmt_end(st);
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Let { name, init, ty, span, .. } => {
                self.bind_value(name, ty, init, *span, limit);
                if let Some(xs) = crate::infer::walked_from(init).filter(|_| ty.is_none()) {
                    self.note_walked(name, xs);
                }
            }
            Stmt::Assign { target, value, span } => {
                if let Expr::Ident { name, .. } = target {
                    self.bind_value(name, &None, value, value.span(), limit);
                    self.event(name.clone(), *span, EventKind::Mutation);
                    return;
                }
                self.walk_expr(value, Use::Move, limit);
                let src = self.sources(value);
                let ids = self.mint(src, value.span().end);
                if self.behind_shared(target) {
                    self.diags.push(Diagnostic::new(
                        ErrorCode::EBorrow,
                        "cannot assign through a `&` reference: it must be `&mut`",
                        *span,
                    ));
                }
                if let Some(place) = place_of(target) {
                    self.touch_root(&place, span.end);
                    self.attach(&place, ids);
                    self.event(place, *span, EventKind::Mutation);
                } else if let Expr::Unary { op: UnOp::Deref, expr, .. } = target {
                    // `*r = v` writes through `r`: nothing moves out of the reference, so only the
                    // reference itself is used.
                    if let Some(place) = place_of(expr) {
                        self.attach(&place, ids);
                    }
                    self.walk_expr(expr, Use::Read, limit);
                } else {
                    self.walk_expr(target, Use::Read, limit);
                }
            }
            Stmt::Expr(e) => self.walk_expr(e, Use::Read, limit),
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.walk_expr(v, Use::Move, limit);
                    self.returned(v);
                }
            }
            Stmt::Break { .. } => {}
            Stmt::While { cond, body, span } => {
                let outer = self.hi;
                self.hi = span.end;
                self.walk_expr(cond, Use::Read, span.end);
                self.walk_block(body, false);
                self.whiles.push(Span { end: self.hi, ..*span });
                self.hi = self.hi.max(outer);
            }
        }
    }

    fn touch_root(&mut self, place: &str, end: u32) {
        let root = place.split('.').next().unwrap_or(place).to_string();
        self.touch(&root, end);
    }

    fn temp_loan(&mut self, e: &Expr, end: u32) {
        let Some((place, mutable)) = self.ref_of(e) else { return };
        let sp = e.span();
        // A reborrow through a reference (`&r.f`, `&mut self.xs`) borrows the reference's own
        // referent, which this fn does not own: the loan the reference holds already covers it.
        let owned_root = self.root_binding(&place).is_some_and(|b| !b.param_ref && !is_ref(&b.ty));
        if self.root_binding(&place).is_some() {
            // Behind a reference the referent is not a local of this fn: no scope to outlive.
            let referent_end = if owned_root {
                self.root_binding(&place).map(|b| b.scope_end).unwrap_or(u32::MAX)
            } else {
                u32::MAX
            };
            self.loans.push(Loan {
                place: place.clone(),
                mutable,
                start: sp.start,
                end: end.max(sp.end),
                span: sp,
                site: (sp.start, sp.end),
                referent_end,
                uses: vec![end.max(sp.end)],
            });
        }
        if !owned_root && mutable {
            if let Expr::Unary { expr, .. } = e {
                if self.behind_shared(expr) || matches!(self.ty_of_root(&place), Some(Type::Ref { mutable: false, .. })) {
                    self.diags.push(Diagnostic::new(
                        ErrorCode::EBorrow,
                        format!("cannot borrow `{place}` as `&mut` through a `&` reference"),
                        sp,
                    ));
                }
            }
        }
        self.touch_root(&place, sp.end);
    }

    fn ty_of_root(&self, place: &str) -> Option<Type> {
        self.root_binding(place).map(|b| b.ty.clone())
    }

    fn walk_expr(&mut self, e: &Expr, use_kind: Use, limit: u32) {
        match e {
            Expr::Ident { name, span } => {
                self.touch(name, span.end);
                if self.lookup(name).is_none() {
                    return;
                }
                let moves = use_kind == Use::Move
                    && self.lookup(name).is_some_and(|b| !self.copy_ty(&b.ty) && !(b.from_ref && self.lent_here(*span)));
                if self.lent_here(*span) {
                    self.note_lent(name, *span);
                }
                if use_kind == Use::Move && !self.publish_moves && self.lookup(name).is_some_and(|b| b.from_ref) {
                    let owned = self
                        .types
                        .get(&(span.start, span.end))
                        .is_some_and(|t| !is_unknown(t) && !is_ref(t) && !self.copy_ty(t));
                    if owned {
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EBorrow,
                            format!("cannot move `{name}` out of a reference: use `.clone()`"),
                            *span,
                        ));
                    }
                }
                let kind = if moves { EventKind::Move } else { EventKind::Read };
                self.event(name.clone(), *span, kind);
            }
            Expr::Field { base, span, .. } => {
                if let Some(place) = place_of(e) {
                    self.touch_root(&place, span.end);
                    if self.root_binding(&place).is_none() {
                        return;
                    }
                    let moves = use_kind == Use::Move && self.ty_of(e).is_none_or(|t| !self.copy_ty(&t));
                    // SPEC «Memoria»: a non-`Copy` value does not move out of a reference.
                    let known_owned = self.ty_of(e).is_some_and(|t| !is_unknown(&t) && !is_ref(&t) && !self.copy_ty(&t));
                    if moves && known_owned && !self.publish_moves && self.behind_ref(base) {
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EBorrow,
                            format!("cannot move `{place}` out of a reference: use `.clone()`"),
                            *span,
                        ));
                    }
                    // Rust E0509: `drop` would run on a value with a field moved out (subplan 20, D5).
                    let base_drop = self.ty_of(base).is_some_and(|t| {
                        let mut t = &t;
                        while let Type::Ref { inner, .. } = t {
                            t = inner;
                        }
                        matches!(t, Type::Named { name, .. } if self.structs.get(name).is_some_and(|d| d.has_drop()))
                    });
                    if moves && known_owned && base_drop && !self.publish_moves {
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EMoved,
                            format!("cannot move `{place}` out of a value with `Drop`"),
                            *span,
                        ));
                    }
                    let kind = if moves { EventKind::Move } else { EventKind::Read };
                    self.event(place, *span, kind);
                } else {
                    // A field of what a call lends (`xs.get(i).name`, `first(xs).name`): taking a
                    // non-`Copy` one by value moves it out of the reference (Rust E0507).
                    let owned = self.ty_of(e).is_some_and(|t| !is_unknown(&t) && !is_ref(&t) && !self.copy_ty(&t));
                    if use_kind == Use::Move && owned && !self.publish_moves && self.lent_by_call(base) {
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EBorrow,
                            "cannot move a field out of a reference: use `.clone()` or `&`",
                            *span,
                        ));
                    }
                    self.walk_expr(base, Use::Read, limit);
                }
            }
            Expr::Unary { op, expr, span } => match op {
                UnOp::Ref | UnOp::RefMut => {
                    if let Some(p) = place_of(expr) {
                        self.note_lent(&p, *span);
                    }
                    if self.ref_of(e).is_some() {
                        self.temp_loan(e, span.end);
                    } else {
                        self.walk_expr(expr, Use::Read, limit);
                    }
                }
                UnOp::Deref => {
                    // Only a use by value moves out of the reference: `(*r).len()`, `*r + "x"`
                    // (`+` lends its operands) and `*r = v` only read or write through it.
                    if matches!(use_kind, Use::Move) && self.deref_moves_out(expr, e) {
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EBorrow,
                            "cannot move a non-Copy value out of a reference",
                            *span,
                        ));
                    }
                    self.walk_expr(expr, Use::Read, limit);
                }
                UnOp::Neg | UnOp::Not => self.walk_expr(expr, Use::Read, limit),
            },
            Expr::Call { func, args, span, .. } => {
                let fname = match func.as_ref() {
                    Expr::Ident { name, .. } => Some(name.clone()),
                    _ => None,
                };
                // A slot reference used directly (`d.a.len()`, `d.a + "x"`, `f(d.at(k))`) is a
                // temporary loan of the `Dict` that ends with the expression, as in Rust.
                // A named local and an owned field of it are stable places.
                // Keep reference paths, temporary maps and parameters gated
                // until the reborrow/escape rules are fully audited.
                if matches!(fname.as_deref(), Some("dict_at" | "dict_at_mut" | "dict_setdefault" | "$dict_nested_at" | "$dict_nested_slot")) {
                    let nested = matches!(fname.as_deref(), Some("$dict_nested_at" | "$dict_nested_slot"));
                    let valid = args.first().is_some_and(|receiver| {
                        let place = match receiver {
                            Expr::Unary { op: UnOp::RefMut, expr, .. } => place_of(expr),
                            _ => place_of(receiver),
                        };
                        place.is_some_and(|place| {
                            let root = place.split('.').next().unwrap_or(&place);
                            let binding = self.root_binding(&place);
                            let explicit_mut = matches!(receiver, Expr::Unary { op: UnOp::RefMut, .. });
                            let local_owned = self.lookup_depth(root).is_some_and(|depth| depth > 0)
                                && binding.is_some_and(|b| !b.param_ref && !is_ref(&b.ty))
                                && (explicit_mut || !self.behind_ref(receiver))
                                && !self.behind_shared(receiver);
                            let exclusive_ref = nested
                                && binding.is_some_and(|b| matches!(b.ty, Type::Ref { mutable: true, .. }))
                                && !self.behind_shared(receiver);
                            local_owned || exclusive_ref
                        })
                    });
                    if !valid {
                        self.diags.push(Diagnostic::new(ErrorCode::EBorrow,
                            "dictionary slot lookup requires an owned local receiver or an exclusive mutable reference", *span));
                    }
                }
                if fname.as_deref() == Some("$dict_nested_put_owned") {
                    let valid_value = matches!(args.last(), Some(Expr::Ident { name, .. })
                        if self.lookup_depth(name).is_some()
                            && self.lookup(name).is_some_and(|b| !b.param_ref && !is_ref(&b.ty)));
                    if !valid_value {
                        self.diags.push(Diagnostic::new(ErrorCode::EBorrow,
                            "nested owned assignment requires an owned local or parameter replacement", *span));
                    }
                }
                // A temporary `&` passed as an argument lives until the call returns.
                let call_end = span.end;
                if fname.is_none() {
                    self.walk_expr(func, Use::Read, call_end);
                }
                let mut receiver: Option<(String, Span, ParamKind)> = None;
                for (i, a) in args.iter().enumerate() {
                    // The internal handle is only an address. The actual
                    // read/write event is the slot operation below, after
                    // evaluation of its remaining operands.
                    if i == 0 && fname.as_deref().is_some_and(|n|
                        crate::ir::is_owned_array_op(n) && n != crate::ir::ARRAY_STRING_RESERVE) {
                        continue;
                    }
                    let kind = self.param_kind(fname.as_deref(), i);
                    if let Some((_, mutable)) = self.ref_of(a) {
                        if kind == ParamKind::Mut && !mutable {
                            self.diags.push(Diagnostic::new(
                                ErrorCode::EBorrow,
                                "this argument is mutated: it must be `&mut`",
                                a.span(),
                            ));
                        }
                        self.temp_loan(a, call_end);
                    } else if fname
                        .as_deref()
                        .is_some_and(|n| {
                            crate::ownership::operand_is_moved(n, i, args.len()) || self.is_ctor(n)
                        })
                    {
                        self.walk_expr(a, Use::Move, call_end);
                    } else if kind == ParamKind::Value {
                        // A by-value parameter takes the value (SPEC «Memoria»), also of a fn of
                        // another module (`set_extern_sigs`): a non-`Copy` argument moves.
                        self.walk_expr(a, Use::Move, call_end);
                    } else if kind == ParamKind::Mut && matches!(a, Expr::Call { func, .. }
                        if matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "dict_at" | "$dict_nested_at")))
                    {
                        // `d.xs.push(1)`, `d.a.b.push(1)`: a read lends the value as `&V` (SPEC
                        // «Lectura»), which cannot be mutated through.
                        self.diags.push(Diagnostic::new(
                            ErrorCode::EBorrow,
                            "cannot mutate a dictionary value through the `&` reference of a read: it must be `&mut`",
                            a.span(),
                        ));
                        self.walk_expr(a, Use::Read, call_end);
                    } else if kind == ParamKind::Mut && matches!(a, Expr::Call { func, .. }
                        if matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "dict_at_mut" | "dict_setdefault")))
                    {
                        // `d.setdefault(k, v).push(x)`: the slot reference is handed to the call
                        // that mutates through it, a temporary loan until that call ends.
                        self.walk_expr(a, Use::Move, call_end);
                    } else if kind == ParamKind::Mut && place_of(a).is_some() && fname.as_deref() != Some("mutex_enter") {
                        // `m.enter()` mutates nothing in `m` (the lock is interior); its loan is
                        // the exclusive one `sources` gives the result.
                        // Autoref (`xs.push(v)`, `c.add(1)`): the exclusive loan starts when the
                        // call does, after the other arguments are evaluated.
                        let place = place_of(a).unwrap_or_default();
                        self.touch_root(&place, a.span().end);
                        if self.behind_shared(a) || matches!(self.ty_of(a), Some(Type::Ref { mutable: false, .. })) {
                            self.diags.push(Diagnostic::new(
                                ErrorCode::EBorrow,
                                format!("cannot mutate `{place}` through a `&` reference: it must be `&mut`"),
                                a.span(),
                            ));
                        }
                        receiver = Some((place, a.span(), kind));
                    } else {
                        self.walk_expr(a, Use::Read, call_end);
                    }
                }
                if let Some((place, sp, _)) = receiver {
                    let at = Span { start: call_end, end: call_end, ..sp };
                    self.event(place, at, EventKind::Mutation);
                }
                if let Some(n) = fname.as_deref() {
                    let access = match n {
                        crate::ir::ARRAY_STRING_AT => array_loan_place(args, 3).map(|p| (p, EventKind::Read)),
                        crate::ir::ARRAY_STRING_TAKE | crate::ir::ARRAY_STRING_AT_MUT => array_loan_place(args, 3).map(|p| (p, EventKind::Mutation)),
                        crate::ir::ARRAY_STRING_REPLACE | crate::ir::ARRAY_STRING_APPEND =>
                            array_loan_place(args, 2).map(|p| (p, EventKind::Mutation)),
                        crate::ir::ARRAY_STRING_DROP_PREFIX => args.first().and_then(place_of)
                            .map(|p| (p, EventKind::Mutation)),
                        _ => None,
                    };
                    if let Some((place, kind)) = access {
                        self.event(place, Span { start: call_end, end: call_end, ..*span }, kind);
                    }
                }
                // A nested slot lookup is a temporary loan until its parent
                // call finishes. Without it, f(d.at_mut(k), d.at_mut(j))
                // could pass overlapping mutable references.
                for arg in args {
                    if matches!(arg, Expr::Call { func, .. }
                        if matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "dict_at" | "dict_at_mut" | "dict_setdefault" | "$dict_nested_at" | "$dict_nested_slot" | crate::ir::ARRAY_STRING_AT | crate::ir::ARRAY_STRING_AT_MUT))) {
                        let src = self.sources(arg);
                        self.mint(src, call_end);
                    }
                }
                // A reference stored into a container makes the container hold its loans.
                if let Some(n) = fname.as_deref() {
                    let stored = match n {
                        "list_push" => args.get(1),
                        "list_set" | "dict_put" => args.get(2),
                        "$dict_nested_put_owned" => args.last(),
                        _ => None,
                    };
                    if let (Some(v), Some(dst)) = (stored, args.first()) {
                        let src = self.sources(v);
                        let ids = self.mint(src, call_end);
                        let target = match dst {
                            Expr::Unary { op: UnOp::Ref | UnOp::RefMut, expr, .. } => place_of(expr),
                            _ => place_of(dst),
                        };
                        if let Some(place) = target {
                            self.attach(&place, ids);
                        }
                    }
                }
            }
            Expr::Binary { left, right, .. } => {
                self.walk_expr(left, Use::Read, limit);
                self.walk_expr(right, Use::Read, limit);
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.walk_expr(cond, Use::Read, limit);
                let mut group = vec![then_block.span];
                group.extend(elsifs.iter().map(|a| a.body.span));
                group.extend(else_block.iter().map(|b| b.span));
                self.groups.push(group);
                self.walk_block(then_block, false);
                for arm in elsifs {
                    self.walk_expr(&arm.cond, Use::Read, limit);
                    self.walk_block(&arm.body, false);
                }
                if let Some(b) = else_block {
                    self.walk_block(b, false);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                // SPEC «Memoria»: a pattern that binds a non-`Copy` payload of an owned scrutinee
                // moves it out (a partial move of the scrutinee). Through `&`, it borrows.
                let owned = matches!(scrutinee.as_ref(), Expr::Ident { .. } | Expr::Field { .. })
                    && !self.behind_ref(scrutinee);
                let sty = self.ty_of(scrutinee);
                let by_ref = self.behind_ref(scrutinee) || matches!(sty, Some(Type::Ref { .. }));
                let moves = owned
                    && !self.publish_moves
                    && sty.as_ref().is_some_and(|t| {
                        !is_unknown(t) && !self.copy_ty(t) && match_moves(t, arms, &self.structs)
                    });
                self.walk_expr(scrutinee, if moves { Use::Move } else { Use::Read }, limit);
                let held = self.sources(scrutinee).shared;
                let shared = by_ref
                    && !matches!(sty, Some(Type::Ref { mutable: true, .. }));
                let lent = if shared { self.scrutinee_loans(scrutinee) } else { held.clone() };
                self.groups.push(arms.iter().map(arm_extent).collect());
                for arm in arms {
                    self.push(arm_extent(arm).end.max(limit));
                    let mut names = Vec::new();
                    pattern_names(&arm.pattern, &mut names);
                    for n in names {
                        // A binder of a `Copy` payload (`Err(e)` of a `Result[Int, E]` with `E` of
                        // scalars) is a copy, also through a reference (`match k` with `k: &K`
                        // reads the `Int` out): it gets its type, so handing it on publishes no move.
                        let sty_val = match &sty {
                            Some(Type::Ref { inner, .. }) => Some(inner.as_ref().clone()),
                            t => t.clone(),
                        };
                        let copy_ty = sty_val
                            .as_ref()
                            .and_then(|t| binder_type(&arm.pattern, t, &n))
                            .filter(|ft| is_copy(ft, &self.structs));
                        // A copy borrows nothing, unless it is used as a `&T` (`lent`).
                        let loans = if copy_ty.is_some() { held.clone() } else { lent.clone() };
                        self.bind(&n, copy_ty.unwrap_or_else(|| named("Unknown", arm.span)), false, loans);
                        if by_ref && !is_variant_name(&n) {
                            if let Some(b) = self.scopes.last_mut().and_then(|s| s.vars.get_mut(&n)) {
                                b.from_ref = true;
                                b.lent = lent.clone();
                            }
                        }
                    }
                    self.walk_expr(&arm.body, use_kind, limit);
                    self.pop();
                }
            }
            Expr::Block(b) | Expr::On { body: b, .. } => self.walk_block(b, false),
            Expr::To { expr, .. } | Expr::Try { expr, .. } => self.walk_expr(expr, Use::Move, limit),
            Expr::Lambda { body, .. } => self.walk_expr(body, Use::Read, limit),
            Expr::TensorLit { rows, .. } => {
                for row in rows {
                    for c in row {
                        self.walk_expr(c, Use::Read, limit);
                    }
                }
            }
            Expr::String { parts, span, .. } => {
                for part in parts {
                    if let StringPart::Interp(name) = part {
                        self.touch(name, span.end);
                        if self.lookup(name).is_some() {
                            self.event(name.clone(), *span, EventKind::Read);
                        }
                    }
                }
            }
            Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } => {}
        }
    }

    /// `x` of a `for` over the borrowed `xs`: a `Copy` element is a value, and used as the `&T`
    /// its place asks for it borrows what `xs` does. Any other one is already a `&T`.
    fn note_walked(&mut self, x: &str, xs: &str) {
        let lent = self.lookup(xs).map(|b| b.loans.clone()).unwrap_or_default();
        let Some(d) = self.lookup_depth(x) else { return };
        if let Some(b) = self.scopes[d].vars.get_mut(x).filter(|b| !is_ref(&b.ty)) {
            b.from_ref = true;
            b.lent = lent;
        }
    }

    /// The expression at `span` lends `place`: when its root is a payload bound through a
    /// reference, what it borrows from is what the pattern matches.
    fn note_lent(&mut self, place: &str, span: Span) {
        if let Some(b) = self.root_binding(place).filter(|b| b.from_ref) {
            let ids = b.lent.clone();
            self.lent_at.insert((span.start, span.end), ids);
        }
    }

    /// The loans of the referent of the scrutinee `e`, for the payloads an arm binds.
    fn scrutinee_loans(&mut self, e: &Expr) -> Vec<usize> {
        let src = self.sources(e);
        let mut ids = self.mint(src, e.span().end);
        if let Some(b) = place_of(e).and_then(|p| self.root_binding(&p)) {
            ids.extend(if b.from_ref { &b.lent } else { &b.loans });
        }
        ids
    }

    /// The name at `span` is a payload lent as the `&T` its place asks for (`lend_payload` in
    /// `infer.rs`): a `&T` is `Copy`.
    fn lent_here(&self, span: Span) -> bool {
        matches!(self.types.get(&(span.start, span.end)), Some(Type::Ref { mutable: false, .. }))
    }

    fn deref_moves_out(&self, operand: &Expr, deref_expr: &Expr) -> bool {
        let sp = deref_expr.span();
        if let Some(ty) = self.types.get(&(sp.start, sp.end)) {
            return !self.copy_ty(ty);
        }
        match self.ty_of(operand) {
            Some(Type::Ref { inner, .. }) => !self.copy_ty(&inner),
            _ => false,
        }
    }

    /// A returned reference (or a value that stores one) must come from a reference parameter:
    /// every loan this fn created refers to one of its own locals.
    fn returned(&mut self, e: &Expr) {
        if !self.ret_refs {
            return;
        }
        let src = self.sources(e);
        let own_new = src.new.iter().any(|(p, _, _)| {
            self.root_binding(p).is_some_and(|b| !b.param_ref && !is_ref(&b.ty))
        });
        let own_shared = src.shared.iter().any(|id| {
            self.loans.get(*id).is_some_and(|l| l.referent_end != u32::MAX)
        });
        if own_new || own_shared {
            self.diags.push(Diagnostic::new(
                ErrorCode::EBorrow,
                "returning a reference to a local",
                e.span(),
            ));
        }
    }

    /// Whether control at `at` can get to `u` (`u > at`), for a loan that starts at `start`.
    /// Sibling branches do not reach each other, and nothing follows a block's `return`; a loop
    /// that began after the loan brings the next iteration back, so there it is reachable.
    fn reachable(&self, at: u32, u: u32, start: u32) -> bool {
        let within = |sp: &Span, x: u32| x >= sp.start && x <= sp.end;
        for (block, ret) in &self.diverge {
            if within(block, at) && at <= *ret && u > block.end {
                return false;
            }
        }
        for g in &self.groups {
            let bi = g.iter().position(|sp| within(sp, at));
            let bj = g.iter().position(|sp| within(sp, u));
            if let (Some(i), Some(j)) = (bi, bj) {
                if i != j {
                    let looped = self
                        .whiles
                        .iter()
                        .any(|w| w.start > start && w.start <= g[i].start && g[i].end <= w.end);
                    if !looped {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// `at` is in a branch of an `if` or a `match` whose sibling makes the loan
    /// (`if c { &mut b } else { &mut b }`): the paths through `at` never made it.
    fn sibling_branch(&self, loan: &Loan, at: u32) -> bool {
        self.groups.iter().any(|g| {
            let of = |x: u32| g.iter().position(|sp| x >= sp.start && x <= sp.end);
            matches!((of(loan.start), of(at)), (Some(i), Some(j)) if i != j)
        })
    }

    fn live_after(&self, loan: &Loan, at: u32) -> bool {
        at >= loan.start && !self.sibling_branch(loan, at) && loan.uses.iter().any(|u| *u > at && self.reachable(at, *u, loan.start))
    }

    fn finish(&mut self) {
        for loan in &mut self.loans {
            for w in &self.whiles {
                // A reference from before the loop, used inside it, is used again next iteration.
                if loan.start < w.start && loan.uses.iter().any(|u| *u >= w.start && *u <= w.end) {
                    loan.uses.push(w.end);
                    loan.end = loan.end.max(w.end);
                }
            }
        }
        let loans = self.loans.clone();
        let mut diags = Vec::new();
        for loan in &loans {
            if loan.uses.iter().any(|u| *u > loan.referent_end) {
                diags.push(Diagnostic::new(
                    ErrorCode::EBorrow,
                    format!("`{}` does not live long enough: a reference to it is used after its scope", loan.place),
                    loan.span,
                ));
            }
        }
        for (i, x) in loans.iter().enumerate() {
            for y in loans.iter().skip(i + 1) {
                if x.site == y.site || !overlaps(&x.place, &y.place) || !(x.mutable || y.mutable) {
                    continue;
                }
                let (a, b) = if x.start <= y.start { (x, y) } else { (y, x) };
                if self.live_after(a, b.start) {
                    diags.push(Diagnostic::new(
                        ErrorCode::EBorrow,
                        format!("`{}` is already borrowed (by the `&` of line {})", shortest(&a.place, &b.place), a.span.line),
                        b.span,
                    ));
                }
            }
        }
        for m in &self.events {
            let at = m.span.start;
            for loan in &loans {
                if !overlaps(&m.place, &loan.place) {
                    continue;
                }
                // The expression that creates the loan reads its own place.
                if at >= loan.site.0 && at <= loan.site.1 {
                    continue;
                }
                if m.kind == EventKind::Read && !loan.mutable {
                    continue;
                }
                if self.live_after(loan, at) {
                    diags.push(Diagnostic::new(
                        ErrorCode::EBorrow,
                        format!("`{}` is already borrowed (by the `&` of line {})", m.place, loan.span.line),
                        m.span,
                    ));
                    break;
                }
            }
        }
        self.diags.extend(diags);
        self.diags.sort_by_key(|d| (d.span.start, d.span.end));
        self.diags.dedup_by_key(|d| (d.span.start, d.span.end));
    }
}

fn is_unknown(ty: &Type) -> bool {
    matches!(ty, Type::Named { name, .. } if name == "Unknown")
}

/// The names a pattern binds.
pub(crate) fn pattern_names(p: &Pattern, out: &mut Vec<String>) {
    match p {
        Pattern::Ident(n, _) => out.push(n.clone()),
        Pattern::Variant { args, .. } => {
            for a in args {
                pattern_names(a, out);
            }
        }
        Pattern::Wild(_) | Pattern::Int(..) | Pattern::Str(..) | Pattern::Regex(..) | Pattern::Symbol(..) => {}
    }
}

/// An arm from its pattern to the last thing its body evaluates: the span of a binary expression is
/// the one of its operator.
fn arm_extent(arm: &MatchArm) -> Span {
    let end = arm.body.span().end.max(crate::mapping_access::extent_end(&arm.body));
    Span { end, ..arm.span }
}

fn stmt_end(st: &Stmt) -> u32 {
    match st {
        Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
        Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
        Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
        Stmt::Let { span, .. }
        | Stmt::Assign { span, .. }
        | Stmt::Return { span, .. }
        | Stmt::Break { span }
        | Stmt::While { span, .. } => span.end,
        Stmt::Expr(e) => e.span().end,
    }
}

fn ref_of(e: &Expr) -> Option<(String, bool)> {
    match e {
        Expr::Unary { op: UnOp::Ref, expr, .. } => place_of(expr).map(|p| (p, false)),
        Expr::Unary { op: UnOp::RefMut, expr, .. } => place_of(expr).map(|p| (p, true)),
        _ => None,
    }
}

// The root is the real lexical backing binding, not the index or prefix.
// A dynamic projection overlaps every slot but never another backing array.
fn array_loan_place(args: &[Expr], index: usize) -> Option<String> {
    let Expr::Ident { name, .. } = args.first()? else { return None };
    if !name.starts_with("$array_storage_") { return None; }
    let root = format!("{name}.$slots");
    match args.get(index)? {
        Expr::Int { value, .. } => Some(format!("{root}.{value}")),
        _ => Some(root),
    }
}

fn place_of(e: &Expr) -> Option<String> {
    match e {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Field { base, field, .. } => place_of(base).map(|p| format!("{p}.{field}")),
        _ => None,
    }
}

fn shortest<'b>(a: &'b str, b: &'b str) -> &'b str {
    if a.len() <= b.len() { a } else { b }
}

fn overlaps(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
}

fn named(name: &str, span: Span) -> Type {
    Type::Named {
        name: name.to_string(),
        args: vec![],
        span,
    }
}

fn is_copy(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    fn rec(ty: &Type, structs: &HashMap<String, StructDef>, seen: &mut Vec<String>) -> bool {
        match ty {
            Type::Named { name, .. } | Type::Qualified { name, .. } => {
                if matches!(name.as_str(), "Int" | "Float" | "Bool" | "Unit" | "Unknown" | "Symbol") {
                    return true;
                }
                if seen.iter().any(|s| s == name) {
                    return false;
                }
                seen.push(name.clone());
                // A struct with `Drop` is never `Copy` (subplan 20, D2).
                let ok = structs.get(name).is_some_and(|def| {
                    !def.has_drop() && def.fields.iter().all(|f| rec(&f.ty, structs, seen))
                });
                seen.pop();
                ok
            }
            Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
            Type::Ref { mutable, .. } => !mutable,
        }
    }
    rec(ty, structs, &mut Vec::new())
}
