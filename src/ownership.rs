use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::string_expr::StringEnv;
use crate::diag::{Diagnostic, ErrorCode, DiagResult};
use crate::span::Span;
use crate::typed::ExprTypeEntry;

/// What the tracker knows beyond the syntax of one fn: the inferred type of each
/// expression, each user fn's parameter modes, and the names that build a value
/// (struct and enum constructors), whose arguments move into it.
#[derive(Default)]
struct Sig {
    tparams: Vec<String>,
    params: Vec<Type>,
}

#[derive(Default)]
struct Typed {
    types: HashMap<(u32, u32), Type>,
    modes: HashMap<String, Vec<ParamMode>>,
    sigs: HashMap<String, Sig>,
    ctors: HashSet<String>,
    structs: HashMap<String, StructDef>,
}

thread_local! {
    static TYPED: RefCell<Typed> = RefCell::new(Typed::default());
    /// Set while checking moves. Inference of `borrow`/`take` (still used by
    /// `sal fmt`) keeps the old rule.
    static STRICT_MOVES: Cell<bool> = const { Cell::new(false) };
}

struct StrictMoves;

impl StrictMoves {
    fn enter() -> Self {
        STRICT_MOVES.with(|c| c.set(true));
        StrictMoves
    }
}

impl Drop for StrictMoves {
    fn drop(&mut self) {
        STRICT_MOVES.with(|c| c.set(false));
    }
}

fn strict_moves() -> bool {
    STRICT_MOVES.with(|c| c.get())
}

/// Loads the parameter modes of `prog` as `check_borrows` does, for a lowering that runs
/// without the checks (`bootstrap_ir_text`): `operand_is_moved` reads them, and the moves the
/// borrow checker publishes for the drops pass depend on it.
pub fn load_param_modes(prog: &Program) {
    load_program(&infer_param_modes(prog));
}

/// Runs `f` with the parameter modes of `prog` loaded and moves checked as in `check_borrows`
/// (a by-value non-`Copy` parameter moves its argument): the moves the borrow checker publishes
/// for the lowering of `prog` are the ones it checked.
/// Runs `f` with the modes already loaded and strict moves on (the loan walk of `check_borrows`).
pub(crate) fn with_strict_moves<R>(f: impl FnOnce() -> R) -> R {
    let _strict = StrictMoves::enter();
    f()
}

pub fn with_checked_moves<R>(prog: &Program, f: impl FnOnce() -> R) -> R {
    load_param_modes(prog);
    let _strict = StrictMoves::enter();
    f()
}

fn load_program(prog: &Program) {
    TYPED.with(|t| {
        let mut t = t.borrow_mut();
        t.modes.clear();
        t.sigs.clear();
        t.ctors.clear();
        t.types.clear();
        t.structs = collect_structs(prog);
        for item in &prog.items {
            match item {
                Item::Fn(f) => {
                    t.modes.insert(f.name.clone(), f.params.iter().map(|p| p.mode).collect());
                    t.sigs.insert(
                        f.name.clone(),
                        Sig {
                            tparams: f.type_params.clone(),
                            params: f.params.iter().map(|p| p.ty.clone()).collect(),
                        },
                    );
                }
                Item::Struct(sd) => {
                    t.ctors.insert(sd.name.clone());
                }
                Item::Enum(e) => {
                    for v in &e.variants {
                        if !v.fields.is_empty() {
                            t.ctors.insert(v.name.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    });
}

fn load_fn_types(entries: &[ExprTypeEntry]) {
    TYPED.with(|t| {
        let mut t = t.borrow_mut();
        t.types.clear();
        for e in entries {
            t.types.insert((e.span_start, e.span_end), e.ty.clone());
        }
    });
}

fn call_moves_arg(name: &str, i: usize, nargs: usize) -> bool {
    if i >= nargs {
        return false;
    }
    match name {
        "list_push" => return i == 1,
        "list_set" | "dict_put" => return i == 2,
        // The default of `d.get(k, v)`, `d.pop(k, v)` and `d.setdefault(k, v)` moves into the
        // call (stored, returned or released there); `d.update(other)` consumes `other`.
        "dict_get_or" | "dict_pop_or" | "dict_setdefault" => return i == 2,
        "dict_update" => return i == 1,
        "$dict_nested_put_owned" => return nargs >= 4 && i == nargs - 1,
        n if crate::ir::is_owned_array_op(n) => return crate::ir::owned_array_takes_arg(n, i, nargs),
        // `enum_set(e, i, v)` stores `v` in payload `i` of the box (and releases the old one).
        "enum_set" => return i == 2,
        // SPEC «Hilos»: `t.join()` consumes the thread; `ch.send(v)` moves `v` into the channel;
        // `thread_spawn(f(a…))` takes the call, whose arguments move as for `f(a…)`.
        "thread_join" | "thread_spawn" => return i == 0,
        "chan_send" => return i == 1,
        "mutex_new" => return i == 0,
        // Free the shell of a container: the argument is consumed (the caller no longer releases it).
        "list_free_shell" | "enum_free_shell" => return i == 0,
        _ => {}
    }
    TYPED.with(|t| {
        let t = t.borrow();
        if t.ctors.contains(name) {
            return true;
        }
        // A by-value non-Copy parameter moves. `&T` and `&mut T` do not.
        // A bare type parameter stays on the inferred mode: it may be `Int`.
        if strict_moves() {
            // `keep` is still the arena mode: the caller retains the container.
            if t.modes.get(name).and_then(|m| m.get(i)) == Some(&ParamMode::Keep) {
                return false;
            }
            if let Some(sig) = t.sigs.get(name) {
                if let Some(ty) = sig.params.get(i) {
                    if !matches!(ty, Type::Ref { .. }) && !is_copy_type_ext(ty, &t.structs) {
                        let type_param = match ty {
                            Type::Named { name: n, .. } | Type::Qualified { name: n, .. } => {
                                sig.tparams.iter().any(|p| p == n)
                            }
                            _ => false,
                        };
                        if !type_param {
                            return true;
                        }
                    } else {
                        return false;
                    }
                }
            }
        }
        t.modes.get(name).is_some_and(|m| m.get(i) == Some(&ParamMode::Take))
    })
}

/// Whether argument `i` of `name` takes the value (the borrow checker uses this
/// so a move under a live loan is `E_BORROW`). Borrowing builtins and unknown
/// callees do not.
pub(crate) fn operand_is_moved(name: &str, i: usize, nargs: usize) -> bool {
    if crate::ir::is_owned_array_op(name) {
        return crate::ir::owned_array_takes_arg(name, i, nargs);
    }
    if name == "$dict_nested_put_owned" {
        return nargs >= 4 && i == nargs - 1;
    }
    if is_free_fn(name) {
        true
    } else if name == "list_set" && i == 2 {
        // `xs.set(i, v)` lends the list and the index and stores `v` (SPEC «Memoria»).
        true
    } else if is_borrow_fn(name) {
        false
    } else if is_move_fn(name) {
        true
    } else {
        call_moves_arg(name, i, nargs)
    }
}

/// The first half of `check_borrows`: the parameter modes and the writes to an `@frozen`
/// binding (`E_TYPE`). A use of a moved value (`E_MOVED`) is the borrow checker's
/// (`move_flow.rs`). Returns the program with the parameter modes, for the `@arena` check that
/// closes the pass.
pub(crate) fn check_moves(prog: &Program, infer: &crate::infer::InferOutput) -> DiagResult<Program> {
    let modded = infer_param_modes(prog);
    let _strict = StrictMoves::enter();
    load_program(&modded);
    for item in &modded.items {
        if let Item::Fn(f) = item {
            let entries = infer
                .expr_types_by_fn
                .iter()
                .find(|(fd, _)| fd.name == f.name)
                .map(|(_, e)| e.as_slice())
                .unwrap_or(&[]);
            load_fn_types(entries);
            check_frozen(f)?;
        }
    }
    Ok(modded)
}

/// The mode of each parameter, from its type (SPEC «Memoria»: `T` moves, `&T` and `&mut T`
/// lend). Nothing is inferred from the body, so one pass is enough.
///
/// - `Copy` types (`Int`, `Float`, `Bool`, and structs of only those) stay `Inferred`
///   (formatter prints no mode).
/// - `&T` / `&mut T` → `Borrow`; inside `@arena`, `&mut List` / `&mut Dict` → `Keep`.
/// - Any other type → `Take`.
/// - Explicit modes in the source AST are preserved.
///
/// The modes of the result are loaded for the move checks that read callee modes.
pub fn infer_param_modes(prog: &Program) -> Program {
    let structs = collect_structs(prog);
    let mut out = prog.clone();
    for item in &mut out.items {
        if let Item::Fn(f) = item {
            let arena = f.arena;
            for p in &mut f.params {
                if p.mode == ParamMode::Inferred {
                    p.mode = param_mode_by_type(&p.ty, arena, &structs);
                }
            }
        }
    }
    load_program(&out);
    out
}

fn collect_structs(prog: &Program) -> HashMap<String, StructDef> {
    let mut structs = HashMap::new();
    for item in &prog.items {
        if let Item::Struct(s) = item {
            structs.insert(s.name.clone(), s.clone());
        }
    }
    structs
}

fn param_mode_by_type(ty: &Type, arena: bool, structs: &HashMap<String, StructDef>) -> ParamMode {
    if is_copy_type_ext(ty, structs) {
        return ParamMode::Inferred;
    }
    if let Type::Ref { mutable, inner, .. } = ty {
        let container = matches!(inner.as_ref(), Type::Named { name, .. } if name == "List" || name == "Dict");
        return if arena && *mutable && container { ParamMode::Keep } else { ParamMode::Borrow };
    }
    ParamMode::Take
}

/// A write to a binding declared `@frozen` (or to a field of it) is `E_TYPE`, from its `let` on;
/// a lambda's body has its own bindings.
fn check_frozen(f: &FnDef) -> DiagResult<()> {
    let mut frozen = HashSet::new();
    frozen_block(&f.body, &mut frozen)
}

fn frozen_block(b: &Block, frozen: &mut HashSet<String>) -> DiagResult<()> {
    for st in &b.stmts {
        match st {
            Stmt::Let { name, init, frozen: is_frozen, .. } => {
                frozen_expr(init, frozen)?;
                if *is_frozen {
                    frozen.insert(name.clone());
                }
            }
            Stmt::Assign { target, value, span } => {
                if let Some(name) = frozen_assign_name(target) {
                    if frozen.contains(name) {
                        return Err(vec![Diagnostic::new(
                            ErrorCode::EType,
                            format!("`{name}` is @frozen and cannot be mutated"),
                            *span,
                        )]);
                    }
                }
                frozen_expr(value, frozen)?;
            }
            Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => frozen_expr(e, frozen)?,
            Stmt::While { cond, body, .. } => {
                frozen_expr(cond, frozen)?;
                frozen_block(body, frozen)?;
            }
            _ => {}
        }
    }
    match &b.tail {
        Some(t) => frozen_expr(t, frozen),
        None => Ok(()),
    }
}

fn frozen_expr(e: &Expr, frozen: &mut HashSet<String>) -> DiagResult<()> {
    match e {
        Expr::Block(b) | Expr::On { body: b, .. } => frozen_block(b, frozen),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            frozen_expr(cond, frozen)?;
            frozen_block(then_block, frozen)?;
            for el in elsifs {
                frozen_expr(&el.cond, frozen)?;
                frozen_block(&el.body, frozen)?;
            }
            match else_block {
                Some(b) => frozen_block(b, frozen),
                None => Ok(()),
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            frozen_expr(scrutinee, frozen)?;
            for a in arms {
                frozen_expr(&a.body, frozen)?;
            }
            Ok(())
        }
        Expr::Call { func, args, .. } => {
            frozen_expr(func, frozen)?;
            for a in args {
                frozen_expr(a, frozen)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            frozen_expr(left, frozen)?;
            frozen_expr(right, frozen)
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } | Expr::Field { base: expr, .. } => {
            frozen_expr(expr, frozen)
        }
        Expr::Lambda { body, .. } => frozen_expr(body, &mut HashSet::new()),
        _ => Ok(()),
    }
}

fn frozen_assign_name(target: &Expr) -> Option<&str> {
    match target {
        Expr::Ident { name, .. } => Some(name),
        Expr::Field { base, .. } => match base.as_ref() {
            Expr::Ident { name, .. } => Some(name),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn is_copy_type_ext(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    is_copy_type_ext_rec(ty, structs, &mut HashSet::new())
}

fn is_copy_type_ext_rec(
    ty: &Type,
    structs: &HashMap<String, StructDef>,
    visiting: &mut HashSet<String>,
) -> bool {
    match ty {
        Type::Named { name, .. } | Type::Qualified { name, .. } => {
            if matches!(name.as_str(), "Int" | "Float" | "Bool" | "Unit" | "Unknown" | "Symbol") {
                return true;
            }
            if !visiting.insert(name.clone()) {
                return false;
            }
            // A struct with `Drop` is never `Copy` (subplan 20, D2).
            let ok = structs.get(name).is_some_and(|def| {
                !def.has_drop()
                    && def
                        .fields
                        .iter()
                        .all(|f| is_copy_type_ext_rec(&f.ty, structs, visiting))
            });
            visiting.remove(name);
            ok
        }
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } => false,
        Type::Ref { mutable, .. } => !mutable,
    }
}

fn is_move_fn(name: &str) -> bool {
    // SPEC «Frontera de asas»: `s.into_raw()` and `b.leak()` consume their receiver.
    matches!(name, "save" | "reshape" | "transpose" | "to_cpu" | "to_gpu" | "str_into_raw" | "bytes_leak")
}

/// A builtin that releases its argument takes it by value (SPEC «Memoria»: `free` consumes), so
/// the place it gets is moved. Using it afterwards is `E_MOVED`, as in Rust.
pub(crate) fn is_free_fn(name: &str) -> bool {
    matches!(
        name,
        "free"
            | "list_free"
            | "dict_free"
            | "bytes_free"
            | "enum_free"
            | "struct_free"
            | "struct_free_box"
            | "tensor_free"
            | "any_free"
            | "thread_free"
            | "sem_free"
            | "mutex_free"
            | "chan_free"
    )
}

fn is_borrow_fn(name: &str) -> bool {
    matches!(
        name,
        "matmul"
            | "qmatmul"
            | "attention"
            | "relu"
            | "silu"
            | "rms_norm"
            | "rope"
            | "softmax"
            | "map"
            | "reduce"
            | "argmax"
            | "where"
            | "print"
            | "print_str"
            | "eprint_str"
            | "getenv"
            | "mkdir_p"
            | "str_eq"
            | "str_contains"
            | "str_index_of"
            | "str_index_from"
            | "str_len"
            | "str_char"
            | "str_skip"
            | "str_hash"
            | "map_get"
            | "map_put"
            | "ir_text"
            | "lex_src"
            | "str_slice"
            | "argc"
            | "write_file"
            | "clang"
            | "clang_obj"
            | "link_objs"
            | "gated_print_str"
            | "vec_push"
            | "vec_get"
            | "vec_set"
            | "vec_len"
            | "vec_free"
            | "list_free"
            | "dict_free"
            | "enum_free"
            | "enum_owns"
            | "enum_box_id"
            | "bytes_free"
            | "thread_free"
            | "sem_free"
            | "mutex_free"
            | "chan_free"
            | "sem_acquire"
            | "sem_try_acquire"
            | "sem_release"
            | "chan_recv"
            | "chan_close"
            | "mutex_enter"
            | "mutex_leave"
            | "list_get"
            | "list_option_get_ref"
            | "list_option_get_mut"
            | "list_set"
            | "list_pop"
            | "list_reverse"
            | "dict_has"
            | "dict_contains_key"
            | "dict_len"
            | "dict_remove"
            | "dict_clear"
            | "dict_at"
            | "dict_index"
            | "$dict_nested_at"
            | "$dict_nested_index"
            | "$dict_nested_has"
            | "$dict_nested_remove"
            | "$dict_nested_slot"
            | "$dict_nested_put"
            | "$dict_nested_put_owned"
            | "$dict_iter_end"
            | "$dict_iter_next"
            | "$dict_iter_key"
            | "$dict_iter_value"
            | "dict_at_mut"
            | "dict_keys"
            | "dict_values"
            | "dict_pop"
            | "dict_last_key"
            | "list_len"
            | "list_box_id"
    )
}

fn is_list_or_dict(ty: &Type) -> bool {
    match ty {
        Type::Named { name, .. } | Type::Qualified { name, .. } => name == "List" || name == "Dict",
        _ => false,
    }
}

fn type_exportable(
    ty: &Type,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
    depth: u32,
) -> bool {
    if depth > 16 {
        return false;
    }
    match ty {
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } | Type::Ref { .. } => false,
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => match name.as_str() {
            "Int" | "Float" | "Bool" | "Unit" | "String" | "List" | "Dict" | "Bytes" => args
                .iter()
                .all(|a| type_exportable(a, structs, enums, depth + 1)),
            "any" | "Tensor" => false,
            other if enums.contains_key(other) => {
                args.iter().all(|a| type_exportable(a, structs, enums, depth + 1))
            }
            other => {
                let Some(st) = structs.get(other) else {
                    return false;
                };
                if !st.type_params.is_empty() || !args.is_empty() {
                    return false;
                }
                st.fields
                    .iter()
                    .all(|f| type_exportable(&f.ty, structs, enums, depth + 1))
            }
        },
    }
}

fn ident_name(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn collect_alias_pairs(b: &Block, out: &mut Vec<(String, String)>) {
    for st in &b.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Let { name, init, .. } => {
                if let Some(rhs) = ident_name(init) {
                    out.push((name.clone(), rhs.to_string()));
                }
                collect_alias_pairs_expr(init, out);
            }
            Stmt::Assign { target, value, .. } => {
                if let (Some(lhs), Some(rhs)) = (ident_name(target), ident_name(value)) {
                    out.push((lhs.to_string(), rhs.to_string()));
                }
                collect_alias_pairs_expr(target, out);
                collect_alias_pairs_expr(value, out);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_alias_pairs_expr(v, out);
                }
            }
            Stmt::While { cond, body, .. } => {
                collect_alias_pairs_expr(cond, out);
                collect_alias_pairs(body, out);
            }
            Stmt::Expr(e) => collect_alias_pairs_expr(e, out),
            Stmt::Break { .. } => {}
        }
    }
    if let Some(t) = &b.tail {
        collect_alias_pairs_expr(t, out);
    }
}

fn collect_alias_pairs_expr(e: &Expr, out: &mut Vec<(String, String)>) {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            collect_alias_pairs_expr(func, out);
            for a in args {
                collect_alias_pairs_expr(a, out);
            }
        }
        Expr::Lambda { body, .. } => collect_alias_pairs_expr(body, out),
        Expr::Binary { left, right, .. } => {
            collect_alias_pairs_expr(left, out);
            collect_alias_pairs_expr(right, out);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => {
            collect_alias_pairs_expr(expr, out);
        }
        Expr::Block(b) | Expr::On { body: b, .. } => collect_alias_pairs(b, out),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    collect_alias_pairs_expr(c, out);
                }
            }
        }
        Expr::Field { base, .. } => collect_alias_pairs_expr(base, out),
        Expr::Match { scrutinee, arms, .. } => {
            collect_alias_pairs_expr(scrutinee, out);
            for arm in arms {
                collect_alias_pairs_expr(&arm.body, out);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            collect_alias_pairs_expr(cond, out);
            collect_alias_pairs(then_block, out);
            for elsif in elsifs {
                collect_alias_pairs_expr(&elsif.cond, out);
                collect_alias_pairs(&elsif.body, out);
            }
            if let Some(b) = else_block {
                collect_alias_pairs(b, out);
            }
        }
    }
}

fn bind_aliases(f: &FnDef) -> HashMap<String, String> {
    let mut root: HashMap<String, String> = HashMap::new();
    for p in &f.params {
        root.insert(p.name.clone(), p.name.clone());
    }
    let mut pairs = Vec::new();
    collect_alias_pairs(&f.body, &mut pairs);
    let mut changed = true;
    while changed {
        changed = false;
        for (lhs, rhs) in &pairs {
            if root.contains_key(lhs) {
                continue;
            }
            if let Some(r) = root.get(rhs).cloned() {
                root.insert(lhs.clone(), r);
                changed = true;
            }
        }
    }
    root
}

fn param_index(f: &FnDef, name: &str) -> Option<usize> {
    f.params.iter().position(|p| p.name == name)
}

pub(crate) fn mutates_container(name: &str) -> bool {
    matches!(
        name,
        "list_push"
            | "list_set"
            | "list_pop"
            | "list_reverse"
            | "dict_put"
            | "dict_remove"
            | "dict_clear"
            | "dict_pop"
            | "dict_pop_or"
            | "dict_last_key"
            | "dict_setdefault"
            | "dict_update"
            | "$dict_nested_put"
            | "$dict_nested_put_owned"
            | "$dict_nested_remove"
            | "$dict_nested_slot"
            | "bytes_set_u8"
            | "bytes_set_u32"
            | "bytes_fill"
            | "bytes_fill_u32"
            | "bytes_copy"
    )
}

fn walk_calls(
    b: &Block,
    f: &mut dyn FnMut(&str, &[Expr], Span) -> DiagResult<()>,
) -> DiagResult<()> {
    for st in &b.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Let { init, .. } => walk_calls_expr(init, f)?,
            Stmt::Expr(e) => walk_calls_expr(e, f)?,
            Stmt::Assign { target, value, .. } => {
                walk_calls_expr(target, f)?;
                walk_calls_expr(value, f)?;
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    walk_calls_expr(v, f)?;
                }
            }
            Stmt::While { cond, body, .. } => {
                walk_calls_expr(cond, f)?;
                walk_calls(body, f)?;
            }
            Stmt::Break { .. } => {}
        }
    }
    if let Some(t) = &b.tail {
        walk_calls_expr(t, f)?;
    }
    Ok(())
}

fn walk_calls_expr(
    e: &Expr,
    f: &mut dyn FnMut(&str, &[Expr], Span) -> DiagResult<()>,
) -> DiagResult<()> {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } | Expr::Ident { .. } => {}
        Expr::Call { func, args, span, .. } => {
            for a in args {
                walk_calls_expr(a, f)?;
            }
            if let Expr::Ident { name, .. } = func.as_ref() {
                f(name, args, *span)?;
            } else {
                walk_calls_expr(func, f)?;
            }
        }
        Expr::Lambda { body, .. } => walk_calls_expr(body, f)?,
        Expr::Binary { left, right, .. } => {
            walk_calls_expr(left, f)?;
            walk_calls_expr(right, f)?;
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => walk_calls_expr(expr, f)?,
        Expr::Block(b) | Expr::On { body: b, .. } => walk_calls(b, f)?,
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    walk_calls_expr(c, f)?;
                }
            }
        }
        Expr::Field { base, .. } => walk_calls_expr(base, f)?,
        Expr::Match { scrutinee, arms, .. } => {
            walk_calls_expr(scrutinee, f)?;
            for arm in arms {
                walk_calls_expr(&arm.body, f)?;
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            walk_calls_expr(cond, f)?;
            walk_calls(then_block, f)?;
            for elsif in elsifs {
                walk_calls_expr(&elsif.cond, f)?;
                walk_calls(&elsif.body, f)?;
            }
            if let Some(b) = else_block {
                walk_calls(b, f)?;
            }
        }
    }
    Ok(())
}

fn mark_mutates(
    f: &FnDef,
    aliases: &HashMap<String, String>,
    modes: &HashMap<String, Vec<ParamMode>>,
    mutates: &HashMap<String, Vec<bool>>,
    local: &mut [bool],
) {
    let _ = walk_calls(&f.body, &mut |name, args, _span| {
        if mutates_container(name) {
            if let Some(i) = args
                .first()
                .and_then(ident_name)
                .and_then(|n| aliases.get(n))
                .and_then(|root| param_index(f, root))
            {
                local[i] = true;
            }
        }
        if let Some(sig) = modes.get(name) {
            for (i, arg) in args.iter().enumerate() {
                let Some(src) = ident_name(arg)
                    .and_then(|n| aliases.get(n))
                    .and_then(|root| param_index(f, root))
                else {
                    continue;
                };
                let mode = sig.get(i).copied().unwrap_or(ParamMode::Inferred);
                let dest_mut = mutates.get(name).and_then(|m| m.get(i)).copied().unwrap_or(false);
                if mode == ParamMode::Take || mode == ParamMode::Keep || dest_mut {
                    local[src] = true;
                }
            }
        }
        Ok(())
    });
}

fn check_keep_uses(
    f: &FnDef,
    aliases: &HashMap<String, String>,
    modes: &HashMap<String, Vec<ParamMode>>,
    mutates: &HashMap<String, Vec<bool>>,
    env: &StringEnv,
) -> DiagResult<()> {
    walk_calls(&f.body, &mut |name, args, span| {
        if matches!(name, "list_push" | "list_set" | "dict_put") {
            let keep = args
                .first()
                .and_then(ident_name)
                .and_then(|n| aliases.get(n))
                .and_then(|root| f.params.iter().find(|p| &p.name == root))
                .is_some_and(|p| p.mode == ParamMode::Keep);
            if keep {
                for arg in args.iter().skip(1) {
                    if let Some(ty) = env.expr_type(arg) {
                        if !type_exportable(ty, &env.structs, &env.enums, 0) {
                            return Err(vec![Diagnostic::new(
                                ErrorCode::EType,
                                "@arena keep cannot store this value",
                                span,
                            )]);
                        }
                    }
                }
            }
        }
        if let Some(sig) = modes.get(name) {
            for (i, arg) in args.iter().enumerate() {
                let Some(root) = ident_name(arg).and_then(|n| aliases.get(n)) else {
                    continue;
                };
                let Some(p) = f.params.iter().find(|p| &p.name == root) else {
                    continue;
                };
                if p.mode != ParamMode::Keep {
                    continue;
                }
                let mode = sig.get(i).copied().unwrap_or(ParamMode::Inferred);
                let dest_mut = mutates.get(name).and_then(|m| m.get(i)).copied().unwrap_or(false);
                if mode == ParamMode::Take || (dest_mut && mode != ParamMode::Keep) {
                    return Err(vec![Diagnostic::new(
                        ErrorCode::EType,
                        format!("keep parameter `{}` cannot be passed here", p.name),
                        span,
                    )]);
                }
            }
        }
        Ok(())
    })
}

pub(crate) fn check_arena_params(prog: &Program, infer: &crate::infer::InferOutput) -> DiagResult<()> {
    let env = StringEnv::from_program(prog).with_infer(infer);
    let fns: Vec<&FnDef> = prog
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Fn(f) => Some(f),
            _ => None,
        })
        .collect();
    // Nothing to check when no function is `@arena` and no parameter is `keep`.
    // The selfhost mirror skips the same way: walking every function there
    // copies the whole program and exhausts memory while compiling itself.
    if !fns.iter().any(|f| f.arena || f.params.iter().any(|p| p.mode == ParamMode::Keep)) {
        return Ok(());
    }
    let modes: HashMap<String, Vec<ParamMode>> = fns
        .iter()
        .map(|f| (f.name.clone(), f.params.iter().map(|p| p.mode).collect()))
        .collect();
    let mut mutates: HashMap<String, Vec<bool>> = fns
        .iter()
        .map(|f| (f.name.clone(), vec![false; f.params.len()]))
        .collect();
    loop {
        let mut changed = false;
        for f in &fns {
            let aliases = bind_aliases(f);
            let mut local = vec![false; f.params.len()];
            mark_mutates(f, &aliases, &modes, &mutates, &mut local);
            if local != mutates[&f.name] {
                mutates.insert(f.name.clone(), local);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for f in &fns {
        for p in &f.params {
            if p.mode == ParamMode::Keep && !f.arena {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    "keep parameter requires @arena",
                    p.span,
                )]);
            }
            let container_ty = match &p.ty {
                Type::Ref { inner, .. } => inner.as_ref(),
                t => t,
            };
            if p.mode == ParamMode::Keep && !is_list_or_dict(container_ty) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("keep parameter `{}` must be a List or Dict", p.name),
                    p.span,
                )]);
            }
        }
        if !f.arena {
            continue;
        }
        let aliases = bind_aliases(f);
        let flags = &mutates[&f.name];
        for (i, p) in f.params.iter().enumerate() {
            if p.mode != ParamMode::Keep && (flags[i] || p.mode == ParamMode::Take) {
                return Err(vec![Diagnostic::new(
                    ErrorCode::EType,
                    format!("@arena parameter `{}` is read-only", p.name),
                    p.span,
                )]);
            }
        }
        check_keep_uses(f, &aliases, &modes, &mutates, &env)?;
    }
    Ok(())
}


#[cfg(test)]
mod nested_owned_store_move_tests {
    use super::*;
    #[test]
    fn nested_owned_store_transfers_only_last_operand() {
        for nargs in 4..9 {
            for i in 0..nargs {
                assert_eq!(operand_is_moved("$dict_nested_put_owned", i, nargs), i + 1 == nargs);
            }
        }
        assert!(!operand_is_moved("$dict_nested_put", 3, 4));
    }
}

#[cfg(test)]
mod owned_array_move_tests {
    use super::*;
    #[test]
    fn only_the_owned_string_argument_moves() {
        for name in [crate::ir::ARRAY_STRING_APPEND, crate::ir::ARRAY_STRING_REPLACE] {
            for i in 0..4 {
                assert_eq!(operand_is_moved(name, i, 4), i == 3);
            }
            assert!(!operand_is_moved(name, 3, 3));
        }
        for i in 0..3 {
            assert!(!operand_is_moved(crate::ir::ARRAY_STRING_DROP_PREFIX, i, 3));
        }
        assert!(!operand_is_moved(crate::ir::ARRAY_STRING_RESERVE, 0, 1));
    }
}
