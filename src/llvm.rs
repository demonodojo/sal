use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use crate::ast::{Dim, Expr, FnDef, Item, Program, Stmt, StructDef, TensorElem, Type};
use crate::ir::{FusedOp, IrFunction, IrInst, IrModule};
use crate::layout::{is_transparent_struct, llvm_struct_symbol};

thread_local! {
    /// The place parameters (`p` of `on p`) of the fn being emitted, each read at entry from the
    /// buffer of its first tensor argument.
    static GENERIC_PLACES: RefCell<HashMap<String, u8>> = RefCell::new(HashMap::new());
    static EMIT_STRUCT_DEFS: RefCell<HashMap<String, StructDef>> = RefCell::new(HashMap::new());
    static EMIT_AGG: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    /// Struct values built only to be pushed: `dest` -> (alloca of its slots, slot count).
    /// The alloca lives in the entry block, so the element needs no box (see `emit_general_fn`).
    static FUSED_AGG: RefCell<HashMap<String, (String, usize)>> = RefCell::new(HashMap::new());
    /// Lists created in the function being emitted, with the shape their descriptor gives
    /// (see `collect_known_lists`).
    static KNOWN_LISTS: RefCell<HashMap<String, KnownList>> = RefCell::new(HashMap::new());
    /// `--instrument`: keep the runtime `list_get` so its OOB probe still runs.
    static EMIT_INSTRUMENT: Cell<bool> = Cell::new(false);
}

// A coercion can occur in an importing module, while the implementing
// module owns the vtable. Declare only referenced, non-local tables.
fn collect_any_vtable_refs(insts: &[IrInst], out: &mut std::collections::BTreeSet<String>) {
    for inst in insts {
        match inst {
            IrInst::AnyBox { vtable, .. } => { out.insert(vtable.clone()); }
            IrInst::If { then_body, else_body, .. } => {
                collect_any_vtable_refs(then_body, out);
                collect_any_vtable_refs(else_body, out);
            }
            IrInst::While { cond_insts, body, .. } => {
                collect_any_vtable_refs(cond_insts, out);
                collect_any_vtable_refs(body, out);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { collect_any_vtable_refs(&arm.body, out); }
                collect_any_vtable_refs(default_body, out);
            }
            IrInst::KernelGrid { body, .. } => collect_any_vtable_refs(body, out),
            _ => {}
        }
    }
}

fn emit_any_vtables(m: &IrModule, user_fns: &HashMap<String, &IrFunction>, s: &mut String) {
    let mut referenced = std::collections::BTreeSet::new();
    for f in &m.functions {
        collect_any_vtable_refs(&f.instructions, &mut referenced);
    }
    for vt in &m.any_vtables {
        referenced.remove(&vt.global);
    }
    for global in referenced {
        // Only the address is used by AnyBox; the defining module supplies
        // the complete array and its drop/method slots.
        s.push_str(&format!("@{global} = external global [0 x i64]\n"));
    }
    if m.any_vtables.is_empty() {
        return;
    }
    let mut drop_thunks: HashSet<String> = HashSet::new();
    for vt in &m.any_vtables {
        let n = vt.entries.len();
        s.push_str(&format!("@{} = global [{} x i64] [", vt.global, n));
        for (i, entry) in vt.entries.iter().enumerate() {
            let sep = if i + 1 == n { "" } else { ", " };
            if entry.starts_with("sal_any_drop_") && !user_fns.contains_key(entry) {
                drop_thunks.insert(entry.clone());
                s.push_str(&format!("i64 ptrtoint (void (i64)* @{entry} to i64){sep}"));
            } else {
                let sym = if user_fns.contains_key(entry) {
                    format!("sal_u_{entry}")
                } else {
                    entry.clone()
                };
                s.push_str(&format!("i64 ptrtoint (i64 (i64)* @{sym} to i64){sep}"));
            }
        }
        s.push_str("]\n");
    }
    s.push('\n');
    for name in drop_thunks {
        if user_fns.contains_key(&name) {
            continue;
        }
        s.push_str(&format!("define internal void @{name}(i64 %p) {{\n  ret void\n}}\n\n"));
    }
}

fn emit_layout_scope<R>(struct_defs: &HashMap<String, StructDef>, f: impl FnOnce() -> R) -> R {
    EMIT_STRUCT_DEFS.with(|d| *d.borrow_mut() = struct_defs.clone());
    EMIT_AGG.with(|a| a.borrow_mut().clear());
    let out = f();
    EMIT_STRUCT_DEFS.with(|d| d.borrow_mut().clear());
    EMIT_AGG.with(|a| a.borrow_mut().clear());
    out
}

/// LLVM global `@.str.N` with `{ cap, len, [bytes] }` rodata; `byte_len` excludes NUL.
#[derive(Debug, Clone)]
struct StrLitGlobal {
    sym: String,
    ty: String,
    _byte_len: usize,
}

fn emit_ir_const_string(s: &mut String, dest: &str, g: &StrLitGlobal) {
    s.push_str(&format!(
        "  %{dest}_p = getelementptr inbounds {}, ptr {}, i32 0, i32 2, i32 0\n",
        g.ty, g.sym
    ));
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{dest}_p to i64\n"));
}

/// The global of a symbol (subplan 19): `@sal.sym.<hex of the name>` with the layout of a
/// `String` literal, `linkonce_odr` so the linker keeps one per program and every module reads
/// the same address. Not `unnamed_addr`: the address is the symbol.
fn symbol_global(name: &str) -> (String, String) {
    let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    (format!("@sal.sym.{hex}"), format!("{{ i64, i64, [{} x i8] }}", name.len() + 1))
}

fn emit_symbol_global(s: &mut String, name: &str) {
    let (sym, ty) = symbol_global(name);
    s.push_str(&format!(
        "{sym} = linkonce_odr constant {ty} {{ i64 0, i64 {}, [{} x i8] c\"",
        name.len(),
        name.len() + 1
    ));
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b' ' || b == b'_' {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\{b:02X}"));
        }
    }
    s.push_str("\\00\" }, align 16\n");
}

fn emit_ir_const_symbol(s: &mut String, dest: &str, name: &str) {
    let (sym, ty) = symbol_global(name);
    s.push_str(&format!("  %{dest}_p = getelementptr inbounds {ty}, ptr {sym}, i32 0, i32 2, i32 0\n"));
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{dest}_p to i64\n"));
}

fn collect_symbols(insts: &[IrInst], out: &mut std::collections::BTreeSet<String>) {
    for inst in insts {
        match inst {
            IrInst::ConstSymbol { name, .. } => {
                out.insert(name.clone());
            }
            IrInst::If { then_body, else_body, .. } => {
                collect_symbols(then_body, out);
                collect_symbols(else_body, out);
            }
            IrInst::While { cond_insts, body, .. } => {
                collect_symbols(cond_insts, out);
                collect_symbols(body, out);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms {
                    collect_symbols(&arm.body, out);
                }
                collect_symbols(default_body, out);
            }
            _ => {}
        }
    }
}

fn str_lit_ptr_temp(g: &StrLitGlobal, tmp: &mut u32, s: &mut String) -> String {
    *tmp += 1;
    let t = format!("slit{tmp}");
    s.push_str(&format!(
        "  %{t} = getelementptr inbounds {}, ptr {}, i32 0, i32 2, i32 0\n",
        g.ty, g.sym
    ));
    format!("%{t}")
}

pub struct LlvmOptions {
    pub target: crate::target::Target,
    pub instrument: bool,
    /// Imported user functions defined in other `.o` files (name → param count).
    pub extern_user_fns: HashMap<String, usize>,
    /// When false, do not synthesize `@main` if the module has no `main` (dependency `.o`).
    pub emit_entry_main: bool,
    pub struct_defs: HashMap<String, StructDef>,
    /// Structs of the whole module graph and the signatures of its functions: they
    /// decide which struct values are passed as scalars (see `scalarize`).
    pub agg_structs: HashMap<String, StructDef>,
    pub fn_sigs: HashMap<String, crate::scalarize::FnSig>,
    /// Every symbol of the program (subplan 19), for the table of `Symbol.from`. Only the root
    /// module emits it (`emit_entry_main`); the runtime reads `sal_sym_table` weakly.
    pub program_symbols: Vec<String>,
}

/// Static host tensor materialised from a `tensor[[…]]` literal (or param shape).
#[derive(Debug, Clone)]
pub struct HostTensor {
    /// Function that owns this literal / shape entry.
    pub owner_fn: String,
    /// SSA / IR name used in `Call` args (`t1`, or source name for bare assigns).
    pub ir_name: String,
    pub rows: u64,
    pub cols: u64,
    pub data: Vec<f32>,
}

/// Host tensor literals from lowered IR plus param shape stubs from the program AST.
pub fn host_tensors_for_module(m: &crate::ir::IrModule, prog: &Program) -> HashMap<String, HostTensor> {
    let mut out = HashMap::new();
    for f in &m.functions {
        for lit in &f.host_literals {
            out.insert(
                lit.ir_name.clone(),
                HostTensor {
                    owner_fn: f.name.clone(),
                    ir_name: lit.ir_name.clone(),
                    rows: lit.rows,
                    cols: lit.cols,
                    data: lit.data.clone(),
                },
            );
        }
    }
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        collect_param_shapes(f, &mut out);
    }
    out
}

/// Collect tensor literals in source order and assign IR names the same way `lower` does
/// for `let` (`tN`) and bare `name = tensor` (keeps `name`).
pub fn collect_host_tensors(prog: &Program) -> HashMap<String, HostTensor> {
    let mut out = HashMap::new();
    for item in &prog.items {
        let Item::Fn(f) = item else { continue };
        let mut counter = 0u32;
        for st in &f.body.stmts {
            match st {
                Stmt::Let { name, ty, init, .. } => {
                    if let Some((rows, cols, data)) = tensor_lit_data(init) {
                        counter += 1;
                        let ir_name = format!("t{counter}");
                        out.insert(
                            ir_name.clone(),
                            HostTensor {
                                owner_fn: f.name.clone(),
                                ir_name,
                                rows,
                                cols,
                                data,
                            },
                        );
                        // A `?` axis on the let type is its own SSA temp after the literal.
                        if let Some(Type::Tensor { dims, .. }) = ty {
                            for d in dims {
                                if matches!(d, Dim::Dynamic) {
                                    counter += 1;
                                }
                            }
                        }
                        let _ = name;
                    } else {
                        // Mimic lower_expr_simple counter bumps for other exprs we care about.
                        bump_counter_for_expr(init, &mut counter);
                    }
                }
                Stmt::Assign { target, value, .. } => {
                    if let (Expr::Ident { .. }, Some((rows, cols, data))) =
                        (target, tensor_lit_data(value))
                    {
                        counter += 1;
                        let ir_name = format!("t{counter}");
                        out.insert(
                            ir_name.clone(),
                            HostTensor {
                                owner_fn: f.name.clone(),
                                ir_name,
                                rows,
                                cols,
                                data,
                            },
                        );
                    } else if matches!(target, Expr::Ident { .. }) {
                        bump_counter_for_expr(value, &mut counter);
                    }
                }
                Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => {
                    bump_counter_for_expr(e, &mut counter);
                }
                _ => {}
            }
        }
        if let Some(t) = &f.body.tail {
            // Tail may be `on` / call; counter already used for lets.
            let _ = t;
            collect_param_shapes(f, &mut out);
        } else {
            collect_param_shapes(f, &mut out);
        }
    }
    out
}

fn collect_param_shapes(f: &FnDef, out: &mut HashMap<String, HostTensor>) {
    for p in &f.params {
        // A `&Tensor[..]` / `&mut Tensor[..]` parameter has the shape of the tensor it borrows.
        let mut pty = &p.ty;
        while let Type::Ref { inner, .. } = pty {
            pty = inner;
        }
        if let Type::Tensor { dims, .. } = pty {
            let mk = |rows: u64, cols: u64| HostTensor {
                owner_fn: f.name.clone(),
                ir_name: p.name.clone(),
                rows,
                cols,
                data: Vec::new(),
            };
            if dims.len() == 1 {
                if let Dim::Static(n) = &dims[0] {
                    out.entry(p.name.clone()).or_insert_with(|| mk(1, *n));
                }
            } else if dims.len() >= 2 {
                let r = &dims[dims.len() - 2];
                let c = &dims[dims.len() - 1];
                match (r, c) {
                    (Dim::Static(rows), Dim::Static(cols)) => {
                        out.entry(p.name.clone()).or_insert_with(|| mk(*rows, *cols));
                    }
                    (Dim::Dynamic, Dim::Static(cols)) => {
                        out.entry(p.name.clone()).or_insert_with(|| mk(0, *cols));
                    }
                    (Dim::Static(rows), Dim::Dynamic) => {
                        out.entry(p.name.clone()).or_insert_with(|| mk(*rows, 0));
                    }
                    _ => {}
                }
            }
        }
    }
}

fn bump_counter_for_expr(e: &Expr, counter: &mut u32) {
    match e {
        Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => {
            *counter += 1;
        }
        Expr::TensorLit { .. } => {
            *counter += 1;
        }
        Expr::Call { args, .. } => {
            for a in args {
                bump_counter_for_expr(a, counter);
            }
            *counter += 1;
        }
        Expr::Lambda { body, .. } => {
            bump_counter_for_expr(body, counter);
            *counter += 1;
        }
        Expr::On { body, .. } => {
            for st in &body.stmts {
                if let Stmt::Expr(e) = st {
                    bump_counter_for_expr(e, counter);
                }
            }
            if let Some(t) = &body.tail {
                bump_counter_for_expr(t, counter);
            }
            *counter += 1; // region dest
        }
        Expr::To { expr, .. } => {
            bump_counter_for_expr(expr, counter);
            *counter += 1;
        }
        _ => {
            *counter += 1;
        }
    }
}

fn tensor_lit_data(e: &Expr) -> Option<(u64, u64, Vec<f32>)> {
    let Expr::TensorLit { rows, .. } = e else {
        return None;
    };
    let nrows = rows.len() as u64;
    let ncols = rows.first().map(|r| r.len() as u64).unwrap_or(0);
    let mut data = Vec::with_capacity((nrows * ncols) as usize);
    for row in rows {
        for cell in row {
            data.push(expr_as_f32(cell)?);
        }
    }
    Some((nrows, ncols, data))
}

fn expr_as_f32(e: &Expr) -> Option<f32> {
    match e {
        Expr::Float { value, .. } => Some(*value as f32),
        Expr::Int { value, .. } => Some(*value as f32),
        Expr::Unary { op: crate::ast::UnOp::Neg, expr, .. } => expr_as_f32(expr).map(|v| -v),
        _ => None,
    }
}

/// `ptr %sret` is the hidden buffer of a function returning a scalarised struct.
fn param_decl(p: &str) -> String {
    if p == "sret" {
        "ptr %sret".to_string()
    } else {
        format!("i64 %{p}")
    }
}

static SRET_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn sret_id() -> u32 {
    SRET_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Callee side: write the returned struct's slots through `%sret`.
fn emit_sret_store(values: &[String], consts: &HashMap<String, i64>, s: &mut String) {
    let id = sret_id();
    for (i, v) in values.iter().enumerate() {
        let op = i64_operand(v, consts);
        s.push_str(&format!(
            "  %ssp{id}_{i} = getelementptr inbounds i64, ptr %sret, i64 {i}\n  store i64 {op}, ptr %ssp{id}_{i}\n"
        ));
    }
}

/// Caller side: the buffer is a stack slot (hoisted to the entry block afterwards, so a
/// call in a loop does not grow the stack) and the slots are read back as plain `i64`s.
fn emit_call_sret(
    dests: &[String],
    func: &str,
    args: &[String],
    consts: &HashMap<String, i64>,
    s: &mut String,
) {
    let id = sret_id();
    let n = dests.len();
    s.push_str(&format!("  %srb{id} = alloca [{n} x i64] ;;hoist\n"));
    let mut ops = vec![format!("ptr %srb{id}")];
    for a in args {
        ops.push(format!("i64 {}", i64_operand(a, consts)));
    }
    s.push_str(&format!("  call i64 @{}({})\n", llsym(func), ops.join(", ")));
    for (i, d) in dests.iter().enumerate() {
        s.push_str(&format!(
            "  %srg{id}_{i} = getelementptr inbounds i64, ptr %srb{id}, i64 {i}\n  %{d} = load i64, ptr %srg{id}_{i}\n"
        ));
    }
}

/// Move every `;;hoist` alloca to the entry block of its function.
fn hoist_allocas(text: &str) -> String {
    if !text.contains(";;hoist") {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        out.push(lines[i].to_string());
        if lines[i].starts_with("define ") {
            let mut j = i + 1;
            let mut hoisted = Vec::new();
            let mut body = Vec::new();
            while j < lines.len() && lines[j] != "}" {
                if lines[j].contains(";;hoist") {
                    hoisted.push(lines[j].replace(" ;;hoist", ""));
                } else {
                    body.push(lines[j].to_string());
                }
                j += 1;
            }
            let mut placed = hoisted.is_empty();
            for l in body {
                let is_entry = l == "sal.entry:";
                out.push(l);
                if is_entry && !placed {
                    out.extend(hoisted.drain(..));
                    placed = true;
                }
            }
            i = j;
            continue;
        }
        i += 1;
    }
    let mut r = out.join("\n");
    r.push('\n');
    r
}

thread_local! {
    /// The `extern fn`s of the module being emitted (SPEC «Enlace con Rust»), by callee name.
    static EXTERN_FNS: std::cell::RefCell<HashMap<String, crate::ir::IrExternFn>> =
        std::cell::RefCell::new(HashMap::new());
}

/// A call to an `extern fn`: the i64 operands become the C types of the Rust symbol, and the
/// result comes back as an i64. An owned `String` / `Bytes` leaves any `@arena` region first.
fn emit_extern_call(
    e: &crate::ir::IrExternFn,
    dest: Option<&str>,
    args: &[String],
    consts: &HashMap<String, i64>,
    s: &mut String,
    tmp: &mut u32,
) {
    use crate::ir::FfiTy;
    let mut ops = Vec::new();
    for (i, ty) in e.params.iter().enumerate() {
        let a = i64_operand(args.get(i).map(String::as_str).unwrap_or("0"), consts);
        *tmp += 1;
        let t = format!("ffi{tmp}");
        match ty {
            FfiTy::Int | FfiTy::Unit => {
                ops.push(format!("i64 {a}"));
                continue;
            }
            FfiTy::Float => s.push_str(&format!("  %{t} = bitcast i64 {a} to double\n")),
            FfiTy::Bool => s.push_str(&format!("  %{t} = icmp ne i64 {a}, 0\n")),
            FfiTy::StrRef | FfiTy::BytesRef => s.push_str(&format!("  %{t} = inttoptr i64 {a} to ptr\n")),
            FfiTy::Str | FfiTy::Bytes => {
                let own = if *ty == FfiTy::Str { "sal_ffi_own_str" } else { "sal_ffi_own_bytes" };
                s.push_str(&format!("  %{t}.p = inttoptr i64 {a} to ptr\n"));
                s.push_str(&format!("  %{t} = call ptr @{own}(ptr %{t}.p)\n"));
            }
        }
        let attr = if *ty == FfiTy::Bool { " zeroext" } else { "" };
        ops.push(format!("{}{attr} %{t}", ty.c_name()));
    }
    let ret_attr = if e.ret == FfiTy::Bool { "zeroext " } else { "" };
    let call = format!("call {ret_attr}{} @{}({})", e.ret.c_name(), e.symbol, ops.join(", "));
    if e.ret == FfiTy::Unit {
        s.push_str(&format!("  {call}\n"));
        if let Some(d) = dest {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
        }
        return;
    }
    *tmp += 1;
    let r = format!("ffr{tmp}");
    s.push_str(&format!("  %{r} = {call}\n"));
    let Some(d) = dest else { return };
    match e.ret {
        FfiTy::Float => s.push_str(&format!("  %{d} = bitcast double %{r} to i64\n")),
        FfiTy::Bool => s.push_str(&format!("  %{d} = zext i1 %{r} to i64\n")),
        FfiTy::Str | FfiTy::Bytes => s.push_str(&format!("  %{d} = ptrtoint ptr %{r} to i64\n")),
        _ => s.push_str(&format!("  %{d} = add i64 %{r}, 0\n")),
    }
}

thread_local! {
    /// Callees the emitter could not resolve during the last emission (see `take_unknown_callees`).
    static UNKNOWN_CALLEES: std::cell::RefCell<Vec<String>> = std::cell::RefCell::new(Vec::new());
}

/// The callees with no definition found while emitting, cleared (the emission then is invalid).
pub fn take_unknown_callees() -> Vec<String> {
    UNKNOWN_CALLEES.with(|u| std::mem::take(&mut *u.borrow_mut()))
}

pub fn emit_llvm(m: &IrModule, opts: &LlvmOptions) -> String {
    emit_llvm_with_tensors(m, opts, &HashMap::new())
}

pub fn emit_llvm_with_tensors(
    m: &IrModule,
    opts: &LlvmOptions,
    tensors: &HashMap<String, HostTensor>,
) -> String {
    emit_llvm_with_externs(m, opts, tensors, &opts.extern_user_fns)
}

pub fn emit_llvm_with_externs(
    m: &IrModule,
    opts: &LlvmOptions,
    tensors: &HashMap<String, HostTensor>,
    extern_user_fns: &HashMap<String, usize>,
) -> String {
    let scalarized;
    let m = if opts.agg_structs.is_empty() {
        m
    } else {
        scalarized = crate::scalarize::scalarize_module(m, &opts.agg_structs, &opts.fn_sigs);
        &scalarized
    };
    let mut s = String::new();
    EMIT_INSTRUMENT.with(|f| f.set(opts.instrument));
    s.push_str(&format!("target triple = \"{}\"\n\n", opts.target.triple()));
    if opts.instrument {
        s.push_str("; instrumented build\n");
    }
    for (name, def) in &opts.struct_defs {
        if !is_transparent_struct(def) && !def.fields.is_empty() {
            let slots: Vec<&str> = (0..def.fields.len()).map(|_| "i64").collect();
            s.push_str(&format!(
                "{} = type {{ {} }}\n",
                llvm_struct_symbol(name),
                slots.join(", ")
            ));
        }
    }
    if !opts.struct_defs.is_empty() {
        s.push('\n');
    }
    s.push_str("%SalBytes = type { ptr, i64 }\n");
    s.push_str("@sal_bytes_oob = private unnamed_addr constant [20 x i8] c\"bytes: out of bounds\"\n");
    s.push_str("@sal_list_oob = private unnamed_addr constant [24 x i8] c\"list_get: out of bounds\\00\"\n");
    s.push_str("@sal_list_set_oob = private unnamed_addr constant [24 x i8] c\"list_set: out of bounds\\00\"\n");
    s.push_str("@sal_array_oob = private unnamed_addr constant [26 x i8] c\"Array index out of bounds\\00\"\n");
    s.push_str("@sal_array_dead = private unnamed_addr constant [31 x i8] c\"Array String slot has no owner\\00\"\n");
    s.push_str("@sal_tensor_shape_unknown = private unnamed_addr constant [46 x i8] c\"tensor op needs a shape known at compile time\\00\"\n\n");
    s.push_str("declare i64 @sal_print_i64(i64)\n");
    s.push_str("declare i64 @sal_float_to_int(i64)\n");
    s.push_str("declare i64 @sal_int_to_float(i64)\n");
    s.push_str("declare i64 @sal_float_sqrt(i64)\n");
    s.push_str("declare i64 @sal_float_abs(i64)\n");
    s.push_str("declare i64 @sal_float_floor(i64)\n");
    s.push_str("declare i64 @sal_float_ceil(i64)\n");
    s.push_str("declare i64 @sal_float_sin(i64)\n");
    s.push_str("declare i64 @sal_float_cos(i64)\n");
    s.push_str("declare i64 @sal_float_tan(i64)\n");
    s.push_str("declare i64 @sal_float_exp(i64)\n");
    s.push_str("declare i64 @sal_float_log(i64)\n");
    s.push_str("declare i64 @sal_float_pow(i64, i64)\n");
    s.push_str("declare void @sal_panic(ptr)\n");
    s.push_str("declare void @sal_bytes_check(i64, i64, i64)\n");
    s.push_str("declare i64 @sal_os_syscall(i64, i64, i64, i64, i64, i64, i64)\n");
    s.push_str("declare void @sal_matmul_f32(ptr, ptr, ptr, i64, i64, i64)\n");
    s.push_str("declare void @sal_matmul_f16(ptr, ptr, ptr, i64, i64, i64)\n");
    s.push_str("declare void @sal_matmul_bf16(ptr, ptr, ptr, i64, i64, i64)\n");
    s.push_str("declare void @sal_qmatmul_f32(ptr, ptr, ptr, ptr, i64, i64, i64, i64)\n");
    s.push_str("declare void @sal_attention_f32(ptr, ptr, ptr, ptr, i64, i64, i64, i64, i64)\n");
    s.push_str("declare void @sal_tensor_write_row_f32(ptr, i64, ptr, i64)\n");
    s.push_str("declare void @sal_tensor_write_rows_f32(ptr, i64, ptr, i64, i64)\n");
    s.push_str("declare void @sal_softmax_f32(ptr, i64)\n");
    s.push_str("declare void @sal_softmax_axis_f32(ptr, i64, i64)\n");
    s.push_str("declare void @sal_transpose_f32(ptr, ptr, i64, i64)\n");
    s.push_str("declare void @sal_silu_f32(ptr, ptr, i64)\n");
    s.push_str("declare void @sal_relu_f32(ptr, ptr, i64)\n");
    s.push_str("declare void @sal_reduce_strided_f32(ptr, ptr, i64, i64, i64)\n");
    s.push_str("declare void @sal_rope_f32(ptr, i64, i64, i64)\n");
    s.push_str("declare void @sal_rms_norm_f32(ptr, ptr, ptr, i64, double)\n");
    s.push_str("declare i64 @sal_argmax_dims_f32(ptr, i64, i64, i64, ...)\n");
    s.push_str("declare void @sal_region_begin(i64, i64)\n");
    s.push_str("declare void @sal_region_end(i64)\n");
    s.push_str("declare void @sal_tensor_bin_f32(i32, ptr, ptr, ptr, i64, i32, double)\n");
    s.push_str("declare void @sal_tensor_cmp_f32(i32, ptr, ptr, ptr, i64, i32, double)\n");
    s.push_str("declare void @sal_tensor_copy_f32(ptr, ptr, i64)\n");
    s.push_str("declare void @sal_softmax_dims_f32(ptr, i64, i64, i64, ...)\n");
    s.push_str("declare i64 @sal_reduce_len(i64, i64, i64, ...)\n");
    s.push_str("declare void @sal_reduce_dims_f32(ptr, ptr, i64, i64, i64, ...)\n");
    s.push_str("declare void @sal_transpose_dims_f32(ptr, ptr, i64, i64, ...)\n");
    s.push_str("declare i64 @sal_tensor_bcast_len(i64, i64, i64, ...)\n");
    s.push_str("declare void @sal_tensor_bcast_f32(i64, ptr, ptr, ptr, i64, i64, i64, ...)\n");
    s.push_str("declare void @sal_tensor_neg_f32(ptr, ptr, i64)\n");
    s.push_str("declare void @sal_tensor_not_i8(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_tensor_select(i64, i64, i64, i64)\n");
    s.push_str("declare i64 @sal_list_select(i64, i64, i64)\n");
    s.push_str("declare ptr @sal_load_f32_checked(ptr, ptr)\n");
    s.push_str("declare ptr @sal_place_malloc(i64, i32)\n");
    s.push_str("declare void @sal_place_free(ptr)\n");
    s.push_str("declare ptr @sal_place_copy(ptr, i64, i32)\n");
    s.push_str("declare ptr @sal_place_move(ptr, i32)\n");
    s.push_str("declare i64 @sal_place_size(ptr)\n");
    s.push_str("declare i32 @sal_place_of(ptr)\n");
    s.push_str("declare ptr @sal_region_escape(ptr)\n");
    s.push_str("declare void @sal_on_enter(i64)\n");
    // A null list is read as this page: the inlined `list_len`/`list_get` touch offsets
    // 40 (data), 64 (count) and 72 at most, so the page covers them.
    s.push_str("@sal_zero_page = internal global [80 x i8] zeroinitializer, align 8\n");
    s.push_str("@sal_null_str = internal global [16 x i8] zeroinitializer, align 8\n");
    // TBAA for the inlined list accesses: a list's header (`SalList`) and its element block
    // never overlap, so a store to an element does not force reloading `count`, `data` or
    // `stride` (the runtime's own C accesses use clang's tree, which may alias both).
    s.push_str(&format!("{TBAA_ROOT} = !{{!\"sal tbaa\"}}\n"));
    s.push_str(&format!("!9001 = !{{!\"sal list header\", {TBAA_ROOT}, i64 0}}\n"));
    s.push_str(&format!("!9002 = !{{!\"sal list elem\", {TBAA_ROOT}, i64 0}}\n"));
    s.push_str(&format!("{TBAA_HDR} = !{{!9001, !9001, i64 0}}\n"));
    s.push_str(&format!("{TBAA_ELEM} = !{{!9002, !9002, i64 0}}\n"));
    s.push_str("declare i64 @sal_place_launches(i64)\n");
    s.push_str("declare ptr @malloc(i64)\n");
    s.push_str("declare void @free(ptr)\n");
    s.push_str("declare void @sal_runtime_init(i64, ptr)\n");
    s.push_str("declare i64 @sal_argc()\n");
    s.push_str("declare ptr @sal_argv(i64)\n");
    s.push_str("declare ptr @sal_read_file(ptr)\n");
    s.push_str("declare i64 @sal_path_readable(ptr)\n");
    s.push_str("declare i64 @sal_regex_valid(ptr)\n");
    s.push_str("declare i64 @sal_write_file(ptr, ptr)\n");
    s.push_str("declare i64 @sal_write_png(ptr, i64, i64, ptr)\n");
    s.push_str("declare ptr @sal_image_new(i64, i64)\n");
    s.push_str("declare i64 @sal_print_str(ptr)\n");
    s.push_str("declare i64 @sal_eprint_str(ptr)\n");
    s.push_str("declare ptr @sal_getenv(ptr)\n");
    s.push_str("declare i64 @sal_mkdir_p(ptr)\n");
    s.push_str("declare i64 @sal_str_eq(ptr, ptr)\n");
    s.push_str("declare i64 @sal_regex_match(ptr, ptr)\n");
    s.push_str("declare i64 @sal_str_contains(ptr, ptr)\n");
    s.push_str("declare i64 @sal_str_index_of(ptr, ptr)\n");
    s.push_str("declare i64 @sal_str_index_from(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_str_len(ptr)\n");
    s.push_str("declare i64 @sal_str_bytes(ptr)\n");
    s.push_str("declare ptr @sal_str_concat(ptr, ptr)\n");
    s.push_str("declare ptr @sal_str_append(ptr, ptr)\n");
    s.push_str("declare ptr @sal_str_concat_n(i64, ptr)\n");
    s.push_str("declare ptr @sal_str_append_repeat(ptr, i64, ptr, i64)\n");
    s.push_str("declare ptr @sal_str_append_n(ptr, i64, ptr)\n");
    s.push_str("declare ptr @sal_strdup(ptr)\n");
    s.push_str("declare ptr @sal_str_share(ptr)\n");
    s.push_str("declare ptr @sal_select_str(i64, ptr, ptr)\n");
    s.push_str("declare void @sal_free(ptr)\n");
    s.push_str("declare void @sal_arena_enter()\n");
    s.push_str("declare void @sal_arena_leave()\n");
    s.push_str("declare i64 @sal_arena_export(ptr, i64, i64, ptr)\n");
    s.push_str("declare i64 @sal_copy_file(ptr, ptr)\n");
    s.push_str("declare i64 @sal_copy_self(ptr)\n");
    s.push_str("declare i64 @sal_not(i64)\n");
    s.push_str("declare i64 @sal_gated_print_str(i64, ptr)\n");
    s.push_str("declare i64 @sal_gated_copy_self(i64, ptr)\n");
    s.push_str("declare i64 @sal_str_char(ptr, i64)\n");
    s.push_str("declare i64 @sal_str_skip(ptr, i64, i64, i64)\n");
    s.push_str("declare i64 @sal_str_hash(ptr, i64)\n");
    s.push_str("declare ptr @sal_map_new()\n");
    s.push_str("declare i64 @sal_map_get(ptr, ptr)\n");
    s.push_str("declare i64 @sal_map_put(ptr, ptr, i64)\n");
    s.push_str("declare void @sal_map_free(ptr)\n");
    s.push_str("declare void @sal_map_free_owned(ptr, i64)\n");
    s.push_str("declare ptr @sal_ir_text(ptr)\n");
    s.push_str("declare ptr @sal_lex_src(ptr)\n");
    s.push_str("declare ptr @sal_str_slice(ptr, i64, i64)\n");
    s.push_str("declare ptr @sal_int_to_str(i64)\n");
    s.push_str("declare ptr @sal_char_to_str(i64)\n");
    s.push_str("declare ptr @sal_str_from_int(i64)\n");
    s.push_str("declare i64 @sal_str_as_int(ptr)\n");
    s.push_str("declare i64 @sal_symbol_from(ptr)\n");
    s.push_str("declare i64 @sal_str_to_f64_bits(ptr)\n");
    s.push_str("declare ptr @sal_f64_bits_to_str(i64)\n");
    s.push_str("declare i64 @sal_now_ns()\n");
    s.push_str("declare ptr @sal_vec_new()\n");
    s.push_str("declare i64 @sal_vec_push(ptr, i64)\n");
    s.push_str("declare i64 @sal_vec_get(ptr, i64)\n");
    s.push_str("declare i64 @sal_vec_set(ptr, i64, i64)\n");
    s.push_str("declare i64 @sal_enum_new(i64, i64)\n");
    s.push_str("declare i64 @sal_enum_set(i64, i64, i64)\n");
    s.push_str("declare void @sal_enum_set_struct_glue(i64, i64, ptr, ptr)\n");
    s.push_str("declare i64 @sal_enum_set_struct_flat(i64, i64, i64)\n");
    s.push_str("declare void @sal_enum_free(i64)\n");
    s.push_str("declare void @sal_enum_free_shell(i64)\n");
    s.push_str("declare void @sal_struct_free(i64, ptr)\n");
    s.push_str("declare void @sal_struct_free_box(i64)\n");
    s.push_str("declare i64 @sal_struct_set(i64, i64, i64)\n");
    s.push_str("declare i64 @sal_struct_new(i64)\n");
    s.push_str("declare i64 @sal_struct_slot(i64, i64)\n");
    s.push_str("declare void @sal_block_swap(i64, i64, i64)\n");
    s.push_str("declare i64 @sal_cell_new(i64)\n");
    s.push_str("declare i64 @sal_cell_get(i64)\n");
    s.push_str("declare void @sal_cell_set(i64, i64)\n");
    s.push_str("declare void @sal_cell_free(i64)\n");
    s.push_str("declare i64 @sal_enum_tag(i64)\n");
    s.push_str("declare i64 @sal_enum_owns(i64, i64)\n");
    s.push_str("declare i64 @sal_enum_take(i64, i64)\n");
    s.push_str("declare i64 @sal_enum_box_id(i64)\n");
    s.push_str("declare i64 @sal_enum_copy(i64)\n");
    s.push_str("declare i64 @sal_enum_field(i64, i64)\n");
    s.push_str("declare i64 @sal_vec_len(ptr)\n");
    s.push_str("declare void @sal_vec_free(ptr)\n");
    s.push_str("declare void @sal_list_free(ptr)\n");
    s.push_str("declare void @sal_list_set_drop(ptr, ptr)\n");
    s.push_str("declare void @sal_dict_set_drop(ptr, ptr)\n");
    s.push_str("declare void @sal_dict_set_clone(ptr, ptr)\n");
    s.push_str("declare void @sal_list_set_clone(ptr, ptr)\n");
    s.push_str("declare void @sal_list_free_elem(i64)\n");
    s.push_str("declare void @sal_list_free_shell(ptr)\n");
    s.push_str("declare i64 @sal_list_box_id(ptr)\n");
    s.push_str("declare void @sal_dict_free(ptr)\n");
    s.push_str("declare void @sal_bytes_free(ptr)\n");
    // SPEC «Hilos»: every argument and result is an i64 handle.
    s.push_str("declare i64 @sal_thread_spawn(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64)\n");
    for (f, n) in SYNC_I64_FNS {
        s.push_str(&format!("declare i64 @{f}({})\n", vec!["i64"; *n].join(", ")));
    }
    for f in SYNC_FREE_FNS {
        s.push_str(&format!("declare void @{f}(i64)\n"));
    }
    s.push_str("declare void @sal_tensor_free(i64)\n");
    s.push_str("declare ptr @sal_bytes_new(i64)\n");
    s.push_str("declare i64 @sal_bytes_len(ptr)\n");
    s.push_str("declare i64 @sal_bytes_fill(ptr, i64, i64, i64)\n");
    s.push_str("declare i64 @sal_bytes_fill_u32(ptr, i64, i64, i64)\n");
    s.push_str("declare i64 @sal_bytes_copy(ptr, i64, ptr, i64, i64)\n");
    s.push_str("declare i64 @sal_str_bytes_copy(ptr, i64, ptr)\n");
    s.push_str("declare ptr @sal_bytes_to_str(ptr)\n");
    s.push_str("declare ptr @sal_bytes_view(ptr, i64, i64)\n");
    s.push_str("declare ptr @sal_bytes_view_mem(i64, i64)\n");
    s.push_str("declare i64 @sal_bytes_ptr(ptr)\n");
    s.push_str("declare i64 @sal_bytes_leak(ptr)\n");
    s.push_str("declare ptr @sal_list_new()\n");
    s.push_str("declare ptr @sal_list_new_desc(ptr)\n");
    s.push_str("declare ptr @sal_list_push(ptr, i64)\n");
    s.push_str("declare ptr @sal_list_push_share(ptr, i64)\n");
    s.push_str("declare ptr @sal_list_push_flat(ptr, ptr, i64)\n");
    s.push_str("declare ptr @sal_list_set_flat(ptr, i64, ptr, i64)\n");
    s.push_str("declare i64 @sal_list_len(ptr)\n");
    s.push_str("declare i64 @sal_list_get(ptr, i64)\n");
    s.push_str("declare i64 @sal_list_slot(ptr, i64)\n");
    s.push_str("declare i64 @sal_list_option_get_ref(ptr, i64)\n");
    s.push_str("declare i64 @sal_list_option_get_mut(ptr, i64)\n");
    s.push_str("declare i64 @sal_desc_copy(ptr, i64)\n");
    s.push_str("declare i64 @sal_list_clone_val(i64)\n");
    s.push_str("declare i64 @sal_tensor_clone_val(i64)\n");
    s.push_str("declare i64 @sal_dict_clone_val(i64)\n");
    s.push_str("declare i64 @sal_bytes_clone_val(i64)\n");
    s.push_str("declare i64 @sal_clang(ptr, ptr)\n");
    s.push_str("declare ptr @sal_realpath(ptr)\n");
    s.push_str("declare i64 @sal_clang_obj(ptr, ptr)\n");
    s.push_str("declare i64 @sal_link_objs(ptr, ptr)\n");
    s.push_str("declare ptr @sal_tmp_path(ptr)\n");
    s.push_str("declare ptr @sal_exec_capture(ptr, ptr)\n");
    s.push_str("declare i64 @sal_exec_compile(ptr, ptr, ptr)\n");
    s.push_str("declare i64 @sal_gated_exec_compile(i64, ptr, ptr, ptr)\n");
    s.push_str("declare void @sal_instrument_init()\n");
    s.push_str("declare void @sal_instrument_shutdown()\n");
    s.push_str("declare ptr @sal_instrument_malloc(i64, i32, ptr)\n");
    s.push_str("declare void @sal_instrument_alloc(ptr, i64, i32, ptr)\n");
    s.push_str("declare void @sal_instrument_free(ptr)\n");
    s.push_str("declare void @sal_instrument_check_f32(ptr, i64, ptr)\n");
    s.push_str("declare void @sal_instrument_check_ptr(ptr, i64, i32, ptr)\n");
    s.push_str("declare void @sal_instrument_check_index(i64, i64, ptr)\n");
    s.push_str("declare ptr @sal_dict_new(i64, i64)\n");
    s.push_str("declare ptr @sal_dict_put(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_put_owned_export(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_get(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_has(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_contains_key(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_len(ptr)\n");
    s.push_str("declare i64 @sal_dict_remove(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_get_or(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_pop(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_pop_or(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_last_key(ptr)\n");
    s.push_str("declare i64 @sal_dict_setdefault(ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_update(ptr, ptr)\n");
    s.push_str("declare void @sal_dict_clear_entries(ptr)\n");
    s.push_str("declare i64 @sal_dict_borrow_raw(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_nested_index(ptr, ptr, ptr)\n");
    s.push_str("declare void @sal_dict_nested_put(ptr, ptr, ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_borrow_slot(ptr, ptr)\n");
    s.push_str("declare i64 @sal_dict_iter_end(ptr)\n");
    s.push_str("declare i64 @sal_dict_iter_next(ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_iter_key(ptr, i64)\n");
    s.push_str("declare i64 @sal_dict_iter_value(ptr, i64)\n");
    s.push_str("declare ptr @sal_dict_keys(ptr)\n");
    s.push_str("declare ptr @sal_dict_values(ptr)\n");
    s.push_str("declare ptr @sal_list_set(ptr, i64, i64)\n");
    s.push_str("declare i64 @sal_list_pop(ptr)\n");
    s.push_str("declare i64 @sal_list_pop_drop(ptr)\n");
    s.push_str("declare i64 @sal_list_reverse(ptr)\n");
    s.push_str("declare i64 @sal_any_box(i64, i64, i64)\n");
    s.push_str("declare void @sal_any_free(i64)\n");
    s.push_str("declare void @sal_any_free_shell(i64)\n");
    s.push_str("declare i64 @sal_any_drop_glue(i64)\n");
    s.push_str("declare i64 @sal_any_clone_glue(i64)\n");
    s.push_str("declare i64 @sal_dict_drop_glue(i64)\n");
    s.push_str("declare i64 @sal_dict_clone_glue(i64)\n");
    s.push_str("declare i64 @sal_bytes_drop_glue(i64)\n");
    s.push_str("declare i64 @sal_tensor_drop_glue(i64)\n");
    s.push_str("declare i64 @sal_bytes_clone_glue(i64)\n");
    s.push_str("declare i64 @sal_list_drop_glue(i64)\n");
    s.push_str("declare i64 @sal_list_clone_glue(i64)\n");
    s.push_str("declare i64 @sal_any_call(i64, i64, i64, i64, i64, i64, i64)\n\n");

    // SPEC «Enlace con Rust»: each Rust symbol once, with its C types.
    EXTERN_FNS.with(|x| {
        *x.borrow_mut() = m.extern_fns.iter().map(|e| (e.name.clone(), e.clone())).collect()
    });
    if !m.extern_fns.is_empty() {
        s.push_str("declare ptr @sal_ffi_own_str(ptr)\n");
        s.push_str("declare ptr @sal_ffi_own_bytes(ptr)\n");
        let mut seen = HashSet::new();
        for e in &m.extern_fns {
            if !seen.insert(e.symbol.clone()) {
                continue;
            }
            let ps: Vec<String> = e
                .params
                .iter()
                .map(|p| if *p == crate::ir::FfiTy::Bool { "i1 zeroext".to_string() } else { p.c_name().to_string() })
                .collect();
            let ret = if e.ret == crate::ir::FfiTy::Bool { "zeroext i1" } else { e.ret.c_name() };
            s.push_str(&format!("declare {ret} @{}({})\n", e.symbol, ps.join(", ")));
        }
        s.push('\n');
    }

    for (name, nparams) in extern_user_fns {
        let sret = opts.fn_sigs.get(name).map_or(false, |g| g.ret.is_some());
        let params: Vec<String> = (0..*nparams)
            .map(|i| if sret && i == 0 { "ptr %arg0".to_string() } else { format!("i64 %arg{i}") })
            .collect();
        let ps = if params.is_empty() {
            String::new()
        } else {
            params.join(", ")
        };
        s.push_str(&format!("declare i64 @{}({ps})\n", llsym(name)));
    }
    if !extern_user_fns.is_empty() {
        s.push('\n');
    }

    s.push_str("@.site.alloc = private unnamed_addr constant [6 x i8] c\"alloc\\00\"\n");
    s.push_str("@.site.matmul = private unnamed_addr constant [7 x i8] c\"matmul\\00\"\n");
    s.push_str("@.site.load = private unnamed_addr constant [5 x i8] c\"load\\00\"\n");
    s.push_str("@.site.softmax = private unnamed_addr constant [8 x i8] c\"softmax\\00\"\n");
    s.push_str("@.site.access = private unnamed_addr constant [7 x i8] c\"access\\00\"\n");
    s.push_str("@.site.index = private unnamed_addr constant [6 x i8] c\"index\\00\"\n\n");

    let mut str_globals: HashMap<String, StrLitGlobal> = HashMap::new();
    let mut str_id = 0u32;
    let mut ensure_str = |raw: &str, s: &mut String, str_globals: &mut HashMap<String, StrLitGlobal>| {
        if str_globals.contains_key(raw) {
            return;
        }
        str_id += 1;
        let gname = format!("@.str.{str_id}");
        let lty = format!("%str.{str_id}.ty");
        let bytes = raw.as_bytes();
        let arr = bytes.len() + 1;
        let blen = bytes.len();
        s.push_str(&format!("{lty} = type {{ i64, i64, [{arr} x i8] }}\n"));
        s.push_str(&format!(
            "{gname} = private unnamed_addr constant {lty} {{ i64 0, i64 {blen}, [{arr} x i8] c\""
        ));
        for &b in bytes {
            match b {
                b'\\' => s.push_str("\\\\"),
                b'"' => s.push_str("\\22"),
                b'\n' => s.push_str("\\0A"),
                b'\t' => s.push_str("\\09"),
                b'\r' => s.push_str("\\0D"),
                b'\0' => s.push_str("\\00"),
                _ if b.is_ascii_graphic() || b == b' ' => s.push(b as char),
                _ => s.push_str(&format!("\\{b:02X}")),
            }
        }
        s.push_str("\\00\" }, align 16\n");
        str_globals.insert(
            raw.to_string(),
            StrLitGlobal {
                sym: gname,
                ty: lty,
                _byte_len: blen,
            },
        );
    };

    for f in &m.functions {
        walk_insts_for_strings(&f.instructions, &mut ensure_str, &mut s, &mut str_globals);
    }
    let mut symbols = std::collections::BTreeSet::new();
    for f in &m.functions {
        collect_symbols(&f.instructions, &mut symbols);
    }
    if opts.emit_entry_main {
        symbols.extend(opts.program_symbols.iter().cloned());
    }
    for name in &symbols {
        emit_symbol_global(&mut s, name);
    }
    if opts.emit_entry_main {
        // `Symbol.from` (subplan 19): the names in byte order, each the address of its bytes.
        let entries: Vec<String> = symbols
            .iter()
            .map(|name| {
                let (sym, ty) = symbol_global(name);
                format!("ptr getelementptr inbounds ({ty}, ptr {sym}, i32 0, i32 2, i32 0)")
            })
            .collect();
        s.push_str(&format!(
            "@sal_sym_table = constant [{} x ptr] [{}]\n@sal_sym_count = constant i64 {}\n",
            entries.len(),
            entries.join(", "),
            entries.len()
        ));
    }
    if !str_globals.is_empty() || !symbols.is_empty() {
        s.push('\n');
    }

    let mut owned_extern: Vec<IrFunction> = Vec::new();
    for (name, nparams) in extern_user_fns {
        owned_extern.push(IrFunction {
            name: name.clone(),
            params: (0..*nparams).map(|i| format!("arg{i}")).collect(),
            instructions: Vec::new(),
            regions: Vec::new(),
            dim_params: Vec::new(),
            host_literals: Vec::new(),
        });
    }
    let mut user_fns: HashMap<String, &IrFunction> =
        m.functions.iter().map(|f| (f.name.clone(), f)).collect();
    for ef in &owned_extern {
        user_fns.insert(ef.name.clone(), ef);
    }

    for f in &m.functions {
        let tensors = &fn_tensors(f, opts, tensors);
        if f.name == "main" {
            if is_straight_line(f) && (fn_has_matmul(f) || fn_has_load(f) || fn_has_tensor_call(f)) {
                emit_host_tensor_fn(
                    f,
                    opts,
                    tensors,
                    &str_globals,
                    &user_fns,
                    HostFnEntry::Main,
                    &mut s,
                );
            } else {
                emit_main_general(f, opts, tensors, &str_globals, &user_fns, &mut s);
            }
        } else if fn_is_fused_matmul_stub(f) {
            emit_matmul_fn(f, &mut s);
        } else if is_straight_line(f) && (fn_has_matmul(f) || fn_has_load(f) || fn_has_tensor_call(f)) {
            emit_host_tensor_fn(
                f,
                opts,
                tensors,
                &str_globals,
                &user_fns,
                HostFnEntry::User,
                &mut s,
            );
        } else {
            emit_general_fn(
                f,
                opts,
                tensors,
                &str_globals,
                &user_fns,
                &opts.struct_defs,
                &mut s,
            );
        }
    }

    emit_any_vtables(m, &user_fns, &mut s);

    if opts.emit_entry_main && !m.functions.iter().any(|f| f.name == "main") {
        emit_main_header(opts, &mut s);
        s.push_str("  call void @sal_runtime_init(i64 %argc, ptr %argv)\n");
        s.push_str("  ret i64 0\n}\n");
    }

    if opts.target.is_windows() && (opts.emit_entry_main || m.functions.iter().any(|f| f.name == "main")) {
        // The Windows CRT calls int main(int, char **), including on ARM64.
        // Widen argc explicitly and truncate SAL's Int result to the C ABI.
        s.push_str("define i32 @main(i32 %argc32, ptr %argv) {\n");
        s.push_str("  %argc64 = zext i32 %argc32 to i64\n");
        s.push_str("  %result64 = call i64 @__sal_native_main(i64 %argc64, ptr %argv)\n");
        s.push_str("  %result32 = trunc i64 %result64 to i32\n");
        s.push_str("  ret i32 %result32\n}\n");
    }
    hoist_allocas(&s)
}

fn emit_main_header(opts: &LlvmOptions, s: &mut String) {
    if opts.target.is_windows() {
        s.push_str("define i64 @__sal_native_main(i64 %argc, ptr %argv) {\n");
    } else {
        s.push_str("define i64 @main(i64 %argc, ptr %argv) {\n");
    }
}

fn walk_insts_for_strings<F>(
    insts: &[IrInst],
    ensure_str: &mut F,
    s: &mut String,
    str_globals: &mut HashMap<String, StrLitGlobal>,
) where
    F: FnMut(&str, &mut String, &mut HashMap<String, StrLitGlobal>),
{
    for inst in insts {
        match inst {
            IrInst::ConstString { value, .. } => {
                ensure_str(value, s, str_globals);
            }
            IrInst::Call { func, args, .. } => {
                if func == "sal_load" || func == "sal_load_f32" {
                    if let Some(path) = args.first() {
                        if path.starts_with('"') {
                            let raw = path.trim_matches('"');
                            ensure_str(raw, s, str_globals);
                        }
                    }
                }
            }
            IrInst::If {
                then_body,
                else_body,
                ..
            } => {
                walk_insts_for_strings(then_body, ensure_str, s, str_globals);
                walk_insts_for_strings(else_body, ensure_str, s, str_globals);
            }
            IrInst::While {
                cond_insts, body, ..
            } => {
                walk_insts_for_strings(cond_insts, ensure_str, s, str_globals);
                walk_insts_for_strings(body, ensure_str, s, str_globals);
            }
            IrInst::Switch {
                arms, default_body, ..
            } => {
                for arm in arms {
                    walk_insts_for_strings(&arm.body, ensure_str, s, str_globals);
                }
                walk_insts_for_strings(default_body, ensure_str, s, str_globals);
            }
            _ => {}
        }
    }
}

fn fn_has_load(f: &IrFunction) -> bool {
    f.instructions.iter().any(|i| {
        matches!(
            i,
            IrInst::Call { func, .. } if func == "sal_load" || func == "sal_load_f32"
        )
    })
}

/// Calls only the host-tensor emitter lowers (the general emitter would drop them).
fn fn_has_tensor_call(f: &IrFunction) -> bool {
    f.instructions.iter().any(|i| {
        matches!(
            i,
            IrInst::Call { func, .. } if matches!(
                func.as_str(),
                "sal_softmax" | "sal_softmax_f32" | "sal_softmax_axis_f32" | "sal_silu" | "sal_transpose_dims_f32"
                    | "sal_silu_f32" | "sal_rope" | "sal_attention_f32" | "sal_qmatmul_f32"
                    | "sal_argmax" | "sal_relu" | "sal_rms_norm"
                    | "sal_reduce" | "sal_tensor_elems"
            )
        )
    })
}

fn fn_has_matmul(f: &IrFunction) -> bool {
    f.instructions.iter().any(|i| {
        matches!(
            i,
            IrInst::Call { func, .. } if func == "sal_matmul_f32" || func == "sal_matmul"
        )
    }) || f.regions.iter().any(|r| {
        r.ops
            .iter()
            .any(|o| matches!(o, FusedOp::Matmul { .. }))
    })
}

/// Fused matmul regions lower to a void stub `(a,b,out,m,k,n)`. Full sal functions that
/// also call attention/rope/load must use `emit_general_fn`, not this stub.
fn fn_is_fused_matmul_stub(f: &IrFunction) -> bool {
    if !fn_has_matmul(f) {
        return false;
    }
    if fn_has_load(f) {
        return false;
    }
    for inst in &f.instructions {
        match inst {
            IrInst::Call { func, .. } => {
                if func != "sal_matmul_f32" && func != "sal_matmul" {
                    return false;
                }
            }
            IrInst::Return { .. } | IrInst::ConstInt { .. } => {}
            _ => return false,
        }
    }
    true
}

fn insts_have_tensor_ops(insts: &[IrInst]) -> bool {
    for inst in insts {
        match inst {
            IrInst::TensorBin { .. }
            | IrInst::TensorBroadcast { .. }
            | IrInst::TensorUnary { .. }
            | IrInst::ConstFloat { .. }
            | IrInst::PlaceCopy { .. } => {
                return true;
            }
            IrInst::Call { func, .. } if is_tensor_call(func) => return true,
            IrInst::If {
                then_body,
                else_body,
                ..
            } => {
                if insts_have_tensor_ops(then_body) || insts_have_tensor_ops(else_body) {
                    return true;
                }
            }
            IrInst::While {
                cond_insts,
                body,
                ..
            } => {
                if insts_have_tensor_ops(cond_insts) || insts_have_tensor_ops(body) {
                    return true;
                }
            }
            IrInst::Switch {
                arms,
                default_body,
                ..
            } => {
                for arm in arms {
                    if insts_have_tensor_ops(&arm.body) {
                        return true;
                    }
                }
                if insts_have_tensor_ops(default_body) {
                    return true;
                }
            }
            IrInst::KernelGrid { body, .. } => {
                if insts_have_tensor_ops(body) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn fn_has_tensor_ops(f: &IrFunction) -> bool {
    insts_have_tensor_ops(&f.instructions)
}

/// What the emitter knows of the buffers of a fn besides their pointers.
#[derive(Default)]
struct BufInfo {
    ssa_elems: HashMap<String, u64>,
    /// Element counts known only at run time (a `?` axis): the LLVM operand that holds them.
    ssa_rt_elems: HashMap<String, String>,
    /// The place (0 cpu, 1 gpu, 2 tpu) of each buffer this fn allocates off the cpu: an
    /// elementwise op's result goes where its input lives.
    buf_place: HashMap<String, Pl>,
    region_open: HashMap<Pl, bool>,
}

struct TensorEmitCtx<'a> {
    f: &'a IrFunction,
    opts: &'a LlvmOptions,
    tensors: &'a HashMap<String, HostTensor>,
    ptrs: &'a mut HashMap<String, String>,
    buf_bytes: &'a mut HashMap<String, u64>,
    /// The buffers this fn has to free, all of which dominate the point of emission.
    owned: &'a mut Vec<String>,
    consts: &'a HashMap<String, i64>,
    floats: &'a HashMap<String, f64>,
    uid: &'a mut u32,
    info: &'a mut BufInfo,
    /// A straight-line body puts the results of its matmuls in a region.
    regions: bool,
    /// The names the IR releases (`sal_tensor_free`, `Drop`): not this emitter's to free.
    ir_freed: &'a HashSet<String>,
    /// The IR values that are tensors ([`tensor_value_names`]).
    tensor_names: &'a HashSet<String>,
}

/// The buffers known before a branch or the body of a loop: what is allocated in it neither
/// dominates nor outlives what follows.
struct TensorScope {
    ptrs: HashMap<String, String>,
    owned: Vec<String>,
    ssa_elems: HashMap<String, u64>,
    ssa_rt_elems: HashMap<String, String>,
}

fn open_scope(te: &TensorEmitCtx<'_>) -> TensorScope {
    TensorScope {
        ptrs: te.ptrs.clone(),
        owned: te.owned.clone(),
        ssa_elems: te.info.ssa_elems.clone(),
        ssa_rt_elems: te.info.ssa_rt_elems.clone(),
    }
}

fn restore_scope(te: &mut TensorEmitCtx<'_>, scope: &TensorScope) {
    *te.ptrs = scope.ptrs.clone();
    *te.owned = scope.owned.clone();
    te.info.ssa_elems = scope.ssa_elems.clone();
    te.info.ssa_rt_elems = scope.ssa_rt_elems.clone();
}

/// A path that reaches the join of an `if` or a `match`, or the next turn of a loop.
struct TensorArm {
    /// Where the text that ends the path goes: before its `br`.
    at: usize,
    ptrs: HashMap<String, String>,
    owned: Vec<String>,
}

fn end_arm(te: &TensorEmitCtx<'_>, s: &str) -> TensorArm {
    TensorArm { at: s.len(), ptrs: te.ptrs.clone(), owned: te.owned.clone() }
}

/// Joins the paths of an `if` or a `match`. `values[j][k]` is the name path `k` gives to the
/// result `dests[j]`; the operand it becomes when a path hands a copy is returned in its place.
/// A tensor result has one owner after the join: a path that gives one that was there before (the
/// IR does not tell a move from a loan) copies it when another path hands a buffer of its own. What a path allocated and keeps to itself is freed at its end,
/// as is what another path gave away.
fn join_arms(
    te: &mut TensorEmitCtx<'_>,
    scope: &TensorScope,
    arms: Vec<TensorArm>,
    dests: &[String],
    values: &[Vec<String>],
    s: &mut String,
) -> Vec<Vec<Option<String>>> {
    let mut copies: Vec<Vec<Option<String>>> = vec![vec![None; arms.len()]; dests.len()];
    let mut text: Vec<String> = vec![String::new(); arms.len()];
    let mut given: Vec<HashSet<String>> = vec![HashSet::new(); arms.len()];
    let mut owned_dests: Vec<String> = Vec::new();
    for (j, dest) in dests.iter().enumerate() {
        if !te.tensor_names.contains(dest) {
            continue;
        }
        let ptr_of = |k: usize| arms[k].ptrs.get(&values[j][k]).cloned();
        let by_ir = te.ir_freed.contains(dest);
        let returned: Vec<bool> =
            (0..arms.len()).map(|k| ptr_of(k).is_some_and(|p| is_returned_tensor(te, &p, &values[j][k]))).collect();
        let owns = |k: usize, given: &[HashSet<String>]| {
            ptr_of(k).filter(|p| {
                let mine = arms[k].owned.contains(p) && (by_ir || !scope.owned.contains(p));
                // The IR releases the local `values[j][k]` where it is not moved, and here it is:
                // a path hands a buffer of its own only for a result that owns it.
                let moved = !arms[k].owned.contains(p) && te.ir_freed.contains(&values[j][k]);
                !given[k].contains(p) && (mine || returned[k] || moved)
            })
        };
        let any = (0..arms.len()).any(|k| owns(k, &given).is_some_and(|p| arms[k].owned.contains(&p)));
        for k in 0..arms.len() {
            if let Some(p) = owns(k, &given).filter(|p| any || arms[k].owned.contains(p)) {
                given[k].insert(p);
            } else if any && !by_ir && !te.ir_freed.contains(&values[j][k]) && !values[j][k].chars().all(|c| c.is_ascii_digit()) {
                *te.uid += 1;
                let cp = format!("tcp_{}", te.uid);
                emit_tensor_copy(te.opts, &cp, &values[j][k], &mut text[k]);
                copies[j][k] = Some(format!("%{cp}_i"));
            }
        }
        if any && !by_ir {
            owned_dests.push(dest.clone());
        }
    }
    // An outer buffer one path gave away is gone after the join: the others free it.
    let lost = |k: usize| -> HashSet<String> {
        scope.owned.iter().filter(|p| !arms[k].owned.contains(p) || given[k].contains(*p)).cloned().collect()
    };
    let all_lost: HashSet<String> = (0..arms.len()).flat_map(lost).collect();
    for (k, arm) in arms.iter().enumerate() {
        let mine = lost(k);
        for p in &arm.owned {
            let outer = scope.owned.contains(p);
            if !given[k].contains(p) && if outer { all_lost.contains(p) && !mine.contains(p) } else { true } {
                emit_free(te.opts, p, &mut text[k]);
            }
        }
    }
    for (k, arm) in arms.iter().enumerate().rev() {
        s.insert_str(arm.at, &text[k]);
    }
    restore_scope(te, scope);
    te.owned.retain(|p| !all_lost.contains(p));
    for d in owned_dests {
        *te.uid += 1;
        let p = format!("tj_{}", te.uid);
        te.ptrs.insert(d, p.clone());
        te.owned.push(p);
    }
    copies
}

/// The tensors a join handed over, as pointers (after its `phi`s).
fn emit_joined_ptrs(te: &TensorEmitCtx<'_>, dests: &[String], s: &mut String) {
    for d in dests {
        if let Some(p) = te.ptrs.get(d).filter(|p| p.starts_with("tj_")) {
            s.push_str(&format!("  %{p} = inttoptr i64 %{d} to ptr\n"));
        }
    }
}

/// A tensor a user fn handed back and no release of the IR names.
fn is_returned_tensor(te: &TensorEmitCtx<'_>, p: &str, name: &str) -> bool {
    p.starts_with("pret_") && te.tensor_names.contains(name) && !te.ir_freed.contains(name)
}

/// `%{cp}_i`: the handle of a copy of the tensor `name`, on the same place.
fn emit_tensor_copy(opts: &LlvmOptions, cp: &str, name: &str, s: &mut String) {
    s.push_str(&format!("  %{cp}_p = inttoptr i64 %{name} to ptr\n"));
    s.push_str(&format!("  %{cp}_n = call i64 @sal_place_size(ptr %{cp}_p)\n"));
    s.push_str(&format!("  %{cp}_w = call i32 @sal_place_of(ptr %{cp}_p)\n"));
    s.push_str(&format!("  %{cp} = call ptr @sal_place_copy(ptr %{cp}_p, i64 %{cp}_n, i32 %{cp}_w)\n"));
    if opts.instrument {
        s.push_str(&format!(
            "  call void @sal_instrument_alloc(ptr %{cp}, i64 %{cp}_n, i32 %{cp}_w, ptr @.site.access)\n"
        ));
    }
    s.push_str(&format!("  %{cp}_i = ptrtoint ptr %{cp} to i64\n"));
}

/// The buffers this fn owns, freed before it returns `value`.
fn free_before_return(te: &TensorEmitCtx<'_>, value: &str, s: &mut String) {
    let kept = te.ptrs.get(value);
    for p in te.owned.iter() {
        if Some(p) != kept {
            emit_free(te.opts, p, s);
        }
    }
}

/// `name` moves into a value the drop glue releases (a struct, a list, an enum…).
fn escape_tensor(te: &mut TensorEmitCtx<'_>, name: &str) {
    if let Some(p) = te.ptrs.get(name) {
        te.owned.retain(|x| x != p);
    }
}

/// A runtime function that reads the tensors it is given; any other keeps them (`sal_list_push`).
fn lends_tensors(func: &str) -> bool {
    func == "sal_list_select" || func.starts_with("sal_print") || func.starts_with("sal_tensor_")
}

/// The tensor a user fn handed back in `dest` is this fn's to free, unless the IR releases it.
fn own_returned_tensor(te: &mut TensorEmitCtx<'_>, func: &str, dest: Option<&str>) {
    let returns_one = te.opts.fn_sigs.get(func).is_some_and(|g| g.ret_tensor);
    if let (true, Some(d)) = (returns_one, dest) {
        if let (false, Some(p)) = (te.ir_freed.contains(d), te.ptrs.get(d)) {
            te.owned.push(p.clone());
        }
    }
}

/// The buffer of `dest` is not this emitter's to free when the IR releases that name: it knows
/// the paths that move it.
fn leave_to_ir(te: &mut TensorEmitCtx<'_>, dest: Option<&str>) {
    if let Some(d) = dest.filter(|d| te.ir_freed.contains(*d)) {
        escape_tensor(te, d);
    }
}

/// `to` moves its operand: once its block is copied to the other place, the fn that owned it frees
/// it. No name keeps the old pointer.
fn free_moved_source(te: &mut TensorEmitCtx<'_>, from: &str, p: &str, s: &mut String) {
    let ir_owns = te.ptrs.iter().any(|(n, q)| q == p && te.ir_freed.contains(n));
    if ir_owns || fn_owns_buffer(te.f, &te.opts.fn_sigs, te.ptrs, te.owned, from, p) {
        emit_free(te.opts, p, s);
        te.owned.retain(|x| x != p);
        te.ptrs.retain(|_, q| q != p);
    }
}

/// The pointer of the tensor `name`: a value with no buffer of this fn behind it (a field, an
/// element, a `phi`) is its handle.
fn ensure_tensor_ptr(te: &mut TensorEmitCtx<'_>, name: &str, s: &mut String) {
    if name.is_empty() || te.ptrs.contains_key(name) || name.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    *te.uid += 1;
    let p = format!("hp_{}", te.uid);
    s.push_str(&format!("  %{p} = inttoptr i64 %{name} to ptr\n"));
    te.ptrs.insert(name.to_string(), p);
}

/// The elements of the buffer `p` with the axes `dims`: their product, or what the runtime
/// recorded when one is a `?` (-1).
fn axes_elems(dims: &[String], uid: &mut u32, p: &str, s: &mut String) -> String {
    let dims: Vec<i64> = dims.iter().filter_map(|d| d.parse().ok()).collect();
    if dims.iter().all(|d| *d >= 0) {
        return dims.iter().product::<i64>().to_string();
    }
    *uid += 1;
    let n = format!("axn_{uid}");
    s.push_str(&format!("  %{n}_b = call i64 @sal_place_size(ptr %{p})\n"));
    s.push_str(&format!("  %{n} = sdiv i64 %{n}_b, 4\n"));
    format!("%{n}")
}

/// A new buffer with the `n` elements of `src`, for a kernel that works in place: the operand is
/// only lent.
fn copy_buffer(
    opts: &LlvmOptions,
    uid: &mut u32,
    src: &str,
    n: &str,
    info: &mut BufInfo,
    owned: &mut Vec<String>,
    s: &mut String,
) -> String {
    *uid += 1;
    let out = format!("cpy_{uid}");
    let place_i = info.buf_place.get(src).copied().unwrap_or(Pl::C(0));
    s.push_str(&format!("  %{out}_b = mul i64 {n}, 4\n"));
    s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_b"), place_i));
    s.push_str(&format!("  call void @sal_tensor_copy_f32(ptr %{out}, ptr %{src}, i64 {n})\n"));
    info.buf_place.insert(out.clone(), place_i);
    owned.push(out.clone());
    out
}

/// `elems, axis, rank, axes…` of an operation on an axis; `args` are the axis and the axes.
fn axis_operands(args: &[String], uid: &mut u32, p: &str, s: &mut String) -> String {
    let elems = axes_elems(&args[1..], uid, p, s);
    let axes: String = args[1..].iter().map(|d| format!(", i64 {d}")).collect();
    format!("i64 {elems}, i64 {}, i64 {}{axes}", args[0], args.len() - 1)
}

/// The arguments of a tensor call that are buffers. Empty: `func` is no tensor call.
fn tensor_call_buffers(func: &str) -> &'static [usize] {
    match func {
        "sal_softmax" | "sal_softmax_f32" | "sal_softmax_axis_f32" | "sal_silu" | "sal_silu_f32" | "sal_rope"
        | "sal_relu" | "sal_reduce" | "sal_tensor_elems" | "sal_argmax"
        | "sal_transpose_f32" | "sal_transpose_dims_f32" | "sal_tensor_set" => &[0],
        "sal_matmul_f32" | "sal_matmul" | "sal_matmul_f16" | "sal_matmul_bf16" | "sal_rms_norm" => &[0, 1],
        "sal_tensor_write_row_f32" | "sal_tensor_write_rows_f32" => &[0, 2],
        "sal_attention_f32" | "sal_qmatmul_f32" => &[0, 1, 2],
        _ => &[],
    }
}

fn is_tensor_call(func: &str) -> bool {
    !tensor_call_buffers(func).is_empty() || matches!(func, "sal_load" | "sal_load_f32" | "sal_tensor_lit")
}

/// The IR values of `f` that are tensors: the results of the tensor ops, what a user fn that
/// returns one gives, the parameters declared so, and the results of the `if`, `match` and loops
/// that carry one.
fn tensor_value_names(f: &IrFunction, opts: &LlvmOptions) -> HashSet<String> {
    let mut names: HashSet<String> = f.host_literals.iter().map(|l| l.ir_name.clone()).collect();
    if let Some(sig) = opts.fn_sigs.get(&f.name) {
        names.extend(sig.tensor_params.iter().flatten().map(|t| t.name.clone()));
    }
    loop {
        let before = names.len();
        add_tensor_names(&f.instructions, opts, &mut names);
        if names.len() == before {
            return names;
        }
    }
}

fn add_tensor_names(insts: &[IrInst], opts: &LlvmOptions, names: &mut HashSet<String>) {
    for inst in insts {
        match inst {
            IrInst::TensorBin { dest, .. } | IrInst::TensorBroadcast { dest, .. } | IrInst::TensorUnary { dest, .. } | IrInst::PlaceCopy { dest, .. }
            | IrInst::TensorRebind { dest, .. } => {
                names.insert(dest.clone());
            }
            IrInst::Call { dest: Some(d), func, .. } => {
                let scalar = matches!(func.as_str(), "sal_tensor_elems" | "sal_argmax");
                if (is_tensor_call(func) && !scalar) || opts.fn_sigs.get(func).is_some_and(|g| g.ret_tensor) {
                    names.insert(d.clone());
                }
            }
            IrInst::If { then_body, else_body, then_val, else_val, dest, carried, .. } => {
                add_tensor_names(then_body, opts, names);
                add_tensor_names(else_body, opts, names);
                if names.contains(then_val) || names.contains(else_val) {
                    names.insert(dest.clone());
                }
                for c in carried {
                    if names.contains(&c.then_val) || names.contains(&c.else_val) {
                        names.insert(c.dest.clone());
                    }
                }
            }
            IrInst::While { cond_insts, body, carried, .. } => {
                for c in carried {
                    if names.contains(&c.incoming) || names.contains(&c.updated) {
                        names.insert(c.dest.clone());
                    }
                }
                add_tensor_names(cond_insts, opts, names);
                add_tensor_names(body, opts, names);
            }
            IrInst::Switch { arms, default_body, default_val, dest, .. } => {
                for a in arms {
                    add_tensor_names(&a.body, opts, names);
                }
                add_tensor_names(default_body, opts, names);
                if names.contains(default_val) || arms.iter().any(|a| names.contains(&a.value)) {
                    names.insert(dest.clone());
                }
            }
            _ => {}
        }
    }
}

/// The straight-line emitter ([`emit_host_tensor_fn`]) knows no branch, loop nor composite value:
/// a fn with one goes through the general emitter.
fn is_straight_line(f: &IrFunction) -> bool {
    let last = f.instructions.len().saturating_sub(1);
    f.instructions.iter().enumerate().all(|(i, inst)| match inst {
        IrInst::Return { .. } => i == last,
        IrInst::Call { func, .. } if crate::ir::is_fixed_array_op(func) => false,
        IrInst::If { .. } | IrInst::While { .. } | IrInst::Switch { .. } | IrInst::Aggregate { .. }
        | IrInst::Extract { .. } | IrInst::EnumMake { .. } | IrInst::EnumTag { .. } | IrInst::EnumField { .. } => false,
        _ => true,
    })
}

/// The shapes and literals of `f` alone: `t1` and a parameter `x` name other tensors in the
/// other fns.
fn fn_tensors(f: &IrFunction, opts: &LlvmOptions, all: &HashMap<String, HostTensor>) -> HashMap<String, HostTensor> {
    let mut own: HashMap<String, HostTensor> =
        all.iter().filter(|(_, t)| t.owner_fn == f.name).map(|(k, t)| (k.clone(), t.clone())).collect();
    let mk = |name: &str, rows: u64, cols: u64, data: Vec<f32>| HostTensor {
        owner_fn: f.name.clone(),
        ir_name: name.to_string(),
        rows,
        cols,
        data,
    };
    for tp in opts.fn_sigs.get(&f.name).iter().flat_map(|g| g.tensor_params.iter().flatten()) {
        let dim = |i: usize| tp.dims[i].unwrap_or(0);
        match tp.dims.len() {
            0 => {}
            1 if tp.dims[0].is_none() => {}
            1 => {
                own.insert(tp.name.clone(), mk(&tp.name, 1, dim(0), Vec::new()));
            }
            // `rows` and `cols` say nothing of the other axes (`ssa_elems`, or the runtime).
            n if n > 2 || (tp.dims[n - 2].is_none() && tp.dims[n - 1].is_none()) => {}
            n => {
                own.insert(tp.name.clone(), mk(&tp.name, dim(n - 2), dim(n - 1), Vec::new()));
            }
        }
    }
    for l in &f.host_literals {
        own.insert(l.ir_name.clone(), mk(&l.ir_name, l.rows, l.cols, l.data.clone()));
    }
    own
}

/// The number of elements of the buffer behind `name`: a constant, an operand, or what the
/// runtime recorded of its block.
fn tensor_len_op(te: &mut TensorEmitCtx<'_>, name: &str, s: &mut String) -> (u64, Option<String>) {
    let known = te.info.ssa_elems.get(name).copied()
        .unwrap_or_else(|| te.tensors.get(name).map(|t| t.rows.saturating_mul(t.cols)).unwrap_or(0));
    if known > 0 {
        return (known, Some(known.to_string()));
    }
    if let Some(op) = te.info.ssa_rt_elems.get(name) {
        return (0, Some(op.clone()));
    }
    let Some(p) = te.ptrs.get(name).cloned() else { return (0, None) };
    *te.uid += 1;
    let n = format!("tlen_{}", te.uid);
    s.push_str(&format!("  %{n}_b = call i64 @sal_place_size(ptr %{p})\n"));
    s.push_str(&format!("  %{n} = sdiv i64 %{n}_b, 4\n"));
    (0, Some(format!("%{n}")))
}

/// A literal, allocated and filled where the IR has it.
fn emit_materialize_host_tensor(te: &mut TensorEmitCtx<'_>, name: &str, t: &HostTensor, s: &mut String) {
    let elems = t.rows.saturating_mul(t.cols).max(1);
    *te.uid += 1;
    let ptr = format!("buf_{}", te.uid);
    let nbytes = elems.saturating_mul(4);
    emit_alloc(te.opts, &ptr, nbytes, "alloc", s);
    for (i, &v) in t.data.iter().enumerate() {
        s.push_str(&format!(
            "  %{ptr}_gep{i} = getelementptr float, ptr %{ptr}, i64 {i}\n"
        ));
        s.push_str(&format!(
            "  store float {}, ptr %{ptr}_gep{i}\n",
            fmt_float(v)
        ));
    }
    te.ptrs.insert(name.to_string(), ptr.clone());
    te.buf_bytes.insert(name.to_string(), nbytes);
    s.push_str(&format!("  %{name} = ptrtoint ptr %{ptr} to i64\n"));
    if !te.ir_freed.contains(name) {
        te.owned.push(ptr);
    }
}

/// `name` is a literal of `f`.
fn tensor_names_literal(f: &IrFunction, name: &str) -> bool {
    f.host_literals.iter().any(|l| l.ir_name == name)
}

fn seed_tensor_ptrs_for_fn(
    f: &IrFunction,
    tensors: &HashMap<String, HostTensor>,
    s: &mut String,
    ptrs: &mut HashMap<String, String>,
    uid: &mut u32,
    consts: &mut HashMap<String, i64>,
) {
    for p in &f.params {
        // The hidden buffer of a struct return is a `ptr` already (`param_decl`).
        if p == "sret" {
            ptrs.entry(p.clone()).or_insert_with(|| p.clone());
            continue;
        }
        if !ptrs.contains_key(p) {
            *uid += 1;
            let slot = format!("p{uid}");
            s.push_str(&format!("  %{slot} = inttoptr i64 %{p} to ptr\n"));
            ptrs.insert(p.clone(), slot);
        }
        if let Some(t) = tensors.get(p) {
            if t.owner_fn != f.name {
                continue;
            }
            let len = t.rows.saturating_mul(t.cols).max(1);
            if len > 0 {
                let dim = format!("{p}_d0");
                if !consts.contains_key(&dim) && !f.dim_params.contains(&dim) {
                    consts.insert(dim.clone(), len as i64);
                    s.push_str(&format!("  %{dim} = add i64 0, {len}\n"));
                }
            }
        }
    }
}

/// The `on` region the matmul with result `dest` belongs to.
fn region_of_matmul<'f>(f: &'f IrFunction, dest: Option<&str>) -> Option<&'f crate::ir::FusedRegion> {
    f.regions.iter().find(|r| r.matmuls.iter().any(|m| Some(m.as_str()) == dest))
}

fn region_has_relu_epilogue(r: &crate::ir::FusedRegion) -> bool {
    r.matmuls.len() == 1
        && matches!(r.ops.as_slice(), [FusedOp::Matmul { .. }, FusedOp::MapEpilogue { op, .. }] if op == "relu")
}

fn is_matmul_runtime(func: &str) -> bool {
    matches!(
        func,
        "sal_matmul_f32" | "sal_matmul" | "sal_matmul_f16" | "sal_matmul_bf16"
    )
}

/// Derive (m, k, n) from host tensor shapes; `None` when an axis is still unknown.
fn matmul_dims(
    lhs: &str,
    rhs: &str,
    tensors: &HashMap<String, HostTensor>,
) -> Option<(u64, u64, u64)> {
    let a = tensors.get(lhs)?;
    let b = tensors.get(rhs)?;
    // a: m×k, b: k×n
    if a.cols != b.rows && a.cols != 0 && b.rows != 0 {
        // Static mismatch — still emit with a.cols as k if both known; caller may fail at runtime.
    }
    let m = a.rows;
    let k = a.cols;
    let n = b.cols;
    if m == 0 || k == 0 || n == 0 {
        return None;
    }
    Some((m, k, n))
}

/// Resolve a dim SSA name to a concrete i64 (ConstInt or host shape), or a runtime `%name`.
#[derive(Debug, Clone)]
enum DimOperand {
    Imm(u64),
    Runtime(String),
}

fn const_int_map(f: &IrFunction) -> HashMap<String, i64> {
    let mut m = HashMap::new();
    for inst in &f.instructions {
        if let IrInst::ConstInt { dest, value } = inst {
            m.insert(dest.clone(), *value);
        }
    }
    m
}

/// The integer and float constants of `f`, those of its branches and loops included.
fn all_consts(f: &IrFunction) -> (HashMap<String, i64>, HashMap<String, f64>) {
    fn go(insts: &[IrInst], ints: &mut HashMap<String, i64>, floats: &mut HashMap<String, f64>) {
        for inst in insts {
            match inst {
                IrInst::ConstInt { dest, value } => {
                    ints.insert(dest.clone(), *value);
                }
                IrInst::ConstFloat { dest, value } => {
                    floats.insert(dest.clone(), *value);
                }
                IrInst::If { then_body, else_body, .. } => {
                    go(then_body, ints, floats);
                    go(else_body, ints, floats);
                }
                IrInst::While { cond_insts, body, .. } => {
                    go(cond_insts, ints, floats);
                    go(body, ints, floats);
                }
                IrInst::Switch { arms, default_body, .. } => {
                    arms.iter().for_each(|a| go(&a.body, ints, floats));
                    go(default_body, ints, floats);
                }
                _ => {}
            }
        }
    }
    let (mut ints, mut floats) = (HashMap::new(), HashMap::new());
    go(&f.instructions, &mut ints, &mut floats);
    (ints, floats)
}

/// Some instruction of `insts` allocates or reads a tensor buffer.
fn insts_use_buffers(insts: &[IrInst]) -> bool {
    insts.iter().any(|inst| match inst {
        IrInst::TensorBin { .. } | IrInst::TensorBroadcast { .. } | IrInst::TensorUnary { .. } | IrInst::PlaceCopy { .. } => true,
        IrInst::Call { func, .. } => is_tensor_call(func),
        IrInst::If { then_body, else_body, .. } => insts_use_buffers(then_body) || insts_use_buffers(else_body),
        IrInst::While { cond_insts, body, .. } => insts_use_buffers(cond_insts) || insts_use_buffers(body),
        IrInst::Switch { arms, default_body, .. } => {
            arms.iter().any(|a| insts_use_buffers(&a.body)) || insts_use_buffers(default_body)
        }
        IrInst::KernelGrid { body, .. } => insts_use_buffers(body),
        _ => false,
    })
}

fn const_float_map(f: &IrFunction) -> HashMap<String, f64> {
    let mut m = HashMap::new();
    for inst in &f.instructions {
        if let IrInst::ConstFloat { dest, value } = inst {
            m.insert(dest.clone(), *value);
        }
    }
    m
}

fn tensor_bin_op_code(op: &str) -> i32 {
    match op {
        "add" => 0,
        "sub" => 1,
        "mul" => 2,
        "div" => 3,
        "eq" => 4,
        "ne" => 5,
        "lt" => 6,
        "le" => 7,
        "gt" => 8,
        "ge" => 9,
        _ => 0,
    }
}

fn is_tensor_cmp_op(op: &str) -> bool {
    matches!(op, "eq" | "ne" | "lt" | "le" | "gt" | "ge")
}

fn resolve_dim_operand(
    name: &str,
    consts: &HashMap<String, i64>,
    dim_params: &[String],
) -> DimOperand {
    if let Some(v) = consts.get(name) {
        return DimOperand::Imm(*v as u64);
    }
    if name.chars().all(|c| c.is_ascii_digit()) {
        return DimOperand::Imm(name.parse().unwrap_or(0));
    }
    let _ = dim_params;
    DimOperand::Runtime(name.to_string())
}

/// Prefer IR Call dim args (`m,k,n` SSA names); fall back to host tensor shapes.
fn resolve_matmul_mnk(
    args: &[String],
    consts: &HashMap<String, i64>,
    f: &IrFunction,
    tensors: &HashMap<String, HostTensor>,
) -> Option<(DimOperand, DimOperand, DimOperand)> {
    let lhs = args.first().map(String::as_str).unwrap_or("");
    let rhs = args.get(1).map(String::as_str).unwrap_or("");
    if args.len() >= 5 {
        let m = resolve_dim_operand(&args[2], consts, &f.dim_params);
        let k = resolve_dim_operand(&args[3], consts, &f.dim_params);
        let n = resolve_dim_operand(&args[4], consts, &f.dim_params);
        // Fill Imm gaps from host tensors when IR named a dim_param but literal/shape is known.
        let m = fill_dim_from_host(m, tensors.get(lhs).map(|t| t.rows));
        let k = fill_dim_from_host(k, tensors.get(lhs).map(|t| t.cols));
        let n = fill_dim_from_host(n, tensors.get(rhs).map(|t| t.cols));
        return Some((m, k, n));
    }
    matmul_dims(lhs, rhs, tensors).map(|(m, k, n)| {
        (
            DimOperand::Imm(m),
            DimOperand::Imm(k),
            DimOperand::Imm(n),
        )
    })
}

fn fill_dim_from_host(op: DimOperand, host: Option<u64>) -> DimOperand {
    match (&op, host) {
        (DimOperand::Runtime(_), Some(v)) if v > 0 => DimOperand::Imm(v),
        _ => op,
    }
}

fn dim_llvm_op(d: &DimOperand) -> String {
    match d {
        DimOperand::Imm(v) => format!("{v}"),
        DimOperand::Runtime(n) => format!("%{n}"),
    }
}

enum HostFnEntry {
    Main,
    User,
}

/// The tensor calls of the IR (`sal_matmul_f32`, `sal_relu`, `sal_argmax`…), over the buffers
/// `te` tracks. `false`: `func` is none of them.
fn emit_tensor_call(
    te: &mut TensorEmitCtx<'_>,
    func: &str,
    args: &[String],
    dest: Option<&str>,
    str_globals: &HashMap<String, StrLitGlobal>,
    s: &mut String,
) -> bool {
    for i in tensor_call_buffers(func) {
        if let Some(a) = args.get(*i) {
            ensure_tensor_ptr(te, a, s);
        }
    }
    if func == "sal_tensor_lit" {
        if let (Some(d), Some(t)) = (dest, dest.and_then(|d| te.tensors.get(d))) {
            emit_materialize_host_tensor(te, d, t, s);
        }
        return true;
    }
    if func == "sal_tensor_set" && args.len() == 3 {
        let p = tensor_ptr_operand(&args[0], te.ptrs);
        *te.uid += 1;
        let c = format!("cell_{}", te.uid);
        s.push_str(&format!("  %{c} = getelementptr float, ptr {p}, i64 {}
", i64_operand(&args[1], te.consts)));
        s.push_str(&format!("  %{c}_d = bitcast i64 {} to double
", i64_operand(&args[2], te.consts)));
        s.push_str(&format!("  %{c}_f = fptrunc double %{c}_d to float
  store float %{c}_f, ptr %{c}
"));
        return true;
    }
    // Elements of the first operand: 0 and an operand when only the run time knows them.
    let (elems, elems_op) = match func {
        "sal_softmax" | "sal_softmax_f32" | "sal_silu" | "sal_silu_f32" | "sal_relu" | "sal_rms_norm" | "sal_reduce" | "sal_rope" => {
            args.first().map(|a| tensor_len_op(te, a, s)).unwrap_or((0, None))
        }
        _ => (0, None),
    };
    let (f, opts, tensors, consts) = (te.f, te.opts, te.tensors, te.consts);
    let regions = te.regions;
    let (ptrs, owned, uid, info) = (&mut *te.ptrs, &mut *te.owned, &mut *te.uid, &mut *te.info);
    if func == "sal_load" || func == "sal_load_f32" {
        emit_load(dest, args, opts, str_globals, ptrs, owned, uid, s);
    } else if is_matmul_runtime(func) {
        let region = region_of_matmul(f, dest);
        let place = region.map(|r| r.place.clone()).unwrap_or_else(|| "cpu".into());
        let place_i = place_to_i32(&place);
        let peak = region.and_then(|r| r.peak_bytes.get(r.place.as_str()).copied()).unwrap_or(0);
        if regions && peak > 0 && !info.region_open.get(&place_i).copied().unwrap_or(false) {
            s.push_str(&format!(
                "  call void @sal_region_begin(i64 {}, i64 {peak})\n",
                place_i.i64()
            ));
            info.region_open.insert(place_i, true);
        }
        let relu = region.is_some_and(region_has_relu_epilogue);
        let lhs = args.first().map(String::as_str).unwrap_or("");
        let rhs = args.get(1).map(String::as_str).unwrap_or("");
        let dims = resolve_matmul_mnk(args, consts, f, tensors).or_else(|| {
            // Last-resort smoke: 2×2 when both buffers hold 4 floats.
            let a = tensors.get(lhs)?;
            let b = tensors.get(rhs)?;
            if a.data.len() == 4 && b.data.len() == 4 {
                Some((
                    DimOperand::Imm(2),
                    DimOperand::Imm(2),
                    DimOperand::Imm(2),
                ))
            } else {
                None
            }
        });
        if let Some((m, k, n)) = dims {
            let a_ptr = ptrs
                .get(lhs)
                .cloned()
                .unwrap_or_else(|| "null".into());
            let b_ptr = ptrs
                .get(rhs)
                .cloned()
                .unwrap_or_else(|| "null".into());
            *uid += 1;
            let out = format!("out_{uid}");
            // Same numeric kernel on cpu/gpu/tpu; allocate on the region's place heap.
            if !place_i.is_cpu() {
                s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
            }
            match (&m, &n) {
                (DimOperand::Imm(mv), DimOperand::Imm(nv)) => {
                    let out_elems = mv.saturating_mul(*nv);
                    let out_bytes = out_elems.saturating_mul(4);
                    emit_alloc_place(opts, &out, out_bytes, place_i, "matmul", s);
                }
                _ => {
                    let m_op = dim_llvm_op(&m);
                    let n_op = dim_llvm_op(&n);
                    s.push_str(&format!(
                        "  %{out}_elems = mul i64 {m_op}, {n_op}\n"
                    ));
                    s.push_str(&format!(
                        "  %{out}_bytes = mul i64 %{out}_elems, 4\n"
                    ));
                    if opts.instrument {
                        s.push_str(&format!(
                            "  %{out} = call ptr @sal_instrument_malloc(i64 %{out}_bytes, i32 {place_i}, ptr @.site.matmul)\n"
                        ));
                    } else {
                        s.push_str(&format!(
                            "  %{out} = call ptr @sal_place_malloc(i64 %{out}_bytes, i32 {place_i})\n"
                        ));
                    }
                }
            }
            owned.push(out.clone());
            info.buf_place.insert(out.clone(), place_i);
            if opts.instrument {
                emit_instrument_matmul_ptrs(
                    &a_ptr, &b_ptr, &m, &k, &n, place_i, s,
                );
            }
            let a_op = if a_ptr == "null" {
                "null".into()
            } else {
                format!("%{a_ptr}")
            };
            let b_op = if b_ptr == "null" {
                "null".into()
            } else {
                format!("%{b_ptr}")
            };
            let m_op = dim_llvm_op(&m);
            let k_op = dim_llvm_op(&k);
            let n_op = dim_llvm_op(&n);
            let mm_fn = if func == "sal_matmul_f16" {
                "sal_matmul_f16"
            } else if func == "sal_matmul_bf16" {
                "sal_matmul_bf16"
            } else {
                "sal_matmul_f32"
            };
            s.push_str(&format!(
                "  call void @{mm_fn}(ptr {a_op}, ptr {b_op}, ptr %{out}, i64 {m_op}, i64 {k_op}, i64 {n_op})\n"
            ));
            if opts.instrument {
                match (&m, &n) {
                    (DimOperand::Imm(mv), DimOperand::Imm(nv)) => {
                        let out_elems = mv.saturating_mul(*nv);
                        s.push_str(&format!(
                            "  call void @sal_instrument_check_f32(ptr %{out}, i64 {out_elems}, ptr @.site.matmul)\n"
                        ));
                    }
                    _ => {
                        s.push_str(&format!(
                            "  call void @sal_instrument_check_f32(ptr %{out}, i64 %{out}_elems, ptr @.site.matmul)\n"
                        ));
                    }
                }
            }
            // Fused relu epilogue: in-place; unroll only for concrete extents.
            if relu {
                if let (DimOperand::Imm(mv), DimOperand::Imm(nv)) = (&m, &n) {
                    let out_elems = mv.saturating_mul(*nv);
                    for i in 0..out_elems {
                        s.push_str(&format!(
                            "  %{out}_rgep{i} = getelementptr float, ptr %{out}, i64 {i}\n"
                        ));
                        s.push_str(&format!(
                            "  %{out}_rv{i} = load float, ptr %{out}_rgep{i}\n"
                        ));
                        s.push_str(&format!(
                            "  %{out}_rc{i} = fcmp olt float %{out}_rv{i}, 0.0\n"
                        ));
                        s.push_str(&format!(
                            "  %{out}_rr{i} = select i1 %{out}_rc{i}, float 0.0, float %{out}_rv{i}\n"
                        ));
                        s.push_str(&format!(
                            "  store float %{out}_rr{i}, ptr %{out}_rgep{i}\n"
                        ));
                    }
                } else {
                    s.push_str(
                        "  ; relu epilogue skipped for dynamic out extent (no host loop)\n",
                    );
                }
            }
            if let Some(d) = dest {
                // The value of a matmul is its buffer, like any other tensor.
                s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
                ptrs.insert(d.to_string(), out.clone());
            }
            let out_elems = match (&m, &n) {
                (DimOperand::Imm(mv), DimOperand::Imm(nv)) => {
                    DimOperand::Imm(mv.saturating_mul(*nv))
                }
                _ => DimOperand::Runtime(format!("{out}_elems")),
            };
            match (dest, &out_elems) {
                (Some(d), DimOperand::Imm(ne)) => {
                    info.ssa_elems.insert(d.to_string(), *ne);
                }
                (Some(d), DimOperand::Runtime(ne)) => {
                    info.ssa_rt_elems.insert(d.to_string(), format!("%{ne}"));
                }
                _ => {}
            }
        } else {
            s.push_str(
                "  ; matmul dims unknown (no IR lengths / host shapes); skipped\n",
            );
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
    } else if func == "sal_softmax" || func == "sal_softmax_f32" {
        match (args.first().and_then(|a| ptrs.get(a)).cloned(), elems_op) {
            (Some(src), Some(n_op)) => {
                let p = copy_buffer(opts, uid, &src, &n_op, info, owned, s);
                s.push_str(&format!("  call void @sal_softmax_f32(ptr %{p}, i64 {n_op})\n"));
                if opts.instrument {
                    s.push_str(&format!(
                        "  call void @sal_instrument_check_f32(ptr %{p}, i64 {n_op}, ptr @.site.softmax)\n"
                    ));
                }
                if let Some(d) = dest {
                    ptrs.insert(d.to_string(), p.clone());
                    record_len(&mut info.ssa_elems, &mut info.ssa_rt_elems, d, elems, &n_op);
                    s.push_str(&format!("  %{d} = ptrtoint ptr %{p} to i64\n"));
                }
            }
            _ => {
                if let Some(d) = dest {
                    s.push_str(&format!("  %{d} = add i64 0, 0\n"));
                }
            }
        }
    } else if (func == "sal_transpose_f32" && args.len() == 3) || (func == "sal_transpose_dims_f32" && args.len() >= 3) {
        let src = ptrs.get(&args[0]).cloned().unwrap_or_default();
        *uid += 1;
        let out = format!("tr_{uid}");
        let place_i = place_of_arg(ptrs, &info.buf_place, &args[0]);
        info.buf_place.insert(out.clone(), place_i);
        if func == "sal_transpose_f32" {
            let rows = i64_operand(&args[1], consts);
            let cols = i64_operand(&args[2], consts);
            s.push_str(&format!("  %{out}_n = mul i64 {rows}, {cols}\n"));
            s.push_str(&format!("  %{out}_b = mul i64 %{out}_n, 4\n"));
            s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_b"), place_i));
            s.push_str(&format!(
                "  call void @sal_transpose_f32(ptr %{out}, ptr %{src}, i64 {rows}, i64 {cols})\n"
            ));
        } else {
            let elems = axes_elems(&args[1..], uid, &src, s);
            s.push_str(&format!("  %{out}_b = mul i64 {elems}, 4\n"));
            s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_b"), place_i));
            let axes: String = args[1..].iter().map(|d| format!(", i64 {d}")).collect();
            s.push_str(&format!(
                "  call void (ptr, ptr, i64, i64, ...) @sal_transpose_dims_f32(ptr %{out}, ptr %{src}, i64 {elems}, i64 {}{axes})\n",
                args.len() - 1
            ));
        }
        // `transpose(t)` moves `t` (`is_move_fn` in src/ownership.rs) and this
        // backend copies: the input this fn owns is released here, once.
        if let Some(p) = ptrs.get(&args[0]).cloned() {
            if fn_owns_buffer(f, &opts.fn_sigs, ptrs, owned, &args[0], &p) {
                emit_free(opts, &p, s);
                owned.retain(|x| x != &p);
                ptrs.retain(|_, x| x != &p);
            }
        }
        owned.push(out.clone());
        if let Some(d) = dest {
            ptrs.insert(d.to_string(), out.clone());
            s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
        }
    } else if func == "sal_softmax_axis_f32" && args.len() >= 3 {
        if let Some(src) = ptrs.get(&args[0]).cloned() {
            let shape = axis_operands(&args[1..], uid, &src, s);
            let n = axes_elems(&args[2..], uid, &src, s);
            let p = copy_buffer(opts, uid, &src, &n, info, owned, s);
            s.push_str(&format!(
                "  call void (ptr, i64, i64, i64, ...) @sal_softmax_dims_f32(ptr %{p}, {shape})\n"
            ));
            if let Some(d) = dest {
                ptrs.insert(d.to_string(), p.clone());
                s.push_str(&format!("  %{d} = ptrtoint ptr %{p} to i64\n"));
            }
        }
    } else if func == "sal_tensor_write_row_f32" && args.len() >= 4 {
        let cache = ptrs.get(&args[0]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let seq = i64_operand(&args[1], consts);
        let row = ptrs.get(&args[2]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let row_elems = i64_operand(&args[3], consts);
        s.push_str(&format!(
            "  call void @sal_tensor_write_row_f32(ptr {cache}, i64 {seq}, ptr {row}, i64 {row_elems})\n"
        ));
    } else if func == "sal_tensor_write_rows_f32" && args.len() >= 5 {
        let cache = ptrs.get(&args[0]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let seq = i64_operand(&args[1], consts);
        let block = ptrs.get(&args[2]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let n_rows = i64_operand(&args[3], consts);
        let row_elems = i64_operand(&args[4], consts);
        s.push_str(&format!(
            "  call void @sal_tensor_write_rows_f32(ptr {cache}, i64 {seq}, ptr {block}, i64 {n_rows}, i64 {row_elems})\n"
        ));
    } else if func == "sal_rope" && args.len() >= 4 {
        let input = args[0].as_str();
        let seq = i64_operand(&args[1], consts);
        let dim = i64_operand(&args[2], consts);
        let pos = i64_operand(&args[3], consts);
        if let (Some(src), Some(n)) = (ptrs.get(input).cloned(), elems_op) {
            let p = copy_buffer(opts, uid, &src, &n, info, owned, s);
            s.push_str(&format!(
                "  call void @sal_rope_f32(ptr %{p}, i64 {seq}, i64 {dim}, i64 {pos})\n"
            ));
            if let Some(d) = dest {
                ptrs.insert(d.to_string(), p.clone());
                s.push_str(&format!("  %{d} = ptrtoint ptr %{p} to i64\n"));
            }
        } else if let Some(d) = dest {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
        }
    } else if (func == "sal_silu" || func == "sal_silu_f32") && !args.is_empty() {
        let input = args[0].as_str();
        let len = elems;
        *uid += 1;
        let out = format!("silu_{uid}");
        let place_i = place_of_arg(ptrs, &info.buf_place, input);
        // A length only known at run time (a `?` axis) comes as an operand.
        let len_op = elems_op;
        if let Some(len_op) = len_op {
            emit_len_alloc(opts, &out, len, &len_op, place_i, "silu", s);
            info.buf_place.insert(out.clone(), place_i);
            owned.push(out.clone());
            let in_ptr = ptrs.get(input).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
            s.push_str(&format!(
                "  call void @sal_silu_f32(ptr %{out}, ptr {in_ptr}, i64 {len_op})\n"
            ));
            if let Some(d) = dest {
                ptrs.insert(d.to_string(), out.clone());
                record_len(&mut info.ssa_elems, &mut info.ssa_rt_elems, d, len, &len_op);
                s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
            }
        } else {
            s.push_str("  call void @sal_panic(ptr @sal_tensor_shape_unknown)\n");
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
    } else if (func == "sal_relu" || func == "sal_rms_norm") && !args.is_empty() {
        let input = args[0].as_str();
        let len = elems;
        *uid += 1;
        let out = format!("elt_{uid}");
        let place_i = place_of_arg(ptrs, &info.buf_place, input);
        // A length only known at run time (a `?` axis) comes as an operand.
        let len_op = elems_op;
        if let Some(len_op) = len_op {
            emit_len_alloc(opts, &out, len, &len_op, place_i, "elt", s);
            info.buf_place.insert(out.clone(), place_i);
            owned.push(out.clone());
            let in_ptr = ptrs.get(input).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
            if func == "sal_relu" {
                s.push_str(&format!(
                    "  call void @sal_relu_f32(ptr %{out}, ptr {in_ptr}, i64 {len_op})\n"
                ));
            } else {
                let w_ptr = args
                    .get(1)
                    .and_then(|w| ptrs.get(w))
                    .map(|p| format!("%{p}"))
                    .unwrap_or_else(|| "null".into());
                s.push_str(&format!(
                    "  call void @sal_rms_norm_f32(ptr %{out}, ptr {in_ptr}, ptr {w_ptr}, i64 {len_op}, double 0x3EE4F8B588E368F1)\n"
                ));
            }
            if let Some(d) = dest {
                ptrs.insert(d.to_string(), out.clone());
                record_len(&mut info.ssa_elems, &mut info.ssa_rt_elems, d, len, &len_op);
                s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
            }
        } else {
            s.push_str("  call void @sal_panic(ptr @sal_tensor_shape_unknown)\n");
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
    } else if func == "sal_reduce" && !args.is_empty() {
        let input = args[0].as_str();
        let in_ptr = ptrs.get(input).cloned();
        *uid += 1;
        let out = format!("red_{uid}");
        let place_i = place_of_arg(ptrs, &info.buf_place, input);
        match (in_ptr, elems_op) {
            (Some(p), _) if args.len() >= 3 => {
                let shape = axis_operands(&args[1..], uid, &p, s);
                s.push_str(&format!("  %{out}_n = call i64 (i64, i64, i64, ...) @sal_reduce_len({shape})\n"));
                s.push_str(&format!("  %{out}_nb = mul i64 %{out}_n, 4\n"));
                s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_nb"), place_i));
                s.push_str(&format!(
                    "  call void (ptr, ptr, i64, i64, i64, ...) @sal_reduce_dims_f32(ptr %{p}, ptr %{out}, {shape})\n"
                ));
                if let Some(d) = dest {
                    info.ssa_rt_elems.insert(d.to_string(), format!("%{out}_n"));
                }
            }
            // No axis folds everything.
            (Some(p), Some(n)) => {
                emit_alloc_place(opts, &out, 4, place_i, "red", s);
                s.push_str(&format!(
                    "  call void @sal_reduce_strided_f32(ptr %{p}, ptr %{out}, i64 1, i64 {n}, i64 1)\n"
                ));
                if let Some(d) = dest {
                    info.ssa_elems.insert(d.to_string(), 1);
                }
            }
            _ => {
                s.push_str("  call void @sal_panic(ptr @sal_tensor_shape_unknown)\n");
                if let Some(d) = dest {
                    s.push_str(&format!("  %{d} = add i64 0, 0\n"));
                }
                return true;
            }
        }
        info.buf_place.insert(out.clone(), place_i);
        owned.push(out.clone());
        if let Some(d) = dest {
            ptrs.insert(d.to_string(), out.clone());
            s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
        }
    } else if func == "sal_attention_f32" && args.len() >= 8 {
        let q = ptrs.get(&args[0]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let k = ptrs.get(&args[1]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let v = ptrs.get(&args[2]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let seq = i64_operand(&args[3], consts);
        let heads = i64_operand(&args[4], consts);
        let kv = i64_operand(&args[5], consts);
        let hd = i64_operand(&args[6], consts);
        let causal = i64_operand(&args[7], consts);
        *uid += 1;
        let out = format!("attn_{uid}");
        let elems = format!("({seq}*{heads}*{hd})");
        s.push_str(&format!(
            "  %{out}_bytes = mul i64 {seq}, {heads}\n  %{out}_b2 = mul i64 %{out}_bytes, {hd}\n  %{out}_b3 = mul i64 %{out}_b2, 4\n"
        ));
        let place_i = place_of_arg(ptrs, &info.buf_place, &args[0]);
        info.buf_place.insert(out.clone(), place_i);
        s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_b3"), place_i));
        owned.push(out.clone());
        s.push_str(&format!(
            "  call void @sal_attention_f32(ptr %{out}, ptr {q}, ptr {k}, ptr {v}, i64 {seq}, i64 {heads}, i64 {kv}, i64 {hd}, i64 {causal})\n"
        ));
        if let Some(d) = dest {
            ptrs.insert(d.to_string(), out.clone());
            s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
        }
        let _ = elems;
    } else if func == "sal_qmatmul_f32" && args.len() >= 7 {
        let a_ptr = ptrs.get(&args[0]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let w_ptr = ptrs.get(&args[1]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let sc_ptr = ptrs.get(&args[2]).map(|p| format!("%{p}")).unwrap_or_else(|| "null".into());
        let group = i64_operand(&args[3], consts);
        let m = i64_operand(&args[4], consts);
        let k = i64_operand(&args[5], consts);
        let n = i64_operand(&args[6], consts);
        *uid += 1;
        let out = format!("qmm_{uid}");
        s.push_str(&format!(
            "  %{out}_elems = mul i64 {m}, {n}\n  %{out}_bytes = mul i64 %{out}_elems, 4\n"
        ));
        let place_i = place_of_arg(ptrs, &info.buf_place, &args[0]);
        info.buf_place.insert(out.clone(), place_i);
        s.push_str(&tensor_malloc(opts, &out, &format!("%{out}_bytes"), place_i));
        owned.push(out.clone());
        s.push_str(&format!(
            "  call void @sal_qmatmul_f32(ptr {a_ptr}, ptr {w_ptr}, ptr {sc_ptr}, ptr %{out}, i64 {m}, i64 {k}, i64 {n}, i64 {group})\n"
        ));
        if let Some(d) = dest {
            ptrs.insert(d.to_string(), out.clone());
            s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
        }
    } else if func == "sal_tensor_elems" && !args.is_empty() {
        // Elements of a buffer whose `?` axis only the runtime knows: its recorded
        // size over the bytes of one element (0 when the runtime does not know it).
        if let Some(d) = dest {
            let eb = args.get(1).map(|a| i64_operand(a, consts)).unwrap_or_else(|| "4".into());
            match ptrs.get(&args[0]) {
                Some(p) => {
                    s.push_str(&format!("  %{d}_sz = call i64 @sal_place_size(ptr %{p})\n"));
                    s.push_str(&format!("  %{d}_q = sdiv i64 %{d}_sz, {eb}\n"));
                    s.push_str(&format!("  %{d}_ok = icmp sgt i64 %{d}_sz, 0\n"));
                    s.push_str(&format!("  %{d} = select i1 %{d}_ok, i64 %{d}_q, i64 0\n"));
                }
                None => s.push_str(&format!("  %{d} = add i64 0, 0\n")),
            }
        }
    } else if func == "sal_argmax" && args.len() >= 3 {
        if let (Some(d), Some(p)) = (dest, ptrs.get(&args[0]).cloned()) {
            let shape = axis_operands(&args[1..], uid, &p, s);
            s.push_str(&format!("  %{d} = call i64 (ptr, i64, i64, i64, ...) @sal_argmax_dims_f32(ptr %{p}, {shape})\n"));
        }
    } else if func == "sal_place_launches" {
        let pl = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
        if let Some(d) = dest {
            s.push_str(&format!(
                "  %{d} = call i64 @sal_place_launches(i64 {pl})\n"
            ));
        } else {
            s.push_str(&format!("  call i64 @sal_place_launches(i64 {pl})\n"));
        }
    } else if func == "sal_index" {
        // `index(collection, i)` — IR has no List lengths yet; with
        // `--instrument` probe a small constant bound before the stub access.
        let idx = args.get(1).map(String::as_str).unwrap_or("0");
        let idx_op = if idx.chars().all(|c| c.is_ascii_digit()) {
            idx.to_string()
        } else if let Some(v) = consts.get(idx) {
            format!("{v}")
        } else {
            format!("%{idx}")
        };
        if opts.instrument {
            s.push_str(&format!(
                "  call void @sal_instrument_check_index(i64 {idx_op}, i64 1, ptr @.site.index)\n"
            ));
        }
        if let Some(d) = dest {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
        }
    } else if let (true, Some(p)) = (func == "sal_tensor_free", args.first().and_then(|a| ptrs.get(a)).cloned()) {
        // The IR releases a buffer this fn tracks (`xg = to gpu x` at scope end): it
        // leaves `owned`, as with `Drop`, so the exit does not free it again.
        emit_free(opts, &p, s);
        owned.retain(|x| x != &p);
        if let Some(d) = dest {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
        }
    } else {
        return false;
    }
    true
}

/// The places and `?` axes of the tensor parameters of `f`, read from the buffers it is handed.
fn emit_tensor_params(
    f: &IrFunction,
    opts: &LlvmOptions,
    is_user: bool,
    ptrs: &HashMap<String, String>,
    info: &mut BufInfo,
    consts: &HashMap<String, i64>,
    s: &mut String,
) {
    // A body generic over `on p` runs where its arguments are: each place parameter is read
    // from the buffer of the first tensor argument on it, and every tensor argument records its
    // place, so a result goes where its input lives.
    GENERIC_PLACES.with(|g| g.borrow_mut().clear());
    let tensor_params: Vec<crate::scalarize::TensorParamSig> = opts
        .fn_sigs
        .get(&f.name)
        .map(|g| g.tensor_params.iter().flatten().cloned().collect())
        .unwrap_or_default();
    if is_user {
        for tp in &tensor_params {
            let Some(ptr) = ptrs.get(&tp.name).cloned() else {
                continue;
            };
            let pl = match tp.generic_place.then_some(&tp.place) {
                Some(name) => {
                    let known = GENERIC_PLACES.with(|g| g.borrow().get(name).copied());
                    let i = known.unwrap_or_else(|| {
                        GENERIC_PLACES.with(|g| {
                            let mut g = g.borrow_mut();
                            let i = g.len() as u8;
                            g.insert(name.clone(), i);
                            i
                        })
                    });
                    if known.is_none() {
                        s.push_str(&format!(
                            "  %place_g{i} = call i32 @sal_place_of(ptr %{ptr})\n"
                        ));
                        s.push_str(&format!(
                            "  %place_g{i}_64 = sext i32 %place_g{i} to i64\n"
                        ));
                    }
                    Pl::Dyn(i)
                }
                None => place_to_i32(&tp.place),
            };
            info.buf_place.insert(ptr, pl);
            if let Some(n) = tp.dims.iter().copied().product::<Option<u64>>().filter(|n| *n > 0) {
                info.ssa_elems.insert(tp.name.clone(), n);
            }
        }
    }
    // Dim params are names (`x_d0`), not ConstInt temps. The fused stub aliases
    // them to %m/%k/%n; the host body still has to define the SSA before use. A `?` axis of a
    // tensor parameter is the length of the buffer it was handed over the other axes.
    for dp in &f.dim_params {
        if consts.contains_key(dp) {
            continue;
        }
        // (buffer, bytes of one row, elements of one row, parameter) of a parameter with one `?`.
        let from_buf = dp.rsplit_once("_d").and_then(|(name, axis)| {
            let axis: usize = axis.parse().ok()?;
            let tp = tensor_params.iter().find(|t| t.name == name)?;
            if tp.dims.iter().filter(|d| d.is_none()).count() != 1 || tp.dims.get(axis)?.is_some() {
                return None;
            }
            let per_row: u64 = tp.dims.iter().flatten().product();
            Some((ptrs.get(name)?.clone(), (per_row * tp.elem_bytes).max(1), per_row, name))
        });
        match from_buf {
            Some((ptr, row_bytes, per_row, name)) if is_user => {
                s.push_str(&format!("  %{dp}_sz = call i64 @sal_place_size(ptr %{ptr})\n"));
                s.push_str(&format!("  %{dp}_q = sdiv i64 %{dp}_sz, {row_bytes}\n"));
                s.push_str(&format!("  %{dp}_ok = icmp sgt i64 %{dp}_sz, 0\n"));
                s.push_str(&format!("  %{dp} = select i1 %{dp}_ok, i64 %{dp}_q, i64 0\n"));
                // The parameter's element count, for an elementwise op on it.
                s.push_str(&format!("  %{dp}_n = mul i64 %{dp}, {per_row}\n"));
                info.ssa_rt_elems.insert(name.to_string(), format!("%{dp}_n"));
            }
            _ => s.push_str(&format!("  %{dp} = add i64 0, 0\n")),
        }
    }
}

fn emit_host_tensor_fn(
    f: &IrFunction,
    opts: &LlvmOptions,
    tensors: &HashMap<String, HostTensor>,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    entry: HostFnEntry,
    s: &mut String,
) {
    match entry {
        HostFnEntry::Main => {
            emit_main_header(opts, s);
            s.push_str("sal.entry:\n");
            s.push_str("  call void @sal_runtime_init(i64 %argc, ptr %argv)\n");
            if opts.instrument {
                s.push_str("  call void @sal_instrument_init()\n");
            }
        }
        HostFnEntry::User => {
            let params: Vec<String> = f
                .params
                .iter()
                .map(|p| param_decl(p))
                .collect();
            s.push_str(&format!(
                "define i64 @{}({}) {{\n",
                llsym(&f.name),
                params.join(", ")
            ));
            s.push_str("sal.entry:\n");
        }
    }

    // Materialise host tensors referenced by this function's matmul/load.
    let mut ptrs: HashMap<String, String> = HashMap::new();
    let mut buf_bytes: HashMap<String, u64> = HashMap::new();
    let mut info = BufInfo::default();
    let mut owned: Vec<String> = Vec::new();
    let mut uid = 0u32;
    let mut consts_seed = const_int_map(f);
    if matches!(entry, HostFnEntry::User) {
        seed_tensor_ptrs_for_fn(
            f,
            tensors,
            s,
            &mut ptrs,
            &mut uid,
            &mut consts_seed,
        );
    }

    let mut tensor_drops: HashSet<String> = HashSet::new();
    collect_tensor_frees(&f.instructions, &mut tensor_drops);
    let tensor_names = tensor_value_names(f, opts);
    let mut needed: Vec<String> = Vec::new();
    for inst in &f.instructions {
        match inst {
            IrInst::Call { func, args, .. }
                if matches!(
                    func.as_str(),
                    "sal_transpose_f32" | "sal_transpose_dims_f32" | "sal_silu" | "sal_softmax" | "sal_softmax_axis_f32" | "sal_softmax_f32" | "sal_silu_f32" | "sal_transpose" | "sal_reshape" | "sal_rope"
                        | "sal_argmax" | "sal_relu" | "sal_rms_norm" | "sal_reduce" | "sal_tensor_elems"
                ) =>
            {
                let operands = if func == "sal_rms_norm" { 2 } else { 1 };
                for a in args.iter().take(operands) {
                    if !needed.contains(a) {
                        needed.push(a.clone());
                    }
                }
            }
            IrInst::Call { func, args, .. }
                if func == "sal_matmul_f32" || func == "sal_matmul" =>
            {
                for a in args.iter().take(2) {
                    if !needed.contains(a) {
                        needed.push(a.clone());
                    }
                }
            }
            IrInst::PlaceCopy { from, .. } => {
                if !needed.contains(from) {
                    needed.push(from.clone());
                }
            }
            IrInst::TensorBroadcast { left, right, .. } => {
                for a in [left, right] {
                    if !needed.contains(a) {
                        needed.push(a.clone());
                    }
                }
            }
            IrInst::TensorBin { left, right, right_scalar, .. } => {
                let mut ops = vec![left];
                if !*right_scalar {
                    ops.push(right);
                }
                for a in ops {
                    if !needed.contains(a) {
                        needed.push(a.clone());
                    }
                }
            }
            IrInst::TensorUnary { input, .. } => {
                if !needed.contains(input) {
                    needed.push(input.clone());
                }
            }
            IrInst::TensorRebind { src, .. } => {
                if !needed.contains(src) {
                    needed.push(src.clone());
                }
            }
            IrInst::Call { func, args, .. } if func == "sal_tensor_free" => {
                for a in args {
                    if !needed.contains(a) {
                        needed.push(a.clone());
                    }
                }
            }
            _ => {}
        }
    }
    let owner = match &entry {
        HostFnEntry::Main => "main",
        HostFnEntry::User => f.name.as_str(),
    };
    for (name, t) in tensors {
        if t.data.is_empty() && t.owner_fn == owner && !needed.contains(name) {
            needed.push(name.clone());
        }
    }
    for name in &needed {
        if ptrs.contains_key(name) {
            continue;
        }
        // A literal is allocated where the IR has it (`sal_tensor_lit`).
        if let Some(t) = tensors.get(name).filter(|t| t.data.is_empty() && !tensor_names_literal(f, name)) {
            if t.owner_fn != owner {
                continue;
            }
            uid += 1;
            let nbytes = t.rows.saturating_mul(t.cols).saturating_mul(4);
            let ptr = format!("buf_{uid}");
            emit_alloc(opts, &ptr, nbytes, "alloc", s);
            ptrs.insert(name.clone(), ptr.clone());
            buf_bytes.insert(name.clone(), nbytes);
            if !tensor_drops.contains(name) {
                owned.push(ptr);
            }
        }
    }

    let mut ret = "0".to_string();
    // Buffer handed back to the caller: it must outlive this function.
    let mut returned: Option<String> = None;
    let host_i64: HashSet<String> = f
        .host_literals
        .iter()
        .map(|l| l.ir_name.clone())
        .collect();
    let consts = const_int_map(f);
    let floats = const_float_map(f);
    emit_tensor_params(f, opts, matches!(entry, HostFnEntry::User), &ptrs, &mut info, &consts, s);

    for inst in &f.instructions {
        match inst {
            IrInst::ConstInt { dest, value } => {
                if host_i64.contains(dest) {
                    continue;
                }
                s.push_str(&format!("  %{dest} = add i64 0, {value}\n"));
            }
            IrInst::ConstFloat { dest, value } => {
                s.push_str(&format!("  ; float const %{dest} = {value}\n"));
                s.push_str(&format!("  %{dest} = add i64 0, {}\n", (*value).to_bits() as i64));
            }
            IrInst::ConstSymbol { dest, name } => emit_ir_const_symbol(s, dest, name),
            IrInst::ConstString { dest, value } => {
                if let Some(g) = str_globals.get(value) {
                    emit_ir_const_string(s, dest, g);
                } else {
                    s.push_str(&format!("  %{dest} = ptrtoint ptr @.site.alloc to i64\n"));
                }
            }
            IrInst::Binary {
                dest,
                op,
                left,
                right,
            } => {
                let l = i64_operand(left, &consts);
                let r = i64_operand(right, &consts);
                match op.as_str() {
                    "add" => s.push_str(&format!("  %{dest} = add i64 {l}, {r}\n")),
                    "sub" => s.push_str(&format!("  %{dest} = sub i64 {l}, {r}\n")),
                    "mul" => s.push_str(&format!("  %{dest} = mul i64 {l}, {r}\n")),
                    "div" => s.push_str(&format!("  %{dest} = sdiv i64 {l}, {r}\n")),
                    "mod" => s.push_str(&format!("  %{dest} = srem i64 {l}, {r}\n")),
                    "band" => s.push_str(&format!("  %{dest} = and i64 {l}, {r}\n")),
                    "bxor" => s.push_str(&format!("  %{dest} = xor i64 {l}, {r}\n")),
                    "bor" => s.push_str(&format!("  %{dest} = or i64 {l}, {r}\n")),
                    "shl" => s.push_str(&format!("  %{dest} = shl i64 {l}, {r}\n")),
                    "shr" => s.push_str(&format!("  %{dest} = ashr i64 {l}, {r}\n")),
                    "eq" => {
                        s.push_str(&format!("  %{dest}_c = icmp eq i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "ne" => {
                        s.push_str(&format!("  %{dest}_c = icmp ne i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "lt" => {
                        s.push_str(&format!("  %{dest}_c = icmp slt i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "le" => {
                        s.push_str(&format!("  %{dest}_c = icmp sle i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "gt" => {
                        s.push_str(&format!("  %{dest}_c = icmp sgt i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "ge" => {
                        s.push_str(&format!("  %{dest}_c = icmp sge i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "fadd" | "fsub" | "fmul" | "fdiv" | "feq" | "fne" | "flt" | "fle" | "fgt" | "fge"
                    | "fneg" => s.push_str(&float_op_text(dest, op, &l, &r)),
                    "neg" => s.push_str(&format!("  %{dest} = sub i64 0, {l}\n")),
                    "not" => s.push_str(&format!("  %{dest} = call i64 @sal_not(i64 {l})\n")),
                    _ => s.push_str(&format!("  %{dest} = add i64 {l}, 0\n")),
                }
            }
            IrInst::TensorBroadcast { .. } => {
                emit_one_tensor_broadcast(
                    opts, s, &mut uid, &mut ptrs, &mut buf_bytes, &mut owned, &mut info, inst,
                );
            }
            IrInst::TensorBin {
                dest,
                op,
                elem,
                place,
                left,
                right,
                len,
                right_scalar,
            } => {
                emit_one_tensor_bin(
                    opts,
                    s,
                    &mut uid,
                    &mut ptrs,
                    &mut buf_bytes,
                    &mut owned,
                    &consts,
                    &floats,
                    dest,
                    op,
                    place,
                    left,
                    right,
                    len,
                    *right_scalar,
                    *elem,
                );
                if let Some(n) = consts.get(len.as_str()).filter(|n| **n > 0) {
                    info.ssa_elems.insert(dest.clone(), *n as u64);
                }
            }
            IrInst::TensorUnary {
                dest,
                op,
                elem,
                place,
                input,
                len,
            } => {
                emit_one_tensor_unary(
                    opts,
                    s,
                    &mut uid,
                    &mut ptrs,
                    &mut buf_bytes,
                    &mut owned,
                    &consts,
                    dest,
                    op,
                    place,
                    input,
                    len,
                    *elem,
                );
                if let Some(n) = consts.get(len.as_str()).filter(|n| **n > 0) {
                    info.ssa_elems.insert(dest.clone(), *n as u64);
                }
            }
            IrInst::Return { value } => {
                returned = ptrs.get(value.as_str()).cloned();
                if value.starts_with('t') {
                    ret = format!("%{value}");
                } else {
                    ret = value.clone();
                }
            }
            IrInst::Call {
                dest,
                func,
                args,
            } => {
                if func == "sal_print" && args.len() == 1 {
                    let a = &args[0];
                    let arg = if a.starts_with('t') || a.chars().all(|c| c.is_ascii_digit()) {
                        if a.chars().all(|c| c.is_ascii_digit()) {
                            a.clone()
                        } else {
                            format!("%{a}")
                        }
                    } else {
                        format!("%{a}")
                    };
                    s.push_str(&format!("  call i64 @sal_print_i64(i64 {arg})\n"));
                } else if {
                    let mut te = TensorEmitCtx {
                        f,
                        opts,
                        tensors,
                        ptrs: &mut ptrs,
                        buf_bytes: &mut buf_bytes,
                        owned: &mut owned,
                        consts: &consts,
                        floats: &floats,
                        uid: &mut uid,
                        info: &mut info,
                        regions: true,
                        ir_freed: &tensor_drops,
                        tensor_names: &tensor_names,
                    };
                    emit_tensor_call(&mut te, func, args, dest.as_deref(), str_globals, s)
                } {
                } else {
                    release_moved_tensor_args(func, args, &opts.fn_sigs, &ptrs, &mut owned);
                    let mut tmp = uid;
                    emit_runtime_or_user_call(
                        dest.as_deref(),
                        func,
                        args,
                        &consts,
                        str_globals,
                        user_fns,
                        s,
                        &mut tmp,
                        false,
                        Some(&mut ptrs),
                        Some(&mut uid),
                    );
                    // Both counters name values (`pret_N`): neither goes back.
                    uid = uid.max(tmp);
                    let returns_one = opts.fn_sigs.get(func).is_some_and(|g| g.ret_tensor);
                    if let (true, Some(d)) = (returns_one, dest) {
                        if let (false, Some(p)) = (tensor_drops.contains(d), ptrs.get(d)) {
                            owned.push(p.clone());
                        }
                    }
                }
            }
            IrInst::TensorRebind { dest, src } => {
                if let Some(p) = ptrs.get(src).cloned() {
                    ptrs.insert(dest.clone(), p.clone());
                    if let Some(n) = info.ssa_elems.get(src).copied() {
                        info.ssa_elems.insert(dest.clone(), n);
                    }
                    s.push_str(&format!("  %{dest} = ptrtoint ptr %{p} to i64\n"));
                } else {
                    s.push_str(&format!("  %{dest} = add i64 0, 0\n"));
                }
            }
            IrInst::Drop { name } => {
                if let Some(p) = ptrs.get(name) {
                    emit_free(opts, p, s);
                    owned.retain(|x| x != p);
                }
            }
            IrInst::PlaceCopy {
                dest,
                from,
                to_place,
            } => {
                let place_i = place_to_i32(to_place);
                let nbytes = tensors
                    .get(from)
                    .map(|t| t.rows.saturating_mul(t.cols).saturating_mul(4))
                    .or_else(|| {
                        tensors
                            .get(dest)
                            .map(|t| t.rows.saturating_mul(t.cols).saturating_mul(4))
                    })
                    .or_else(|| buf_bytes.get(from).copied())
                    .unwrap_or(0);
                if let Some(p) = ptrs.get(from).cloned() {
                    if nbytes > 0 {
                        uid += 1;
                        let dst = format!("pcopy_{uid}");
                        s.push_str(&format!(
                            "  %{dst} = call ptr @sal_place_copy(ptr %{p}, i64 {nbytes}, i32 {place_i})\n"
                        ));
                        if opts.instrument {
                            s.push_str(&format!(
                                "  call void @sal_instrument_alloc(ptr %{dst}, i64 {nbytes}, i32 {place_i}, ptr @.site.access)\n"
                            ));
                            s.push_str(&format!(
                                "  call void @sal_instrument_check_ptr(ptr %{dst}, i64 {nbytes}, i32 {place_i}, ptr @.site.access)\n"
                            ));
                        }
                        s.push_str(&format!(
                            "  ; place_copy {from} -> {dest} on {to_place} ({nbytes} bytes)\n"
                        ));
                        s.push_str(&format!("  %{dest} = ptrtoint ptr %{dst} to i64\n"));
                        ptrs.insert(dest.clone(), dst.clone());
                        buf_bytes.insert(dest.clone(), nbytes);
                        info.buf_place.insert(dst.clone(), place_i);
                        owned.push(dst);
                    } else {
                        uid += 1;
                        let dst = format!("pmove_{uid}");
                        s.push_str(&format!(
                            "  ; place_copy {from} -> {dest} on {to_place} (size known at run time)\n"
                        ));
                        emit_place_move(opts, &p, &dst, place_i, s);
                        s.push_str(&format!("  %{dest} = ptrtoint ptr %{dst} to i64\n"));
                        take_moved_tensor(&mut ptrs, &mut owned, &p, dest, &dst);
                        info.buf_place.insert(dst, place_i);
                    }
                } else {
                    s.push_str(&format!(
                        "  ; place_copy {from} -> {dest} on {to_place} (no src ptr)\n"
                    ));
                }
            }
            IrInst::If { .. } => {
                // Matmul/load main path does not lower structured if.
            }
            IrInst::While { .. } => {}
            IrInst::KernelGrid {
                place,
                index_names,
                bounds,
                body,
                tail,
                dest,
            } => {
                let place_i = place_to_i32(place);
                if !place_i.is_cpu() {
                    s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
                }
                let kconsts = consts.clone();
                emit_kernel_grid_body(
                    s,
                    &mut uid,
                    index_names,
                    bounds,
                    body,
                    tail,
                    dest,
                    &kconsts,
                    str_globals,
                );
            }
            IrInst::CallSret { dests, func, args } => {
                emit_call_sret(dests, func, args, &consts, s);
            }
            IrInst::SretStore { values } => emit_sret_store(values, &consts, s),
            IrInst::AnyBox {
                dest,
                vtable,
                payload,
                drop_slot,
            } => {
                let vt = format!("@{vtable}");
                let pl = i64_operand(payload, &consts);
                s.push_str(&format!(
                    "  %{dest} = call i64 @sal_any_box(i64 ptrtoint (ptr {vt} to i64), i64 {drop_slot}, i64 {pl})\n"
                ));
            }
            IrInst::AnyCall {
                dest,
                receiver,
                slot,
                args,
            } => {
                let recv = i64_operand(receiver, &consts);
                let n = args.len();
                let mut call_args = vec![recv, slot.to_string(), n.to_string()];
                for i in 0..4 {
                    let a = args
                        .get(i)
                        .map(|x| i64_operand(x, &consts))
                        .unwrap_or_else(|| "0".into());
                    call_args.push(a);
                }
                if let Some(d) = dest {
                    s.push_str(&format!(
                        "  %{d} = call i64 @sal_any_call(i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {})\n",
                        call_args[0], call_args[1], call_args[2], call_args[3], call_args[4], call_args[5], call_args[6]
                    ));
                } else {
                    s.push_str(&format!(
                        "  call i64 @sal_any_call(i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {})\n",
                        call_args[0], call_args[1], call_args[2], call_args[3], call_args[4], call_args[5], call_args[6]
                    ));
                }
            }
            IrInst::Aggregate { .. }
            | IrInst::Extract { .. }
            | IrInst::EnumMake { .. }
            | IrInst::EnumTag { .. }
            | IrInst::EnumField { .. }
            | IrInst::Switch { .. } => {}
        }
    }

    // A fused region dies with the fn: a result allocated in it is copied to the place heap
    // before the region ends.
    if matches!(entry, HostFnEntry::User) && !info.region_open.is_empty() {
        if let Some(p) = returned.as_deref() {
            s.push_str(&format!("  %ret_esc = call ptr @sal_region_escape(ptr %{p})\n"));
            s.push_str("  %ret_esc_i = ptrtoint ptr %ret_esc to i64\n");
            ret = "%ret_esc_i".into();
        }
    }

    // The buffers the compiler allocated for this fn (temporaries of `t + t`, a matmul's
    // output) are released here, with or without `--instrument`: the instrumented binary
    // frees what the real one frees, so a LEAK is one the real binary has too.
    for p in &owned {
        if returned.as_deref() == Some(p.as_str()) {
            continue;
        }
        emit_free(opts, p, s);
    }

    for pl in info.region_open.keys() {
        s.push_str(&format!("  call void @sal_region_end(i64 {})\n", pl.i64()));
    }

    // Only the end of the program checks for leaks: a user fn returns with the caller's blocks
    // still live.
    if opts.instrument && matches!(entry, HostFnEntry::Main) {
        s.push_str("  call void @sal_instrument_shutdown()\n");
    }
    s.push_str(&format!("  ret i64 {ret}\n"));
    s.push_str("}\n");
}

/// `to place x` whose size the compiler does not know (a `load`, a tensor a fn returns): the
/// runtime moves the block onto `place_i` by the size its heap recorded, and frees `src`.
fn emit_place_move(opts: &LlvmOptions, src: &str, dst: &str, place_i: Pl, s: &mut String) {
    s.push_str(&format!(
        "  %{dst} = call ptr @sal_place_move(ptr %{src}, i32 {place_i})\n"
    ));
    if opts.instrument {
        s.push_str(&format!(
            "  call void @sal_instrument_check_ptr(ptr %{dst}, i64 0, i32 {place_i}, ptr @.site.access)\n"
        ));
    }
}

/// `to` moves its operand (an owned value: `to` of a borrow is `E_TYPE`), so after
/// `sal_place_move` the new block belongs to `dest` alone: no name keeps the old pointer (a
/// later `Drop` of the source would free it twice), and the fn frees the new one at exit unless
/// the IR releases it first.
fn take_moved_tensor(
    ptrs: &mut HashMap<String, String>,
    owned: &mut Vec<String>,
    src: &str,
    dest: &str,
    dst: &str,
) {
    ptrs.retain(|_, p| p != src);
    ptrs.insert(dest.to_string(), dst.to_string());
    owned.retain(|p| p != src);
    owned.push(dst.to_string());
}

/// A tensor passed by value to a user fn moves into it (SPEC «Memoria»): the callee releases
/// it, so this fn no longer frees that buffer at exit. The same goes for the glue that drops it
/// and for a runtime function that keeps it (`sal_list_push`).
fn release_moved_tensor_args(
    func: &str,
    args: &[String],
    sigs: &HashMap<String, crate::scalarize::FnSig>,
    ptrs: &HashMap<String, String>,
    owned: &mut Vec<String>,
) {
    let kept = func.starts_with("drop.") || (func.starts_with("sal_") && !lends_tensors(func));
    let by_value = sigs.get(func).map(|sig| sig.tensor_by_value.as_slice()).unwrap_or(&[]);
    for (i, a) in args.iter().enumerate() {
        if kept || by_value.get(i) == Some(&true) {
            if let Some(p) = ptrs.get(a) {
                owned.retain(|x| x != p);
            }
        }
    }
}

/// The buffer `p` behind IR value `arg` is this fn's to release: one it allocated (`owned`), a
/// tensor parameter taken by value, or a tensor a user fn handed back (`pret_`). A `&T`
/// parameter's buffer stays the caller's.
fn fn_owns_buffer(
    f: &IrFunction,
    sigs: &HashMap<String, crate::scalarize::FnSig>,
    ptrs: &HashMap<String, String>,
    owned: &[String],
    arg: &str,
    p: &str,
) -> bool {
    if owned.iter().any(|x| x == p) || p.starts_with("pret_") {
        return true;
    }
    let by_value = sigs.get(&f.name).map(|g| g.tensor_by_value.as_slice()).unwrap_or(&[]);
    f.params
        .iter()
        .enumerate()
        .any(|(i, name)| by_value.get(i) == Some(&true) && (name == arg || ptrs.get(name).is_some_and(|x| x == p)))
}

/// The place of the buffer behind IR value `arg` (cpu when this fn did not place it).
fn place_of_arg(ptrs: &HashMap<String, String>, buf_place: &HashMap<String, Pl>, arg: &str) -> Pl {
    ptrs.get(arg).and_then(|p| buf_place.get(p)).copied().unwrap_or(Pl::C(0))
}

/// The place operand of a buffer: a constant (0 cpu, 1 gpu, 2 tpu) or, in a body generic over
/// `on p`, the place its argument was found on at entry (`%place_g{i}`, from `sal_place_of`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Pl {
    C(i32),
    Dyn(u8),
}

impl std::fmt::Display for Pl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pl::C(n) => write!(f, "{n}"),
            Pl::Dyn(i) => write!(f, "%place_g{i}"),
        }
    }
}

impl Pl {
    /// The same place as an `i64` operand (`sal_region_begin` / `sal_region_end`).
    fn i64(self) -> String {
        match self {
            Pl::C(n) => n.to_string(),
            Pl::Dyn(i) => format!("%place_g{i}_64"),
        }
    }

    fn is_cpu(self) -> bool {
        self == Pl::C(0)
    }
}

fn place_to_i32(place: &str) -> Pl {
    match place {
        "gpu" => Pl::C(1),
        "tpu" => Pl::C(2),
        "cpu" => Pl::C(0),
        other => GENERIC_PLACES
            .with(|g| g.borrow().get(other).copied())
            .map_or(Pl::C(0), Pl::Dyn),
    }
}

fn emit_instrument_matmul_ptrs(
    a_ptr: &str,
    b_ptr: &str,
    m: &DimOperand,
    k: &DimOperand,
    n: &DimOperand,
    place_i: Pl,
    s: &mut String,
) {
    match (m, k) {
        (DimOperand::Imm(mv), DimOperand::Imm(kv)) if a_ptr != "null" => {
            let ab = mv.saturating_mul(*kv).saturating_mul(4);
            s.push_str(&format!(
                "  call void @sal_instrument_check_ptr(ptr %{a_ptr}, i64 {ab}, i32 {place_i}, ptr @.site.access)\n"
            ));
        }
        _ => {}
    }
    match (k, n) {
        (DimOperand::Imm(kv), DimOperand::Imm(nv)) if b_ptr != "null" => {
            let bb = kv.saturating_mul(*nv).saturating_mul(4);
            s.push_str(&format!(
                "  call void @sal_instrument_check_ptr(ptr %{b_ptr}, i64 {bb}, i32 {place_i}, ptr @.site.access)\n"
            ));
        }
        _ => {}
    }
}

fn emit_alloc(opts: &LlvmOptions, ptr: &str, nbytes: u64, site: &str, s: &mut String) {
    emit_alloc_place(opts, ptr, nbytes, Pl::C(0), site, s);
}

fn emit_alloc_place(
    opts: &LlvmOptions,
    ptr: &str,
    nbytes: u64,
    place_i: Pl,
    site: &str,
    s: &mut String,
) {
    let site_g = match site {
        "matmul" => "@.site.matmul",
        "load" => "@.site.load",
        _ => "@.site.alloc",
    };
    if opts.instrument {
        s.push_str(&format!(
            "  %{ptr} = call ptr @sal_instrument_malloc(i64 {nbytes}, i32 {place_i}, ptr {site_g})\n"
        ));
    } else {
        s.push_str(&format!(
            "  %{ptr} = call ptr @sal_place_malloc(i64 {nbytes}, i32 {place_i})\n"
        ));
    }
}

/// A buffer of `len_op` floats: `len` when the compiler knows it, else an operand read at run time.
fn emit_len_alloc(
    opts: &LlvmOptions,
    out: &str,
    len: u64,
    len_op: &str,
    place_i: Pl,
    site: &str,
    s: &mut String,
) {
    if len > 0 {
        emit_alloc_place(opts, out, len.saturating_mul(4), place_i, site, s);
    } else {
        s.push_str(&format!("  %{out}_nb = mul i64 {len_op}, 4\n"));
        s.push_str(&tensor_malloc(opts, out, &format!("%{out}_nb"), place_i));
    }
}

/// The element count of `d`: a constant, or the run-time operand `len_op` when `len` is 0.
fn record_len(
    known: &mut HashMap<String, u64>,
    at_run_time: &mut HashMap<String, String>,
    d: &str,
    len: u64,
    len_op: &str,
) {
    if len > 0 {
        known.insert(d.to_string(), len);
    } else {
        at_run_time.insert(d.to_string(), len_op.to_string());
    }
}

/// A tensor buffer of `bytes` (an LLVM operand) on `place_i`: with `--instrument` it comes from
/// the instrumented allocator, so the bounds checks know the block.
fn tensor_malloc(opts: &LlvmOptions, out: &str, bytes: &str, place_i: Pl) -> String {
    if opts.instrument {
        format!("  %{out} = call ptr @sal_instrument_malloc(i64 {bytes}, i32 {place_i}, ptr @.site.alloc)\n")
    } else {
        format!("  %{out} = call ptr @sal_place_malloc(i64 {bytes}, i32 {place_i})\n")
    }
}

/// `sal_place_free` releases a buffer from either allocator: with `--instrument`, a block of
/// `sal_instrument_malloc` goes back to it (a second release is DOUBLE_FREE).
fn emit_free(_opts: &LlvmOptions, ptr: &str, s: &mut String) {
    s.push_str(&format!("  call void @sal_place_free(ptr %{ptr})\n"));
}

fn emit_load(
    dest: Option<&str>,
    args: &[String],
    opts: &LlvmOptions,
    str_globals: &HashMap<String, StrLitGlobal>,
    ptrs: &mut HashMap<String, String>,
    owned: &mut Vec<String>,
    uid: &mut u32,
    s: &mut String,
) {
    let path_arg = args.first().cloned().unwrap_or_default();
    let path_raw = path_arg.trim_matches('"').to_string();
    *uid += 1;
    let path_ptr = if let Some(g) = str_globals.get(&path_raw) {
        str_lit_ptr_temp(g, uid, s)
    } else if path_arg.starts_with('"') {
        "@.site.load".to_string()
    } else {
        let cast = format!("load_path_{uid}");
        s.push_str(&format!(
            "  %{cast} = inttoptr i64 %{path_arg} to ptr\n"
        ));
        format!("%{cast}")
    };
    let elems = format!("load_elems_{uid}");
    s.push_str(&format!("  %{elems} = alloca i64, align 8\n"));
    s.push_str(&format!(
        "  store i64 0, ptr %{elems}\n"
    ));
    *uid += 1;
    let buf = format!("load_buf_{uid}");
    s.push_str(&format!(
        "  %{buf} = call ptr @sal_load_f32_checked(ptr {path_ptr}, ptr %{elems})\n"
    ));
    if opts.instrument {
        s.push_str(&format!(
            "  %{buf}_n = load i64, ptr %{elems}\n"
        ));
        s.push_str(&format!(
            "  %{buf}_nb = mul i64 %{buf}_n, 4\n"
        ));
        s.push_str(&format!(
            "  call void @sal_instrument_alloc(ptr %{buf}, i64 %{buf}_nb, i32 0, ptr @.site.load)\n"
        ));
        s.push_str(&format!(
            "  call void @sal_instrument_check_f32(ptr %{buf}, i64 %{buf}_n, ptr @.site.load)\n"
        ));
    }
    if let Some(d) = dest {
        ptrs.insert(d.to_string(), buf.clone());
        s.push_str(&format!("  %{d} = ptrtoint ptr %{buf} to i64\n"));
    }
    owned.push(buf);
}

fn fmt_double(v: f64) -> String {
    if v.fract() == 0.0 && v.is_finite() {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// A `float` constant in LLVM text. LLVM reads a decimal as a double and rejects it unless the
/// double is exactly a float (`0.1` is not), so anything else goes as the hex of the double the
/// f32 widens to, which is always exact.
fn fmt_float(v: f32) -> String {
    let dec = if v.fract() == 0.0 { format!("{v:.1}") } else { format!("{v}") };
    if v.is_finite() && dec.parse::<f64>().ok() == Some(f64::from(v)) {
        dec
    } else {
        format!("0x{:016X}", f64::from(v).to_bits())
    }
}

fn emit_matmul_fn(f: &IrFunction, s: &mut String) {
    // Host stub for a fused matmul region: call the runtime primitive on every place.
    // cpu/gpu/tpu share the same numeric kernel; place heaps distinguish actors.
    // Signature always exposes m,k,n; IR dim_params (e.g. x_d0 for `?`) map onto %m/%k/%n.
    let place = f
        .regions
        .iter()
        .find(|r| r.ops.iter().any(|o| matches!(o, FusedOp::Matmul { .. })))
        .map(|r| r.place.as_str())
        .unwrap_or("cpu");
    let place_i = place_to_i32(place);
    s.push_str(&format!(
        "define void @{}(ptr %a, ptr %b, ptr %out, i64 %m, i64 %k, i64 %n) {{\n",
        llsym(&f.name)
    ));
    s.push_str("sal.entry:\n");
    if !place_i.is_cpu() {
        s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
    }
    // Alias IR-named dynamic axes onto the ABI dim formals.
    for (i, dp) in f.dim_params.iter().enumerate() {
        let formal = match i {
            0 => "m",
            1 => "k",
            _ => "n",
        };
        s.push_str(&format!("  ; dim_param {dp} -> %{formal}\n"));
        s.push_str(&format!("  %{dp} = add i64 0, %{formal}\n"));
    }
    let mut emitted = false;
    let consts = const_int_map(f);
    for inst in &f.instructions {
        if let IrInst::Call { func, args, .. } = inst {
            if func == "sal_matmul_f32" || func == "sal_matmul" {
                if args.len() >= 5 {
                    let m = resolve_dim_operand(&args[2], &consts, &f.dim_params);
                    let k = resolve_dim_operand(&args[3], &consts, &f.dim_params);
                    let n = resolve_dim_operand(&args[4], &consts, &f.dim_params);
                    // Prefer ABI formals when the IR names a dim_param; ConstInt stays Imm.
                    let m_op = match &m {
                        DimOperand::Imm(v) => format!("{v}"),
                        DimOperand::Runtime(name) if f.dim_params.iter().any(|d| d == name) => {
                            format!("%{name}")
                        }
                        DimOperand::Runtime(_) => "%m".into(),
                    };
                    let k_op = match &k {
                        DimOperand::Imm(v) => format!("{v}"),
                        DimOperand::Runtime(name) if f.dim_params.iter().any(|d| d == name) => {
                            format!("%{name}")
                        }
                        DimOperand::Runtime(_) => "%k".into(),
                    };
                    let n_op = match &n {
                        DimOperand::Imm(v) => format!("{v}"),
                        DimOperand::Runtime(name) if f.dim_params.iter().any(|d| d == name) => {
                            format!("%{name}")
                        }
                        DimOperand::Runtime(_) => "%n".into(),
                    };
                    s.push_str(&format!(
                        "  call void @sal_matmul_f32(ptr %a, ptr %b, ptr %out, i64 {m_op}, i64 {k_op}, i64 {n_op})\n"
                    ));
                } else {
                    s.push_str(
                        "  call void @sal_matmul_f32(ptr %a, ptr %b, ptr %out, i64 %m, i64 %k, i64 %n)\n",
                    );
                }
                emitted = true;
            }
        }
    }
    if !emitted {
        if f.regions.iter().any(|r| {
            r.ops
                .iter()
                .any(|o| matches!(o, FusedOp::Matmul { .. }))
        }) {
            s.push_str(
                "  call void @sal_matmul_f32(ptr %a, ptr %b, ptr %out, i64 %m, i64 %k, i64 %n)\n",
            );
        }
    }
    s.push_str("  ret void\n");
    s.push_str("}\n");
}

fn emit_bytes_data_len(
    s: &mut String,
    uid: &mut u32,
    handle: &str,
    tag: &str,
) -> (String, String) {
    *uid += 1;
    let bp = format!("{tag}bp{uid}");
    s.push_str(&format!("  %{bp} = inttoptr i64 {handle} to ptr\n"));
    *uid += 1;
    let data = format!("{tag}d{uid}");
    s.push_str(&format!("  %{data} = load ptr, ptr %{bp}\n"));
    *uid += 1;
    let lenp = format!("{tag}lp{uid}");
    s.push_str(&format!("  %{lenp} = getelementptr i8, ptr %{bp}, i64 8\n"));
    *uid += 1;
    let len = format!("{tag}n{uid}");
    s.push_str(&format!("  %{len} = load i64, ptr %{lenp}\n"));
    (format!("%{data}"), format!("%{len}"))
}

fn emit_bytes_bounds_ok(s: &mut String, _uid: &mut u32, idx: &str, width: i64, len: &str) {
    s.push_str(&format!(
        "  call void @sal_bytes_check(i64 {idx}, i64 {width}, i64 {len})\n"
    ));
}

fn emit_bytes_get(
    s: &mut String,
    uid: &mut u32,
    dest: &str,
    handle: &str,
    idx: &str,
    width: i64,
    llvm_ty: &str,
) {
    let (data, len) = emit_bytes_data_len(s, uid, handle, "g");
    emit_bytes_bounds_ok(s, uid, idx, width, &len);
    *uid += 1;
    let gep = format!("bgp{uid}");
    s.push_str(&format!(
        "  %{gep} = getelementptr i8, ptr {data}, i64 {idx}\n"
    ));
    *uid += 1;
    let raw = format!("br{uid}");
    s.push_str(&format!("  %{raw} = load {llvm_ty}, ptr %{gep}\n"));
    if llvm_ty == "i64" {
        s.push_str(&format!("  %{dest} = add i64 %{raw}, 0\n"));
    } else {
        s.push_str(&format!("  %{dest} = zext {llvm_ty} %{raw} to i64\n"));
    }
}

fn emit_bytes_set(
    s: &mut String,
    uid: &mut u32,
    dest: &str,
    handle: &str,
    idx: &str,
    val: &str,
    width: i64,
    llvm_ty: &str,
) {
    let (data, len) = emit_bytes_data_len(s, uid, handle, "s");
    emit_bytes_bounds_ok(s, uid, idx, width, &len);
    *uid += 1;
    let gep = format!("sgp{uid}");
    s.push_str(&format!(
        "  %{gep} = getelementptr i8, ptr {data}, i64 {idx}\n"
    ));
    if llvm_ty == "i64" {
        s.push_str(&format!("  store i64 {val}, ptr %{gep}\n"));
    } else {
        *uid += 1;
        let narrow = format!("sn{uid}");
        s.push_str(&format!("  %{narrow} = trunc i64 {val} to {llvm_ty}\n"));
        s.push_str(&format!("  store {llvm_ty} %{narrow}, ptr %{gep}\n"));
    }
    s.push_str(&format!("  %{dest} = add i64 0, 0\n"));
}

/// `Float` scalars are f64 values carried in `i64` slots (bit patterns): an
/// operation casts to `double`, computes and casts back (comparisons give 0/1).
fn float_op_text(dest: &str, op: &str, l: &str, r: &str) -> String {
    let mut t = String::new();
    t.push_str(&format!("  %{dest}_fa = bitcast i64 {l} to double\n"));
    if op == "fneg" {
        t.push_str(&format!("  %{dest}_fr = fneg double %{dest}_fa\n"));
        t.push_str(&format!("  %{dest} = bitcast double %{dest}_fr to i64\n"));
        return t;
    }
    t.push_str(&format!("  %{dest}_fb = bitcast i64 {r} to double\n"));
    let arith = match op {
        "fadd" => Some("fadd"),
        "fsub" => Some("fsub"),
        "fmul" => Some("fmul"),
        "fdiv" => Some("fdiv"),
        _ => None,
    };
    if let Some(inst) = arith {
        t.push_str(&format!("  %{dest}_fr = {inst} double %{dest}_fa, %{dest}_fb\n"));
        t.push_str(&format!("  %{dest} = bitcast double %{dest}_fr to i64\n"));
    } else {
        let cc = match op {
            "feq" => "oeq",
            "fne" => "une",
            "flt" => "olt",
            "fle" => "ole",
            "fgt" => "ogt",
            _ => "oge",
        };
        t.push_str(&format!("  %{dest}_c = fcmp {cc} double %{dest}_fa, %{dest}_fb\n"));
        t.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
    }
    t
}

/// A multi-field struct value is an `i64` handle to `malloc`ed memory holding
/// its fields as consecutive `i64` slots (like strings and tensors, it is
/// never freed). That keeps parameters, returns and nested fields uniform.
fn emit_agg_alloc(dest: &str, ops: &[String], s: &mut String, tmp: &mut u32) {
    *tmp += 1;
    let buf = format!("agb{tmp}");
    s.push_str(&format!("  %{buf}i = call i64 @sal_struct_new(i64 {})\n", ops.len().max(1)));
    s.push_str(&format!("  %{buf} = inttoptr i64 %{buf}i to ptr\n"));
    if ops.is_empty() {
        s.push_str(&format!("  store i64 0, ptr %{buf}\n"));
    }
    for (i, op) in ops.iter().enumerate() {
        *tmp += 1;
        let slot = format!("ags{tmp}");
        s.push_str(&format!(
            "  %{slot} = getelementptr inbounds i64, ptr %{buf}, i64 {i}\n"
        ));
        s.push_str(&format!("  store i64 {op}, ptr %{slot}\n"));
    }
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{buf} to i64\n"));
}

fn emit_agg_load(dest: &str, base: &str, index: usize, s: &mut String, tmp: &mut u32) {
    *tmp += 1;
    let ptr = format!("agp{tmp}");
    let slot = format!("agl{tmp}");
    s.push_str(&format!("  %{ptr} = inttoptr i64 {base} to ptr\n"));
    s.push_str(&format!(
        "  %{slot} = getelementptr inbounds i64, ptr %{ptr}, i64 {index}\n"
    ));
    s.push_str(&format!("  %{dest} = load i64, ptr %{slot}\n"));
}

/// Inline `sal_list_get`: bounds check + load of the element at `data + i * stride`.
/// A flat struct element (stride > 1) is the address of its slots; any other element is the
/// stored value. `SalList` offsets: stride 16, data 40, count 64 (runtime `_Static_assert`).
const TBAA_ROOT: &str = "!9000";
/// Access tag of a `SalList` header field (count, data, stride, plain).
const TBAA_HDR: &str = "!9003";
/// Access tag of a list element slot (word or byte) in the list's block.
const TBAA_ELEM: &str = "!9004";

/// `xs.set(i, v)` in place when the list is `plain` (nothing to release), `i` is in bounds and
/// the element fits: a word (`stride` 1), a byte (`List[Bool]`, `stride` 0) or, for a struct
/// built in place (see `collect_fused_aggs`), its `n` slots. Anything else (owned elements,
/// a bad index, a null list) calls the runtime, which releases or panics.
/// `set` on a list of known layout (see `collect_known_lists`). A plain list only checks the
/// index (a bad one panics, so nothing returns into the caller's loop) and stores in place;
/// a list that owns its elements, or a struct value passed as a box, goes to the runtime.
#[allow(clippy::too_many_arguments)]
fn emit_known_list_set(
    k: KnownList,
    dest: Option<&str>,
    list: &str,
    idx: &str,
    val: &str,
    fused: Option<&(String, usize)>,
    s: &mut String,
    tmp: &mut u32,
    label_id: &mut u32,
    cur_block: &mut String,
) {
    *tmp += 1;
    let t = *tmp;
    s.push_str(&format!("  %lkp{t} = inttoptr i64 {list} to ptr\n"));
    let inline = k.plain
        && match (k.shape, fused) {
            (ListShape::Flat(n), Some((_, m))) => n == *m,
            (ListShape::Flat(_), None) => false,
            (_, Some(_)) => false,
            _ => true,
        };
    if !inline {
        match fused {
            Some((slots, n)) => s.push_str(&format!(
                "  call ptr @sal_list_set_flat(ptr %lkp{t}, i64 {idx}, ptr %{slots}, i64 {n})\n"
            )),
            None => s.push_str(&format!(
                "  call ptr @sal_list_set(ptr %lkp{t}, i64 {idx}, i64 {val})\n"
            )),
        }
        if let Some(d) = dest {
            s.push_str(&format!("  %{d} = add i64 {list}, 0\n"));
        }
        return;
    }
    *label_id += 1;
    let lid = *label_id;
    let (bad, ok) = (format!("lkbad.{lid}"), format!("lkok.{lid}"));
    s.push_str(&format!("  %lknz{t} = icmp ne ptr %lkp{t}, null\n"));
    s.push_str(&format!(
        "  %lkpp{t} = select i1 %lknz{t}, ptr %lkp{t}, ptr @sal_zero_page\n"
    ));
    s.push_str(&format!("  %lklnp{t} = getelementptr i8, ptr %lkpp{t}, i64 64\n"));
    s.push_str(&format!("  %lkln{t} = load i64, ptr %lklnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lkin{t} = icmp ult i64 {idx}, %lkln{t}\n"));
    s.push_str(&format!("  br i1 %lkin{t}, label %{ok}, label %{bad}\n"));
    s.push_str(&format!("{bad}:\n"));
    s.push_str("  call void @sal_panic(ptr @sal_list_set_oob)\n");
    s.push_str("  unreachable\n");
    s.push_str(&format!("{ok}:\n"));
    *cur_block = ok;
    s.push_str(&format!("  %lkdp{t} = getelementptr i8, ptr %lkpp{t}, i64 40\n"));
    s.push_str(&format!("  %lkd{t} = load ptr, ptr %lkdp{t}, !tbaa {TBAA_HDR}\n"));
    match (k.shape, fused) {
        (ListShape::Flat(n), Some((slots, _))) => {
            s.push_str(&format!("  %lkoff{t} = mul i64 {idx}, {n}\n"));
            s.push_str(&format!(
                "  %lkslot{t} = getelementptr inbounds i64, ptr %lkd{t}, i64 %lkoff{t}\n"
            ));
            for j in 0..n {
                s.push_str(&format!(
                    "  %lkfs{t}_{j} = getelementptr inbounds [{n} x i64], ptr %{slots}, i64 0, i64 {j}\n"
                ));
                s.push_str(&format!("  %lkfv{t}_{j} = load i64, ptr %lkfs{t}_{j}\n"));
                s.push_str(&format!(
                    "  %lkfd{t}_{j} = getelementptr inbounds i64, ptr %lkslot{t}, i64 {j}\n"
                ));
                s.push_str(&format!(
                    "  store i64 %lkfv{t}_{j}, ptr %lkfd{t}_{j}, !tbaa {TBAA_ELEM}\n"
                ));
            }
        }
        (ListShape::Byte, _) => {
            s.push_str(&format!(
                "  %lkslot{t} = getelementptr inbounds i8, ptr %lkd{t}, i64 {idx}\n"
            ));
            s.push_str(&format!("  %lkbv{t} = icmp ne i64 {val}, 0\n"));
            s.push_str(&format!("  %lkbz{t} = zext i1 %lkbv{t} to i8\n"));
            s.push_str(&format!("  store i8 %lkbz{t}, ptr %lkslot{t}, !tbaa {TBAA_ELEM}\n"));
        }
        _ => {
            s.push_str(&format!(
                "  %lkslot{t} = getelementptr inbounds i64, ptr %lkd{t}, i64 {idx}\n"
            ));
            s.push_str(&format!("  store i64 {val}, ptr %lkslot{t}, !tbaa {TBAA_ELEM}\n"));
        }
    }
    if let Some(d) = dest {
        s.push_str(&format!("  %{d} = add i64 {list}, 0\n"));
    }
}

fn emit_inline_list_set(
    dest: Option<&str>,
    args: &[String],
    consts: &HashMap<String, i64>,
    s: &mut String,
    tmp: &mut u32,
    label_id: &mut u32,
    cur_block: &mut String,
) {
    let list = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let idx = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let val = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let fused = args
        .get(2)
        .and_then(|v| FUSED_AGG.with(|m| m.borrow().get(v).cloned()));
    if let Some(k) = args.first().and_then(|a| known_list(a)) {
        emit_known_list_set(k, dest, &list, &idx, &val, fused.as_ref(), s, tmp, label_id, cur_block);
        return;
    }
    *tmp += 1;
    let t = *tmp;
    *label_id += 1;
    let lid = *label_id;
    let (fast, byte_chk, byte, slow, join) = (
        format!("lsf.{lid}"),
        format!("lsc.{lid}"),
        format!("lsb.{lid}"),
        format!("lss.{lid}"),
        format!("lsj.{lid}"),
    );
    s.push_str(&format!("  %lsp{t} = inttoptr i64 {list} to ptr\n"));
    s.push_str(&format!("  %lsnz{t} = icmp ne ptr %lsp{t}, null\n"));
    s.push_str(&format!(
        "  %lspp{t} = select i1 %lsnz{t}, ptr %lsp{t}, ptr @sal_zero_page\n"
    ));
    s.push_str(&format!("  %lsplp{t} = getelementptr i8, ptr %lspp{t}, i64 72\n"));
    s.push_str(&format!("  %lspl{t} = load i32, ptr %lsplp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lsstp{t} = getelementptr i8, ptr %lspp{t}, i64 16\n"));
    s.push_str(&format!("  %lsst{t} = load i32, ptr %lsstp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lslnp{t} = getelementptr i8, ptr %lspp{t}, i64 64\n"));
    s.push_str(&format!("  %lsln{t} = load i64, ptr %lslnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lsin{t} = icmp ult i64 {idx}, %lsln{t}\n"));
    s.push_str(&format!("  %lsplb{t} = icmp ne i32 %lspl{t}, 0\n"));
    s.push_str(&format!("  %lsok{t} = and i1 %lsin{t}, %lsplb{t}\n"));
    let want = fused.as_ref().map_or(1, |(_, n)| *n);
    s.push_str(&format!("  %lsw{t} = icmp eq i32 %lsst{t}, {want}\n"));
    s.push_str(&format!("  %lsgo{t} = and i1 %lsok{t}, %lsw{t}\n"));
    let miss = if fused.is_some() { &slow } else { &byte_chk };
    s.push_str(&format!("  br i1 %lsgo{t}, label %{fast}, label %{miss}\n"));
    s.push_str(&format!("{fast}:\n"));
    s.push_str(&format!("  %lsdp{t} = getelementptr i8, ptr %lspp{t}, i64 40\n"));
    s.push_str(&format!("  %lsd{t} = load ptr, ptr %lsdp{t}, !tbaa {TBAA_HDR}\n"));
    match &fused {
        Some((slots, n)) => {
            s.push_str(&format!("  %lsoff{t} = mul i64 {idx}, {n}\n"));
            s.push_str(&format!(
                "  %lsslot{t} = getelementptr inbounds i64, ptr %lsd{t}, i64 %lsoff{t}\n"
            ));
            for k in 0..*n {
                s.push_str(&format!(
                    "  %lsfs{t}_{k} = getelementptr inbounds [{n} x i64], ptr %{slots}, i64 0, i64 {k}\n"
                ));
                s.push_str(&format!("  %lsfv{t}_{k} = load i64, ptr %lsfs{t}_{k}\n"));
                s.push_str(&format!(
                    "  %lsfd{t}_{k} = getelementptr inbounds i64, ptr %lsslot{t}, i64 {k}\n"
                ));
                s.push_str(&format!(
                    "  store i64 %lsfv{t}_{k}, ptr %lsfd{t}_{k}, !tbaa {TBAA_ELEM}\n"
                ));
            }
            s.push_str(&format!("  br label %{join}\n"));
        }
        None => {
            s.push_str(&format!(
                "  %lsslot{t} = getelementptr inbounds i64, ptr %lsd{t}, i64 {idx}\n"
            ));
            s.push_str(&format!("  store i64 {val}, ptr %lsslot{t}, !tbaa {TBAA_ELEM}\n"));
            s.push_str(&format!("  br label %{join}\n"));
            // `List[Bool]`: one byte per element.
            s.push_str(&format!("{byte_chk}:\n"));
            s.push_str(&format!("  %lsby{t} = icmp eq i32 %lsst{t}, 0\n"));
            s.push_str(&format!("  %lsbgo{t} = and i1 %lsok{t}, %lsby{t}\n"));
            s.push_str(&format!("  br i1 %lsbgo{t}, label %{byte}, label %{slow}\n"));
            s.push_str(&format!("{byte}:\n"));
            s.push_str(&format!("  %lsbdp{t} = getelementptr i8, ptr %lspp{t}, i64 40\n"));
            s.push_str(&format!("  %lsbd{t} = load ptr, ptr %lsbdp{t}, !tbaa {TBAA_HDR}\n"));
            s.push_str(&format!(
                "  %lsbslot{t} = getelementptr inbounds i8, ptr %lsbd{t}, i64 {idx}\n"
            ));
            s.push_str(&format!("  %lsbv{t} = icmp ne i64 {val}, 0\n"));
            s.push_str(&format!("  %lsb8{t} = zext i1 %lsbv{t} to i8\n"));
            s.push_str(&format!("  store i8 %lsb8{t}, ptr %lsbslot{t}, !tbaa {TBAA_ELEM}\n"));
            s.push_str(&format!("  br label %{join}\n"));
        }
    }
    s.push_str(&format!("{slow}:\n"));
    match &fused {
        Some((slots, n)) => s.push_str(&format!(
            "  call ptr @sal_list_set_flat(ptr %lsp{t}, i64 {idx}, ptr %{slots}, i64 {n})\n"
        )),
        None => s.push_str(&format!(
            "  call ptr @sal_list_set(ptr %lsp{t}, i64 {idx}, i64 {val})\n"
        )),
    }
    s.push_str(&format!("  br label %{join}\n"));
    s.push_str(&format!("{join}:\n"));
    *cur_block = join;
    if let Some(d) = dest {
        s.push_str(&format!("  %{d} = add i64 {list}, 0\n"));
    }
}

/// `xs.push(v)` in place when the block has room: a word list (`stride` 1) stores at
/// `data[len]` and bumps `len` and `count`; a `List[Bool]` (stride 0) stores the byte at
/// `count` while it and the trailing byte stay inside the words in use. Anything else
/// (growth, a struct box, a null list) calls `sal_list_push`.
fn emit_inline_list_push(
    dest: Option<&str>,
    args: &[String],
    consts: &HashMap<String, i64>,
    s: &mut String,
    tmp: &mut u32,
    label_id: &mut u32,
    cur_block: &mut String,
) {
    let list = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let val = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    *tmp += 1;
    let t = *tmp;
    *label_id += 1;
    let lid = *label_id;
    let (word, byte_chk, byte, slow, join) = (
        format!("lpw.{lid}"),
        format!("lpc.{lid}"),
        format!("lpb.{lid}"),
        format!("lps.{lid}"),
        format!("lpj.{lid}"),
    );
    s.push_str(&format!("  %lpp{t} = inttoptr i64 {list} to ptr\n"));
    s.push_str(&format!("  %lpnz{t} = icmp ne ptr %lpp{t}, null\n"));
    s.push_str(&format!(
        "  %lppp{t} = select i1 %lpnz{t}, ptr %lpp{t}, ptr @sal_zero_page\n"
    ));
    s.push_str(&format!("  %lpstp{t} = getelementptr i8, ptr %lppp{t}, i64 16\n"));
    // A list created in this function has a known stride: the tests below fold away.
    match args.first().and_then(|a| known_list(a)).map(|k| k.shape) {
        Some(ListShape::Word) => s.push_str(&format!("  %lpst{t} = add i32 0, 1\n")),
        Some(ListShape::Byte) => s.push_str(&format!("  %lpst{t} = add i32 0, 0\n")),
        Some(ListShape::Flat(n)) => s.push_str(&format!("  %lpst{t} = add i32 0, {n}\n")),
        None => s.push_str(&format!(
            "  %lpst{t} = load i32, ptr %lpstp{t}, !tbaa {TBAA_HDR}\n"
        )),
    }
    s.push_str(&format!("  %lplnp{t} = getelementptr i8, ptr %lppp{t}, i64 48\n"));
    s.push_str(&format!("  %lpln{t} = load i64, ptr %lplnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lpcnp{t} = getelementptr i8, ptr %lppp{t}, i64 64\n"));
    s.push_str(&format!("  %lpcn{t} = load i64, ptr %lpcnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lpw1{t} = icmp eq i32 %lpst{t}, 1\n"));
    s.push_str(&format!("  %lpwnz{t} = and i1 %lpw1{t}, %lpnz{t}\n"));
    s.push_str(&format!("  %lpcpp{t} = getelementptr i8, ptr %lppp{t}, i64 56\n"));
    s.push_str(&format!("  %lpcp{t} = load i64, ptr %lpcpp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lproom{t} = icmp ult i64 %lpln{t}, %lpcp{t}\n"));
    s.push_str(&format!("  %lpgo{t} = and i1 %lpwnz{t}, %lproom{t}\n"));
    s.push_str(&format!("  br i1 %lpgo{t}, label %{word}, label %{byte_chk}\n"));
    s.push_str(&format!("{word}:\n"));
    s.push_str(&format!("  %lpdp{t} = getelementptr i8, ptr %lppp{t}, i64 40\n"));
    s.push_str(&format!("  %lpd{t} = load ptr, ptr %lpdp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!(
        "  %lpslot{t} = getelementptr inbounds i64, ptr %lpd{t}, i64 %lpln{t}\n"
    ));
    s.push_str(&format!("  store i64 {val}, ptr %lpslot{t}, !tbaa {TBAA_ELEM}\n"));
    s.push_str(&format!("  %lplnx{t} = add i64 %lpln{t}, 1\n"));
    s.push_str(&format!("  store i64 %lplnx{t}, ptr %lplnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  %lpcnx{t} = add i64 %lpcn{t}, 1\n"));
    s.push_str(&format!("  store i64 %lpcnx{t}, ptr %lpcnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  br label %{join}\n"));
    // `List[Bool]`: the new byte and the one after it must stay inside the `len` words.
    s.push_str(&format!("{byte_chk}:\n"));
    s.push_str(&format!("  %lpb0{t} = icmp eq i32 %lpst{t}, 0\n"));
    s.push_str(&format!("  %lpbnz{t} = and i1 %lpb0{t}, %lpnz{t}\n"));
    s.push_str(&format!("  %lpbytes{t} = shl i64 %lpln{t}, 3\n"));
    s.push_str(&format!("  %lpcny{t} = add i64 %lpcn{t}, 2\n"));
    s.push_str(&format!("  %lpbroom{t} = icmp ule i64 %lpcny{t}, %lpbytes{t}\n"));
    s.push_str(&format!("  %lpbgo{t} = and i1 %lpbnz{t}, %lpbroom{t}\n"));
    s.push_str(&format!("  br i1 %lpbgo{t}, label %{byte}, label %{slow}\n"));
    s.push_str(&format!("{byte}:\n"));
    s.push_str(&format!("  %lpbdp{t} = getelementptr i8, ptr %lppp{t}, i64 40\n"));
    s.push_str(&format!("  %lpbd{t} = load ptr, ptr %lpbdp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!(
        "  %lpbslot{t} = getelementptr inbounds i8, ptr %lpbd{t}, i64 %lpcn{t}\n"
    ));
    s.push_str(&format!("  %lpbv{t} = icmp ne i64 {val}, 0\n"));
    s.push_str(&format!("  %lpb8{t} = zext i1 %lpbv{t} to i8\n"));
    s.push_str(&format!("  store i8 %lpb8{t}, ptr %lpbslot{t}, !tbaa {TBAA_ELEM}\n"));
    s.push_str(&format!("  %lpbcx{t} = add i64 %lpcn{t}, 1\n"));
    s.push_str(&format!("  store i64 %lpbcx{t}, ptr %lpcnp{t}, !tbaa {TBAA_HDR}\n"));
    s.push_str(&format!("  br label %{join}\n"));
    s.push_str(&format!("{slow}:\n"));
    s.push_str(&format!("  call ptr @sal_list_push(ptr %lpp{t}, i64 {val})\n"));
    s.push_str(&format!("  br label %{join}\n"));
    s.push_str(&format!("{join}:\n"));
    *cur_block = join;
    if let Some(d) = dest {
        s.push_str(&format!("  %{d} = add i64 {list}, 0\n"));
    }
}

fn emit_inline_list_get(
    dest: &str,
    args: &[String],
    consts: &HashMap<String, i64>,
    s: &mut String,
    tmp: &mut u32,
    label_id: &mut u32,
    cur_block: &mut String,
) {
    let list = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let idx = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
    let p = format!("%{dest}_lp");
    s.push_str(&format!("  {p} = inttoptr i64 {list} to ptr\n"));
    *tmp += 1;
    let nz = format!("lnz{tmp}");
    s.push_str(&format!("  %{nz} = icmp ne ptr {p}, null\n"));
    *tmp += 1;
    let pp = format!("lnp{tmp}");
    s.push_str(&format!(
        "  %{pp} = select i1 %{nz}, ptr {p}, ptr @sal_zero_page\n"
    ));
    *tmp += 1;
    let lenp = format!("lnl{tmp}");
    s.push_str(&format!(
        "  %{lenp} = getelementptr i8, ptr %{pp}, i64 64\n"
    ));
    let len = format!("{dest}_len");
    s.push_str(&format!("  %{len} = load i64, ptr %{lenp}, !tbaa {TBAA_HDR}\n"));
    *tmp += 1;
    let neg = format!("lng{tmp}");
    s.push_str(&format!("  %{neg} = icmp slt i64 {idx}, 0\n"));
    *tmp += 1;
    let ge = format!("lnge{tmp}");
    s.push_str(&format!("  %{ge} = icmp sge i64 {idx}, %{len}\n"));
    *tmp += 1;
    let bad = format!("lnb{tmp}");
    s.push_str(&format!("  %{bad} = or i1 %{neg}, %{ge}\n"));
    *label_id += 1;
    let lid = *label_id;
    let bad_l = format!("lbads.{lid}");
    let ok_l = format!("lokl.{lid}");
    s.push_str(&format!("  br i1 %{bad}, label %{bad_l}, label %{ok_l}\n"));
    s.push_str(&format!("{bad_l}:\n"));
    s.push_str("  call void @sal_panic(ptr @sal_list_oob)\n");
    s.push_str("  unreachable\n");
    s.push_str(&format!("{ok_l}:\n"));
    *cur_block = ok_l;
    *tmp += 1;
    let datap = format!("lnd{tmp}");
    s.push_str(&format!(
        "  %{datap} = getelementptr i8, ptr %{pp}, i64 40\n"
    ));
    let data = format!("{dest}_data");
    s.push_str(&format!("  %{data} = load ptr, ptr %{datap}, !tbaa {TBAA_HDR}\n"));
    // A list created in this function has a known layout: no `stride` test.
    if let Some(k) = args.first().and_then(|a| known_list(a)) {
        match k.shape {
            ListShape::Word => {
                s.push_str(&format!(
                    "  %{dest}_slot = getelementptr inbounds i64, ptr %{data}, i64 {idx}\n"
                ));
                s.push_str(&format!(
                    "  %{dest} = load i64, ptr %{dest}_slot, !tbaa {TBAA_ELEM}\n"
                ));
            }
            ListShape::Byte => {
                s.push_str(&format!(
                    "  %{dest}_slot = getelementptr inbounds i8, ptr %{data}, i64 {idx}\n"
                ));
                s.push_str(&format!(
                    "  %{dest}_b = load i8, ptr %{dest}_slot, !tbaa {TBAA_ELEM}\n"
                ));
                s.push_str(&format!("  %{dest} = zext i8 %{dest}_b to i64\n"));
            }
            ListShape::Flat(n) => {
                s.push_str(&format!("  %{dest}_off = mul i64 {idx}, {n}\n"));
                s.push_str(&format!(
                    "  %{dest}_slot = getelementptr inbounds i64, ptr %{data}, i64 %{dest}_off\n"
                ));
                s.push_str(&format!("  %{dest} = ptrtoint ptr %{dest}_slot to i64\n"));
            }
        }
        return;
    }
    *tmp += 1;
    let stridep = format!("lns{tmp}");
    s.push_str(&format!(
        "  %{stridep} = getelementptr i8, ptr %{pp}, i64 16\n"
    ));
    let stride = format!("{dest}_stride");
    s.push_str(&format!("  %{stride} = load i32, ptr %{stridep}, !tbaa {TBAA_HDR}\n"));
    *tmp += 1;
    let stride64 = format!("lnsw{tmp}");
    s.push_str(&format!("  %{stride64} = zext i32 %{stride} to i64\n"));
    *tmp += 1;
    let off = format!("lnoff{tmp}");
    s.push_str(&format!("  %{off} = mul i64 {idx}, %{stride64}\n"));
    *tmp += 1;
    let slot = format!("lnslot{tmp}");
    s.push_str(&format!(
        "  %{slot} = getelementptr inbounds i64, ptr %{data}, i64 %{off}\n"
    ));
    let val = format!("{dest}_val");
    s.push_str(&format!("  %{val} = load i64, ptr %{slot}, !tbaa {TBAA_ELEM}\n"));
    // One word per element (`stride` 1) is the common case and takes no other work; a
    // `List[Bool]` (stride 0, a byte per element) and a flat struct (a pointer to its slots)
    // branch off, so a loop over a word list keeps a single, hoistable test.
    *tmp += 1;
    let is_word = format!("lnw{tmp}");
    s.push_str(&format!("  %{is_word} = icmp eq i32 %{stride}, 1\n"));
    *label_id += 1;
    let lid = *label_id;
    let other_l = format!("lgo.{lid}");
    let done_l = format!("lgd.{lid}");
    let word_from = cur_block.clone();
    s.push_str(&format!("  br i1 %{is_word}, label %{done_l}, label %{other_l}\n"));
    s.push_str(&format!("{other_l}:\n"));
    *tmp += 1;
    let bp = format!("lnbp{tmp}");
    s.push_str(&format!("  %{bp} = getelementptr inbounds i8, ptr %{data}, i64 {idx}\n"));
    *tmp += 1;
    let b8 = format!("lnbv{tmp}");
    s.push_str(&format!("  %{b8} = load i8, ptr %{bp}, !tbaa {TBAA_ELEM}\n"));
    *tmp += 1;
    let b64 = format!("lnbw{tmp}");
    s.push_str(&format!("  %{b64} = zext i8 %{b8} to i64\n"));
    *tmp += 1;
    let is_byte = format!("lnby{tmp}");
    s.push_str(&format!("  %{is_byte} = icmp eq i32 %{stride}, 0\n"));
    let slot_val = format!("{dest}_slot");
    s.push_str(&format!("  %{slot_val} = ptrtoint ptr %{slot} to i64\n"));
    *tmp += 1;
    let other = format!("lnot{tmp}");
    s.push_str(&format!(
        "  %{other} = select i1 %{is_byte}, i64 %{b64}, i64 %{slot_val}\n"
    ));
    s.push_str(&format!("  br label %{done_l}\n"));
    s.push_str(&format!("{done_l}:\n"));
    s.push_str(&format!(
        "  %{dest} = phi i64 [ %{val}, %{word_from} ], [ %{other}, %{other_l} ]\n"
    ));
    *cur_block = done_l;
}

/// Native stack storage and checked scalar accesses, with no List header or
/// runtime allocator. Only the internal straight-line array builder can
/// produce these calls at present; its operands are already evaluated.
fn emit_fixed_int_array_call(
    dest: Option<&str>, func: &str, args: &[String], consts: &HashMap<String, i64>,
    s: &mut String, tmp: &mut u32, label_id: &mut u32, cur_block: &mut String,
) {
    use crate::ir::{ARRAY_I64_INIT, ARRAY_I64_GET, ARRAY_I64_SET, ARRAY_I64_AXIS,
        ARRAY_STRING_DROP_PREFIX, ARRAY_STRING_REPLACE, ARRAY_STRING_RESERVE, ARRAY_STRING_APPEND, ARRAY_STRING_TAKE, ARRAY_STRING_AT, ARRAY_STRING_AT_MUT};
    if func == ARRAY_STRING_DROP_PREFIX {
        assert_eq!(args.len(), 3);
        assert!(dest.is_none());
        let n: u64 = args[1].parse().expect("static String array capacity");
        assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
        let base = i64_operand(&args[0], consts);
        let count = i64_operand(&args[2], consts);
        *tmp += 1;
        *label_id += 1;
        let t = *tmp;
        let id = *label_id;
        let ok = format!("sal_arr_drop_ok_{id}");
        let bad = format!("sal_arr_drop_bad_{id}");
        let head = format!("sal_arr_drop_head_{id}");
        let body = format!("sal_arr_drop_body_{id}");
        let done = format!("sal_arr_drop_done_{id}");
        // Validate the entire prefix before the first release. In
        // particular negative counts and counts > capacity trap.
        s.push_str(&format!("  %sal_arr_drop_check_{t} = icmp ule i64 {count}, {n}\n  br i1 %sal_arr_drop_check_{t}, label %{ok}, label %{bad}\n{bad}:\n"));
        s.push_str("  call void @sal_panic(ptr @sal_array_oob)\n  unreachable\n");
        s.push_str(&format!("{ok}:\n  br label %{head}\n{head}:\n"));
        s.push_str(&format!("  %sal_arr_drop_remaining_{t} = phi i64 [ {count}, %{ok} ], [ %sal_arr_drop_index_{t}, %{body} ]\n"));
        s.push_str(&format!("  %sal_arr_drop_more_{t} = icmp ne i64 %sal_arr_drop_remaining_{t}, 0\n  br i1 %sal_arr_drop_more_{t}, label %{body}, label %{done}\n{body}:\n"));
        s.push_str(&format!("  %sal_arr_drop_index_{t} = sub i64 %sal_arr_drop_remaining_{t}, 1\n"));
        s.push_str(&format!("  %sal_arr_drop_base_{t} = inttoptr i64 {base} to ptr\n"));
        s.push_str(&format!("  %sal_arr_drop_slot_{t} = getelementptr inbounds [{n} x i64], ptr %sal_arr_drop_base_{t}, i64 0, i64 %sal_arr_drop_index_{t}\n"));
        s.push_str(&format!("  %sal_arr_drop_word_{t} = load i64, ptr %sal_arr_drop_slot_{t}, align 8\n  store i64 0, ptr %sal_arr_drop_slot_{t}, align 8\n"));
        s.push_str(&format!("  %sal_arr_drop_ptr_{t} = inttoptr i64 %sal_arr_drop_word_{t} to ptr\n  call void @sal_free(ptr %sal_arr_drop_ptr_{t})\n  br label %{head}\n{done}:\n"));
        *cur_block = done;
        return;
    }
    if func == ARRAY_I64_AXIS {
        assert_eq!(args.len(), 2);
        let n: u64 = args[1].parse().expect("static Array axis length");
        assert!(n <= i64::MAX as u64);
        let index = i64_operand(&args[0], consts);
        let d = dest.expect("checked axis destination");
        *tmp += 1;
        *label_id += 1;
        let t = *tmp;
        let ok = format!("sal_arr_axis_ok_{label_id}");
        let bad = format!("sal_arr_axis_bad_{label_id}");
        s.push_str(&format!("  %sal_arr_axis_check_{t} = icmp ult i64 {index}, {n}\n  br i1 %sal_arr_axis_check_{t}, label %{ok}, label %{bad}\n{bad}:\n"));
        s.push_str("  call void @sal_panic(ptr @sal_array_oob)\n  unreachable\n");
        s.push_str(&format!("{ok}:\n  %{d} = add i64 {index}, 0\n"));
        *cur_block = ok;
        return;
    }
    if func == ARRAY_STRING_RESERVE {
        assert_eq!(args.len(), 1);
        let d = dest.expect("array storage destination");
        let n: u64 = args[0].parse().expect("static String array capacity");
        assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
        if n == 0 {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
        } else {
            s.push_str(&format!("  %{d} = ptrtoint ptr %sal_arr_storage_{d} to i64\n"));
        }
        return;
    }
    if func == ARRAY_I64_INIT {
        let d = dest.expect("array storage destination");
        let n: u64 = args.first().expect("array length").parse().expect("static array length");
        assert_eq!(u64::try_from(args.len() - 1).ok(), Some(n));
        assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
        if n == 0 {
            s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            return;
        }
        // The fixed-size slot was allocated in the entry block. Only
        // initialization executes here, on every visit to the declaration.
        let storage = format!("sal_arr_storage_{d}");
        for (i, v) in args[1..].iter().enumerate() {
            *tmp += 1;
            let value = i64_operand(v, consts);
            s.push_str(&format!("  %sal_arr_init_{tmp} = getelementptr inbounds [{n} x i64], ptr %{storage}, i64 0, i64 {i}\n"));
            s.push_str(&format!("  store i64 {value}, ptr %sal_arr_init_{tmp}, align 8\n"));
        }
        s.push_str(&format!("  %{d} = ptrtoint ptr %{storage} to i64\n"));
        return;
    }
    if matches!(func, ARRAY_STRING_TAKE | ARRAY_STRING_AT | ARRAY_STRING_AT_MUT) {
        assert_eq!(args.len(), 4);
        let d = dest.expect("String slot result");
        let n: u64 = args[1].parse().expect("static String array capacity");
        assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
        let base = i64_operand(&args[0], consts);
        let prefix = i64_operand(&args[2], consts);
        let index = i64_operand(&args[3], consts);
        *tmp += 1;
        *label_id += 1;
        let t = *tmp;
        let id = *label_id;
        let bounds = format!("sal_arr_take_bounds_{id}");
        let bad = format!("sal_arr_take_bad_{id}");
        let dead = format!("sal_arr_take_dead_{id}");
        let live = format!("sal_arr_take_live_{id}");
        s.push_str(&format!("  %sal_arr_take_prefix_{t} = icmp ule i64 {prefix}, {n}\n  %sal_arr_take_index_{t} = icmp ult i64 {index}, {prefix}\n  %sal_arr_take_check_{t} = and i1 %sal_arr_take_prefix_{t}, %sal_arr_take_index_{t}\n  br i1 %sal_arr_take_check_{t}, label %{bounds}, label %{bad}\n{bad}:\n"));
        s.push_str("  call void @sal_panic(ptr @sal_array_oob)\n  unreachable\n");
        s.push_str(&format!("{bounds}:\n  %sal_arr_take_base_{t} = inttoptr i64 {base} to ptr\n  %sal_arr_take_slot_{t} = getelementptr inbounds [{n} x i64], ptr %sal_arr_take_base_{t}, i64 0, i64 {index}\n  %sal_arr_take_word_{t} = load i64, ptr %sal_arr_take_slot_{t}, align 8\n  %sal_arr_take_nonzero_{t} = icmp ne i64 %sal_arr_take_word_{t}, 0\n  br i1 %sal_arr_take_nonzero_{t}, label %{live}, label %{dead}\n{dead}:\n"));
        s.push_str("  call void @sal_panic(ptr @sal_array_dead)\n  unreachable\n");
        s.push_str(&format!("{live}:\n"));
        if func == ARRAY_STRING_TAKE {
            s.push_str(&format!("  store i64 0, ptr %sal_arr_take_slot_{t}, align 8\n"));
        }
        // Shared String references use the same immutable String word as
        // dict_at; unlike take they leave the slot and its owner untouched.
        if func == ARRAY_STRING_AT_MUT {
            // The common cell ABI accepts an aligned address of a word.
            // No cell allocation, clearing, or ownership transfer.
            s.push_str(&format!("  %{d} = ptrtoint ptr %sal_arr_take_slot_{t} to i64\n"));
        } else {
            s.push_str(&format!("  %{d} = add i64 %sal_arr_take_word_{t}, 0\n"));
        }
        *cur_block = live;
        return;
    }
    assert!(matches!(func, ARRAY_I64_GET | ARRAY_I64_SET | ARRAY_STRING_REPLACE | ARRAY_STRING_APPEND));
    assert_eq!(args.len(), if func == ARRAY_I64_GET { 3 } else { 4 });
    let n: u64 = args[1].parse().expect("static array length");
    assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
    let base = i64_operand(&args[0], consts);
    let index = i64_operand(&args[2], consts);
    *tmp += 1;
    let t = *tmp;
    *label_id += 1;
    let id = *label_id;
    let ok = format!("sal_arr_ok_{id}");
    let bad = format!("sal_arr_bad_{id}");
    // Unsigned comparison rejects negative Int indices as well.
    s.push_str(&format!("  %sal_arr_check_{t} = icmp ult i64 {index}, {n}\n"));
    s.push_str(&format!("  br i1 %sal_arr_check_{t}, label %{ok}, label %{bad}\n{bad}:\n"));
    s.push_str("  call void @sal_panic(ptr @sal_array_oob)\n  unreachable\n");
    s.push_str(&format!("{ok}:\n"));
    *cur_block = ok;
    s.push_str(&format!("  %sal_arr_ptr_{t} = inttoptr i64 {base} to ptr\n"));
    s.push_str(&format!("  %sal_arr_slot_{t} = getelementptr inbounds [{n} x i64], ptr %sal_arr_ptr_{t}, i64 0, i64 {index}\n"));
    if func == ARRAY_I64_GET {
        let d = dest.expect("array read destination");
        s.push_str(&format!("  %{d} = load i64, ptr %sal_arr_slot_{t}, align 8\n"));
    } else {
        let value = i64_operand(&args[3], consts);
        if matches!(func, ARRAY_STRING_APPEND | ARRAY_STRING_REPLACE) {
            // Reserve zero as a tombstone. Null is not a valid new owner
            // in this experimental representation, even across FFI.
            let live = format!("sal_arr_owner_live_{id}");
            let dead = format!("sal_arr_owner_dead_{id}");
            s.push_str(&format!("  %sal_arr_owner_nonzero_{t} = icmp ne i64 {value}, 0\n  br i1 %sal_arr_owner_nonzero_{t}, label %{live}, label %{dead}\n{dead}:\n"));
            s.push_str("  call void @sal_panic(ptr @sal_array_dead)\n  unreachable\n");
            s.push_str(&format!("{live}:\n"));
            *cur_block = live;
        }
        if func == ARRAY_STRING_REPLACE {
            s.push_str(&format!("  %sal_arr_old_word_{t} = load i64, ptr %sal_arr_slot_{t}, align 8\n"));
            s.push_str(&format!("  %sal_arr_old_ptr_{t} = inttoptr i64 %sal_arr_old_word_{t} to ptr\n  call void @sal_free(ptr %sal_arr_old_ptr_{t})\n"));
        }
        s.push_str(&format!("  store i64 {value}, ptr %sal_arr_slot_{t}, align 8\n"));
        if func == ARRAY_STRING_APPEND {
            let d = dest.expect("new initialized prefix destination");
            s.push_str(&format!("  %{d} = add i64 {index}, 1\n"));
        }
    }
}

fn i64_operand(name: &str, consts: &HashMap<String, i64>) -> String {
    if let Some(v) = consts.get(name) {
        return format!("{v}");
    }
    if name.chars().all(|c| c == '-' || c.is_ascii_digit()) && !name.is_empty() {
        return name.to_string();
    }
    format!("%{name}")
}

fn emit_runtime_or_user_call(
    dest: Option<&str>,
    func: &str,
    args: &[String],
    consts: &HashMap<String, i64>,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
    tmp: &mut u32,
    tail: bool,
    ptrs: Option<&mut HashMap<String, String>>,
    ptr_uid: Option<&mut u32>,
) {
    let ptr_arg = |a: &str, s: &mut String, tmp: &mut u32| -> String {
        // Only quoted IR args name string literals; bare names are i64 temps/params.
        if a.starts_with('"') {
            let raw = a.trim_matches('"');
            if let Some(g) = str_globals.get(raw) {
                return str_lit_ptr_temp(g, tmp, s);
            }
        }
        *tmp += 1;
        let t = format!("cast{tmp}");
        let op = i64_operand(a, consts);
        s.push_str(&format!("  %{t} = inttoptr i64 {op} to ptr\n"));
        format!("%{t}")
    };

    match func {
        "sal_print" => {
            if args.len() == 1 {
                let a = &args[0];
                if consts.contains_key(a) || a.chars().all(|c| c.is_ascii_digit()) {
                    let arg = i64_operand(a, consts);
                    s.push_str(&format!("  call i64 @sal_print_i64(i64 {arg})\n"));
                } else {
                    let p = ptr_arg(a, s, tmp);
                    if let Some(d) = dest {
                        s.push_str(&format!("  %{d} = call i64 @sal_print_str(ptr {p})\n"));
                    } else {
                        s.push_str(&format!("  call i64 @sal_print_str(ptr {p})\n"));
                    }
                    return;
                }
            }
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        // `print` of a value the front end typed as an integer (see `print_arg_is_int`).
        "sal_print_i64" => {
            let v = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_print_i64(i64 {v})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_print_i64(i64 {v})\n"));
            }
        }
        "sal_print_str" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_print_str(ptr {p})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_print_str(ptr {p})\n"));
            }
        }
        "sal_eprint_str" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_eprint_str(ptr {p})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_eprint_str(ptr {p})\n"));
            }
        }
        "sal_getenv" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_getenv(ptr {p})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_mkdir_p" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_mkdir_p(ptr {p})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_mkdir_p(ptr {p})\n"));
            }
        }
        "sal_argc" => {
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_argc()\n"));
            }
        }
        "sal_argv" => {
            let i = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_argv(i64 {i})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_read_file" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_read_file(ptr {p})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_path_readable" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_path_readable(ptr {p})\n"));
            }
        }
        "sal_regex_valid" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_regex_valid(ptr {p})\n"));
            }
        }
        "sal_image_new" => {
            let w = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let h = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_image_new(i64 {w}, i64 {h})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_write_png" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            let w = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let h = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let pix = args.get(3).map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_write_png(ptr {p}, i64 {w}, i64 {h}, ptr {pix})\n"
                ));
            } else {
                s.push_str(&format!(
                    "  call i64 @sal_write_png(ptr {p}, i64 {w}, i64 {h}, ptr {pix})\n"
                ));
            }
        }
        "sal_write_file" => {
            let p = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            let ddata = args.get(1).map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_write_file(ptr {p}, ptr {ddata})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_write_file(ptr {p}, ptr {ddata})\n"));
            }
        }
        "sal_str_eq" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_str_eq(ptr {a}, ptr {b})\n"));
            }
        }
        "sal_regex_match" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_regex_match(ptr {a}, ptr {b})\n"
                ));
            }
        }
        "sal_str_contains" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_str_contains(ptr {a}, ptr {b})\n"
                ));
            }
        }
        "sal_str_index_of" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_str_index_of(ptr {a}, ptr {b})\n"
                ));
            }
        }
        "sal_str_index_from" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let start = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_str_index_from(ptr {a}, ptr {b}, i64 {start})\n"
                ));
            }
        }
        "sal_float_to_int" | "sal_int_to_float" | "sal_float_sqrt" | "sal_float_abs"
        | "sal_float_floor" | "sal_float_ceil" | "sal_float_sin" | "sal_float_cos"
        | "sal_float_tan" | "sal_float_exp" | "sal_float_log" | "sal_float_pow" => {
            let ops: Vec<String> = args
                .iter()
                .map(|x| format!("i64 {}", i64_operand(x, consts)))
                .collect();
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}({})\n", ops.join(", ")));
            }
        }
        "sal_str_len" => {
            // Inline: the length is the i64 before the bytes. A null String reads the zero
            // header of `@sal_null_str` (its handle is the global + 8) instead of branching.
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                *tmp += 1;
                let nz = format!("snz{tmp}");
                s.push_str(&format!("  %{nz} = icmp ne ptr {a}, null\n"));
                *tmp += 1;
                let nul = format!("snl{tmp}");
                s.push_str(&format!(
                    "  %{nul} = getelementptr i8, ptr @sal_null_str, i64 8\n"
                ));
                *tmp += 1;
                let sp = format!("snp{tmp}");
                s.push_str(&format!(
                    "  %{sp} = select i1 %{nz}, ptr {a}, ptr %{nul}\n"
                ));
                *tmp += 1;
                let lp = format!("sll{tmp}");
                s.push_str(&format!(
                    "  %{lp} = getelementptr i8, ptr %{sp}, i64 -8\n"
                ));
                s.push_str(&format!("  %{d} = load i64, ptr %{lp}\n"));
            }
        }
        "sal_str_bytes" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_str_bytes(ptr {a})\n"));
            }
        }
        "sal_str_concat" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_str_concat(ptr {a}, ptr {b})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_str_append" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_str_append(ptr {a}, ptr {b})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_str_concat_n" | "sal_str_append_n" => {
            // The parts go in a stack array (hoisted to the entry block, so a loop does not
            // grow the stack); `append_n` takes the accumulator first, outside the array.
            let append = func == "sal_str_append_n";
            let ptrs: Vec<String> = args.iter().map(|x| ptr_arg(x, s, tmp)).collect();
            if let Some(d) = dest {
                let (head, parts) = if append { (ptrs.first().cloned(), &ptrs[1..]) } else { (None, &ptrs[..]) };
                let k = parts.len();
                emit_string_parts(s, d, parts);
                match head {
                    Some(h) => s.push_str(&format!(
                        "  %{d}_p = call ptr @sal_str_append_n(ptr {h}, i64 {k}, ptr %{d}_arr)\n"
                    )),
                    None => s.push_str(&format!(
                        "  %{d}_p = call ptr @sal_str_concat_n(i64 {k}, ptr %{d}_arr)\n"
                    )),
                }
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_strdup" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_strdup(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_str_share" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_str_share(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_select_str" => {
            let c = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let a = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(2).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_select_str(i64 {c}, ptr {a}, ptr {b})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_panic" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_panic(ptr {a})\n"));
            // `_ => panic("..")`: the join names this block and this value in its `phi`, so the
            // block goes on. The call does not return.
            match dest {
                Some(d) => s.push_str(&format!("  %{d} = add i64 0, 0\n")),
                None => s.push_str("  unreachable\n"),
            }
        }
        "sal_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_copy_file" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_copy_file(ptr {a}, ptr {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_copy_file(ptr {a}, ptr {b})\n"));
            }
        }
        "sal_copy_self" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_copy_self(ptr {a})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_copy_self(ptr {a})\n"));
            }
        }
        "sal_not" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_not(i64 {a})\n"));
            }
        }
        "sal_gated_print_str" => {
            let c = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let p = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_gated_print_str(i64 {c}, ptr {p})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_gated_print_str(i64 {c}, ptr {p})\n"));
            }
        }
        "sal_gated_copy_self" => {
            let c = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let p = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_gated_copy_self(i64 {c}, ptr {p})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_gated_copy_self(i64 {c}, ptr {p})\n"));
            }
        }
        "sal_str_char" => {
            // Inline and branch-free, with the same null-String handle as `sal_str_len`: byte
            // `i` when `0 <= i < len`, else 0. Out of range it reads byte 0 (the terminator of
            // an empty String) and discards it. In `while i < s.len()` LLVM sees both lengths
            // as one load, drops the test and can vectorize the scan.
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let i = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                *tmp += 1;
                let t = *tmp;
                s.push_str(&format!("  %scnz{t} = icmp ne ptr {a}, null\n"));
                s.push_str(&format!(
                    "  %scnl{t} = getelementptr i8, ptr @sal_null_str, i64 8\n"
                ));
                s.push_str(&format!(
                    "  %scp{t} = select i1 %scnz{t}, ptr {a}, ptr %scnl{t}\n"
                ));
                s.push_str(&format!("  %scll{t} = getelementptr i8, ptr %scp{t}, i64 -8\n"));
                s.push_str(&format!("  %scln{t} = load i64, ptr %scll{t}\n"));
                s.push_str(&format!("  %scin{t} = icmp ult i64 {i}, %scln{t}\n"));
                s.push_str(&format!("  %scix{t} = select i1 %scin{t}, i64 {i}, i64 0\n"));
                s.push_str(&format!(
                    "  %scbp{t} = getelementptr inbounds i8, ptr %scp{t}, i64 %scix{t}\n"
                ));
                s.push_str(&format!("  %scb{t} = load i8, ptr %scbp{t}\n"));
                s.push_str(&format!("  %scz{t} = zext i8 %scb{t} to i64\n"));
                s.push_str(&format!(
                    "  %{d} = select i1 %scin{t}, i64 %scz{t}, i64 0\n"
                ));
            }
        }
        "sal_str_skip" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let i = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let k = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let lim = args.get(3).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_str_skip(ptr {a}, i64 {i}, i64 {k}, i64 {lim})\n"
                ));
            }
        }
        "sal_str_hash" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let seed = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_str_hash(ptr {a}, i64 {seed})\n"));
            }
        }
        "sal_map_new" => {
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_map_new()\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_map_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_map_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_map_free_owned" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let mode = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_map_free_owned(ptr {a}, i64 {mode})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_map_get" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_map_get(ptr {a}, ptr {k})\n"));
            }
        }
        "sal_map_put" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let v = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_map_put(ptr {a}, ptr {k}, i64 {v})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_map_put(ptr {a}, ptr {k}, i64 {v})\n"));
            }
        }
        "sal_ir_text" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_ir_text(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_lex_src" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_lex_src(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_str_slice" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let c = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_str_slice(ptr {a}, i64 {b}, i64 {c})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_int_to_str" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_int_to_str(i64 {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_char_to_str" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_char_to_str(i64 {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_str_from_int" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_str_from_int(i64 {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_symbol_from" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_symbol_from(ptr {a})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_symbol_from(ptr {a})\n"));
            }
        }
        "sal_str_as_int" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_str_as_int(ptr {a})\n"));
            }
        }
        "sal_str_to_f64_bits" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_str_to_f64_bits(ptr {a})\n"));
            }
        }
        "sal_f64_bits_to_str" => {
            let a = args
                .first()
                .map(|x| i64_operand(x, consts))
                .unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_f64_bits_to_str(i64 {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_now_ns" => {
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_now_ns()\n"));
            }
        }
        "sal_vec_new" => {
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_vec_new()\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_vec_push" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_vec_push(ptr {a}, i64 {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_vec_push(ptr {a}, i64 {b})\n"));
            }
        }
        "sal_vec_get" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_vec_get(ptr {a}, i64 {b})\n"));
            }
        }
        "sal_vec_set" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let c = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_vec_set(ptr {a}, i64 {b}, i64 {c})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_vec_set(ptr {a}, i64 {b}, i64 {c})\n"));
            }
        }
        "sal_vec_len" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_vec_len(ptr {a})\n"));
            }
        }
        "sal_vec_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_vec_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_enum_take" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_enum_take(i64 {a}, i64 {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_enum_take(i64 {a}, i64 {b})\n"));
            }
        }
        "sal_enum_owns" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_enum_owns(i64 {a}, i64 {b})\n"));
            }
        }
        "sal_enum_box_id" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_enum_box_id(i64 {a})\n"));
            }
        }
        name @ ("sal_list_clone_val" | "sal_dict_clone_val" | "sal_tensor_clone_val" | "sal_bytes_clone_val" | "sal_enum_copy") => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{name}(i64 {a})\n"));
            }
        }
        name @ ("sal_tensor_select" | "sal_list_select") => {
            let ops: Vec<String> = args.iter().map(|a| format!("i64 {}", i64_operand(a, consts))).collect();
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{name}({})\n", ops.join(", ")));
            }
        }
        "sal_struct_free" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let d = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_struct_free(i64 {a}, ptr {d})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_arena_enter" => {
            s.push_str("  call void @sal_arena_enter()\n");
        }
        "sal_arena_leave" => {
            s.push_str("  call void @sal_arena_leave()\n");
        }
        "sal_arena_export" => {
            let owner = args.first().map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            let raw = args.get(1).map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            let tag = args.get(2).map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            let desc = args.get(3).map(|a| ptr_arg(a, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_arena_export(ptr {owner}, i64 {raw}, i64 {tag}, ptr {desc})\n"
                ));
            }
        }
        name @ ("sal_cell_new" | "sal_cell_get") => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{name}(i64 {a})\n"));
            }
        }
        "sal_struct_slot" => {
            let block = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let idx = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_struct_slot(i64 {block}, i64 {idx})\n"));
            }
        }
        "sal_block_swap" => {
            let ops: Vec<String> = args.iter().map(|x| i64_operand(x, consts)).collect();
            if let [dst, src, words] = ops.as_slice() {
                s.push_str(&format!("  call void @sal_block_swap(i64 {dst}, i64 {src}, i64 {words})\n"));
            }
        }
        "sal_cell_set" => {
            let c = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let v = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_cell_set(i64 {c}, i64 {v})\n"));
        }
        "sal_cell_free" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_cell_free(i64 {a})\n"));
        }
        "sal_struct_free_box" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_struct_free_box(i64 {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_struct_set" => {
            let raw = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let idx = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let val = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_struct_set(i64 {raw}, i64 {idx}, i64 {val})\n"
                ));
            } else {
                s.push_str(&format!(
                    "  call i64 @sal_struct_set(i64 {raw}, i64 {idx}, i64 {val})\n"
                ));
            }
        }
        "sal_enum_free" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_enum_free(i64 {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_enum_free_shell" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @sal_enum_free_shell(i64 {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_enum_set" => {
            let v = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let i = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let x = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_enum_set(i64 {v}, i64 {i}, i64 {x})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_enum_set(i64 {v}, i64 {i}, i64 {x})\n"));
            }
        }
        "sal_tensor_free" => {
            let a = args.first().map(String::as_str).unwrap_or("0");
            let op = if let Some(ptrs) = ptrs.as_ref() {
                if let Some(p) = ptrs.get(a) {
                    *tmp += 1;
                    let h = format!("tf{tmp}");
                    s.push_str(&format!("  %{h} = ptrtoint ptr %{p} to i64\n"));
                    format!("%{h}")
                } else {
                    i64_operand(a, consts)
                }
            } else {
                i64_operand(a, consts)
            };
            s.push_str(&format!("  call void @sal_tensor_free(i64 {op})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_dict_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_dict_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_enum_set_struct_glue" => {
            let v = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            let i = args.get(1).map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            let drop = args.get(2).cloned().unwrap_or_default();
            let clone = args.get(3).cloned().unwrap_or_default();
            // `sal_*` names are runtime glue (`sal_any_drop_glue`); the rest are this program's.
            let sym = |n: &str| if n.starts_with("sal_") { n.to_string() } else { llsym(n) };
            s.push_str(&format!("  call void @sal_enum_set_struct_glue(i64 {v}, i64 {i}, ptr @{}, ptr @{})\n", sym(&drop), sym(&clone)));
        }
        "sal_enum_set_struct_flat" => {
            let ops: Vec<String> = args.iter().map(|a| format!("i64 {}", i64_operand(a, consts))).collect();
            s.push_str(&format!("  call i64 @sal_enum_set_struct_flat({})\n", ops.join(", ")));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_set_clone" => {
            // The second argument names a `clone.<Struct>` function or a runtime glue
            // (`sal_dict_clone_glue`): its address is the glue.
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let glue = args.get(1).cloned().unwrap_or_default();
            let sym = if glue.starts_with("sal_") { glue.clone() } else { llsym(&glue) };
            s.push_str(&format!("  call void @sal_list_set_clone(ptr {a}, ptr @{sym})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_dict_set_drop" => {
            // As `sal_list_set_drop`: the second argument names the values' `drop.<Struct>`
            // or a runtime glue (`sal_list_drop_glue`).
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let glue = args.get(1).cloned().unwrap_or_default();
            let sym = if glue.starts_with("sal_") { glue.clone() } else { llsym(&glue) };
            s.push_str(&format!("  call void @sal_dict_set_drop(ptr {a}, ptr @{sym})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_dict_set_clone" => {
            // The clone glue of a dict's container values (`sal_dict_set_drop`'s pair).
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let glue = args.get(1).cloned().unwrap_or_default();
            let sym = if glue.starts_with("sal_") { glue.clone() } else { llsym(&glue) };
            s.push_str(&format!("  call void @sal_dict_set_clone(ptr {a}, ptr @{sym})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_set_drop" => {
            // The second argument names a `drop.<Struct>` function: its address is the glue.
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let glue = args.get(1).cloned().unwrap_or_default();
            // Runtime glue (`sal_*`) is named as is; a `drop.<Struct>` is a Sal function.
            let sym = if glue.starts_with("sal_") { glue.clone() } else { llsym(&glue) };
            s.push_str(&format!("  call void @sal_list_set_drop(ptr {a}, ptr @{sym})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_list_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_box_id" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_list_box_id(ptr {a})\n"));
            }
        }
        "sal_any_free" | "sal_any_free_shell" => {
            let a = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @{func}(i64 {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_bytes_free" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_bytes_free(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_new_desc" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_list_new_desc(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_list_push" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            // A value built only for this push is in an alloca: push its slots, no box.
            let fused = args
                .get(1)
                .and_then(|v| FUSED_AGG.with(|m| m.borrow().get(v).cloned()));
            if let Some((slots, n)) = fused {
                if let Some(d) = dest {
                    s.push_str(&format!(
                        "  %{d}_p = call ptr @sal_list_push_flat(ptr {a}, ptr %{slots}, i64 {n})\n"
                    ));
                    s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
                } else {
                    s.push_str(&format!(
                        "  call ptr @sal_list_push_flat(ptr {a}, ptr %{slots}, i64 {n})\n"
                    ));
                }
                return;
            }
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_list_push(ptr {a}, i64 {b})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            } else {
                s.push_str(&format!("  call ptr @sal_list_push(ptr {a}, i64 {b})\n"));
            }
        }
        "sal_list_push_share" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_list_push_share(ptr {a}, i64 {b})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            } else {
                s.push_str(&format!("  call ptr @sal_list_push_share(ptr {a}, i64 {b})\n"));
            }
        }
        "sal_list_free_shell" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_list_free_shell(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_list_len" => {
            // Inline: SalList.count is at offset 64 (see the _Static_assert in the runtime).
            // A null list yields 0 by pointing at a zeroed page instead of branching.
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                *tmp += 1;
                let nz = format!("lnz{tmp}");
                s.push_str(&format!("  %{nz} = icmp ne ptr {a}, null\n"));
                *tmp += 1;
                let sp = format!("lnp{tmp}");
                s.push_str(&format!(
                    "  %{sp} = select i1 %{nz}, ptr {a}, ptr @sal_zero_page\n"
                ));
                *tmp += 1;
                let lp = format!("lnl{tmp}");
                s.push_str(&format!(
                    "  %{lp} = getelementptr i8, ptr %{sp}, i64 64\n"
                ));
                s.push_str(&format!("  %{d}l = load i64, ptr %{lp}, !tbaa {TBAA_HDR}\n"));
                s.push_str(&format!(
                    "  %{d} = select i1 %{nz}, i64 %{d}l, i64 0\n"
                ));
            }
        }
        "sal_list_get" | "sal_list_slot" | "sal_list_option_get_ref" | "sal_list_option_get_mut" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}(ptr {a}, i64 {b})\n"));
            }
        }
        "sal_desc_copy" => {
            let dptr = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let raw = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_desc_copy(ptr {dptr}, i64 {raw})\n"));
            }
        }
        "sal_syscall" => {
            let mut ops: Vec<String> = args
                .iter()
                .map(|a| i64_operand(a, consts))
                .collect();
            while ops.len() < 7 {
                ops.push("0".into());
            }
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_os_syscall(i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {}, i64 {})\n",
                    ops[0], ops[1], ops[2], ops[3], ops[4], ops[5], ops[6]
                ));
            }
        }
        "sal_bytes_new" => {
            let n = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_bytes_new(i64 {n})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_bytes_len" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_bytes_len(ptr {a})\n"));
            }
        }
        "sal_bytes_ptr" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_bytes_ptr(ptr {a})\n"));
            }
        }
        // Frees the header even when the address is discarded (`b.leak()` as a statement).
        "sal_bytes_leak" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            match dest {
                Some(d) => s.push_str(&format!("  %{d} = call i64 @sal_bytes_leak(ptr {a})\n")),
                None => s.push_str(&format!("  call i64 @sal_bytes_leak(ptr {a})\n")),
            }
        }
        "sal_bytes_fill" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let off = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let len = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let byte = args.get(3).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_bytes_fill(ptr {a}, i64 {off}, i64 {len}, i64 {byte})\n"
                ));
            }
        }
        "sal_bytes_fill_u32" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let off = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let cnt = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let val = args.get(3).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_bytes_fill_u32(ptr {a}, i64 {off}, i64 {cnt}, i64 {val})\n"
                ));
            }
        }
        "sal_bytes_copy" => {
            let dst = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let doff = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let src = args.get(2).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let soff = args.get(3).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let len = args.get(4).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_bytes_copy(ptr {dst}, i64 {doff}, ptr {src}, i64 {soff}, i64 {len})\n"
                ));
            }
        }
        "sal_str_bytes_copy" => {
            let dst = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let off = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let src = args.get(2).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_str_bytes_copy(ptr {dst}, i64 {off}, ptr {src})\n"
                ));
            }
        }
        "sal_bytes_to_str" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_bytes_to_str(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_bytes_view" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let off = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let len = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_bytes_view(ptr {a}, i64 {off}, i64 {len})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_bytes_view_mem" => {
            let data = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let len = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_bytes_view_mem(i64 {data}, i64 {len})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_bytes_get_u8" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                emit_bytes_get(s, tmp, d, &h, &idx, 1, "i8");
            }
        }
        "sal_bytes_get_u16" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                emit_bytes_get(s, tmp, d, &h, &idx, 2, "i16");
            }
        }
        "sal_bytes_get_u32" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                emit_bytes_get(s, tmp, d, &h, &idx, 4, "i32");
            }
        }
        "sal_bytes_get_i64" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                emit_bytes_get(s, tmp, d, &h, &idx, 8, "i64");
            }
        }
        "sal_bytes_set_u8" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                let val = i64_operand(args.get(2).unwrap_or(&"0".into()), consts);
                emit_bytes_set(s, tmp, d, &h, &idx, &val, 1, "i8");
            }
        }
        "sal_bytes_set_u16" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                let val = i64_operand(args.get(2).unwrap_or(&"0".into()), consts);
                emit_bytes_set(s, tmp, d, &h, &idx, &val, 2, "i16");
            }
        }
        "sal_bytes_set_u32" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                let val = i64_operand(args.get(2).unwrap_or(&"0".into()), consts);
                emit_bytes_set(s, tmp, d, &h, &idx, &val, 4, "i32");
            }
        }
        "sal_bytes_set_i64" => {
            if let Some(d) = dest {
                let h = i64_operand(args.first().unwrap_or(&"0".into()), consts);
                let idx = i64_operand(args.get(1).unwrap_or(&"0".into()), consts);
                let val = i64_operand(args.get(2).unwrap_or(&"0".into()), consts);
                emit_bytes_set(s, tmp, d, &h, &idx, &val, 8, "i64");
            }
        }
        "sal_dict_new" => {
            let kk = args
                .first()
                .map(|a| i64_operand(a, consts))
                .unwrap_or_else(|| "0".into());
            let vk = args
                .get(1)
                .map(|a| i64_operand(a, consts))
                .unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_dict_new(i64 {kk}, i64 {vk})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_dict_put" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let v = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_dict_put(ptr {a}, ptr {k}, i64 {v})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            } else {
                s.push_str(&format!("  call ptr @sal_dict_put(ptr {a}, ptr {k}, i64 {v})\n"));
            }
        }
        "sal_list_set" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            // A value built only for this set is in an alloca: store its slots, no box.
            let fused = args
                .get(2)
                .and_then(|v| FUSED_AGG.with(|m| m.borrow().get(v).cloned()));
            if let Some((slots, n)) = fused {
                let call = format!("call ptr @sal_list_set_flat(ptr {a}, i64 {b}, ptr %{slots}, i64 {n})");
                if let Some(d) = dest {
                    s.push_str(&format!("  %{d}_p = {call}\n"));
                    s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
                } else {
                    s.push_str(&format!("  {call}\n"));
                }
                return;
            }
            let c = args.get(2).map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_list_set(ptr {a}, i64 {b}, i64 {c})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            } else {
                s.push_str(&format!("  call ptr @sal_list_set(ptr {a}, i64 {b}, i64 {c})\n"));
            }
        }
        "sal_list_pop" | "sal_list_pop_drop" | "sal_list_reverse" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}(ptr {a})\n"));
            } else {
                s.push_str(&format!("  call i64 @{func}(ptr {a})\n"));
            }
        }
        "sal_dict_has" | "sal_dict_contains_key" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}(ptr {a}, ptr {k})\n"));
            }
        }
        // The cursor of `for k in d`: the dict, then a position (`Int`).
        "sal_dict_iter_end" | "sal_dict_iter_next" | "sal_dict_iter_key" | "sal_dict_iter_value" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let mut params = format!("ptr {a}");
            if let Some(j) = args.get(1) {
                params.push_str(&format!(", i64 {}", i64_operand(j, consts)));
            }
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}({params})\n"));
            }
        }
        "sal_dict_len" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_dict_len(ptr {a})\n"));
            }
        }
        "sal_dict_clear_entries" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            s.push_str(&format!("  call void @sal_dict_clear_entries(ptr {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_dict_nested_at" | "sal_dict_nested_index" | "sal_dict_nested_put" | "sal_dict_nested_put_owned" | "sal_dict_nested_has" | "sal_dict_nested_remove" | "sal_dict_nested_slot" => {
            let store = matches!(func, "sal_dict_nested_put" | "sal_dict_nested_put_owned");
            let key_end = args.len() - usize::from(store);
            assert!(key_end >= 3, "typed nested map path");
            let mut receiver = ptr_arg(&args[0], s, tmp);
            // Every intermediate value is an owned Dict by the typed path
            // check. Keep its handle private to this instruction sequence.
            for arg in &args[1..key_end - 1] {
                let key = ptr_arg(arg, s, tmp);
                *tmp += 1;
                let id = *tmp;
                s.push_str(&format!("  %ndword{id} = call i64 @sal_dict_borrow_raw(ptr {receiver}, ptr {key})\n"));
                s.push_str(&format!("  %ndmap{id} = inttoptr i64 %ndword{id} to ptr\n"));
                receiver = format!("%ndmap{id}");
            }
            let key = ptr_arg(&args[key_end - 1], s, tmp);
            if store {
                let value = i64_operand(&args[key_end], consts);
                if func == "sal_dict_nested_put_owned" {
                    s.push_str(&format!("  call i64 @sal_dict_put_owned_export(ptr {receiver}, ptr {key}, i64 {value})\n"));
                } else {
                    s.push_str(&format!("  call ptr @sal_dict_put(ptr {receiver}, ptr {key}, i64 {value})\n"));
                }
                if let Some(d) = dest { s.push_str(&format!("  %{d} = add i64 0, 0\n")); }
            } else {
                let callee = match func {
                    "sal_dict_nested_has" => "sal_dict_has",
                    "sal_dict_nested_remove" => "sal_dict_remove",
                    "sal_dict_nested_slot" => "sal_dict_borrow_slot",
                    _ => "sal_dict_borrow_raw",
                };
                if let Some(d) = dest {
                    s.push_str(&format!("  %{d} = call i64 @{callee}(ptr {receiver}, ptr {key})\n"));
                } else {
                    s.push_str(&format!("  call i64 @{callee}(ptr {receiver}, ptr {key})\n"));
                }
            }
        }
        "sal_dict_borrow_raw" | "sal_dict_borrow_slot" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}(ptr {a}, ptr {k})\n"));
            } else {
                s.push_str(&format!("  call i64 @{func}(ptr {a}, ptr {k})\n"));
            }
        }
        "sal_dict_remove" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_dict_remove(ptr {a}, ptr {k})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_dict_remove(ptr {a}, ptr {k})\n"));
            }
        }
        // Subplan python-dictionaries P6: the dict (and the key, a String or a scalar word) as
        // pointers, the default value as a word.
        "sal_dict_get_or" | "sal_dict_pop" | "sal_dict_pop_or" | "sal_dict_last_key" | "sal_dict_setdefault"
        | "sal_dict_update" => {
            let mut ops = Vec::new();
            for (i, x) in args.iter().enumerate() {
                let word = i == 2;
                ops.push(if word { format!("i64 {}", i64_operand(x, consts)) } else { format!("ptr {}", ptr_arg(x, s, tmp)) });
            }
            let ops = ops.join(", ");
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @{func}({ops})\n"));
            } else {
                s.push_str(&format!("  call i64 @{func}({ops})\n"));
            }
        }
        "sal_dict_keys" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_dict_keys(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_dict_values" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_dict_values(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_dict_get" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let k = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_dict_get(ptr {a}, ptr {k})\n"));
            }
        }
        "sal_clang" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_clang(ptr {a}, ptr {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_clang(ptr {a}, ptr {b})\n"));
            }
        }
        "sal_realpath" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_realpath(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_clang_obj" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_clang_obj(ptr {a}, ptr {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_clang_obj(ptr {a}, ptr {b})\n"));
            }
        }
        "sal_link_objs" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_link_objs(ptr {a}, ptr {b})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_link_objs(ptr {a}, ptr {b})\n"));
            }
        }
        "sal_tmp_path" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d}_p = call ptr @sal_tmp_path(ptr {a})\n"));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_exec_capture" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d}_p = call ptr @sal_exec_capture(ptr {a}, ptr {b})\n"
                ));
                s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
            }
        }
        "sal_exec_compile" => {
            let a = args.first().map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let c = args.get(2).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_exec_compile(ptr {a}, ptr {b}, ptr {c})\n"
                ));
            } else {
                s.push_str(&format!("  call i64 @sal_exec_compile(ptr {a}, ptr {b}, ptr {c})\n"));
            }
        }
        "sal_place_launches" => {
            let pl = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = call i64 @sal_place_launches(i64 {pl})\n"));
            } else {
                s.push_str(&format!("  call i64 @sal_place_launches(i64 {pl})\n"));
            }
        }
        "sal_gated_exec_compile" => {
            let c0 = args.first().map(|x| i64_operand(x, consts)).unwrap_or_else(|| "0".into());
            let a = args.get(1).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let b = args.get(2).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            let c = args.get(3).map(|x| ptr_arg(x, s, tmp)).unwrap_or_else(|| "null".into());
            if let Some(d) = dest {
                s.push_str(&format!(
                    "  %{d} = call i64 @sal_gated_exec_compile(i64 {c0}, ptr {a}, ptr {b}, ptr {c})\n"
                ));
            } else {
                s.push_str(&format!(
                    "  call i64 @sal_gated_exec_compile(i64 {c0}, ptr {a}, ptr {b}, ptr {c})\n"
                ));
            }
        }
        "sal_transpose_f32" if args.len() == 3 => {
            // A transpose outside the host-tensor path: the source is the handle of the tensor.
            let src = ptr_arg(&args[0], s, tmp);
            let rows = i64_operand(&args[1], consts);
            let cols = i64_operand(&args[2], consts);
            *tmp += 1;
            let out = format!("trg_{tmp}");
            s.push_str(&format!("  %{out}_n = mul i64 {rows}, {cols}\n"));
            s.push_str(&format!("  %{out}_b = mul i64 %{out}_n, 4\n"));
            // With `--instrument` the result comes from the instrumented allocator, so the bounds
            // checks of whoever reads it (the caller's matmul) know the block.
            if EMIT_INSTRUMENT.with(|f| f.get()) {
                s.push_str(&format!(
                    "  %{out} = call ptr @sal_instrument_malloc(i64 %{out}_b, i32 0, ptr @.site.alloc)\n"
                ));
            } else {
                s.push_str(&format!("  %{out} = call ptr @sal_place_malloc(i64 %{out}_b, i32 0)\n"));
            }
            s.push_str(&format!(
                "  call void @sal_transpose_f32(ptr %{out}, ptr {src}, i64 {rows}, i64 {cols})\n"
            ));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = ptrtoint ptr %{out} to i64\n"));
            }
        }
        "sal_index" => {
            let idx = args.get(1).map(String::as_str).unwrap_or("0");
            let idx_op = i64_operand(idx, consts);
            s.push_str(&format!(
                "  call void @sal_instrument_check_index(i64 {idx_op}, i64 1, ptr @.site.index)\n"
            ));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        "sal_thread_spawn" => {
            // The second argument names the sal function the thread runs: its address goes.
            let list = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            let target = args.get(1).cloned().unwrap_or_default();
            *tmp += 1;
            let fp = format!("thr_fn_{tmp}");
            s.push_str(&format!("  %{fp} = ptrtoint ptr @{} to i64\n", llsym(&target)));
            let mut ops = vec![format!("i64 {list}"), format!("i64 %{fp}")];
            for a in args.iter().skip(2) {
                ops.push(format!("i64 {}", i64_operand(a, consts)));
            }
            let call = format!("call i64 @sal_thread_spawn({})", ops.join(", "));
            match dest {
                Some(d) => s.push_str(&format!("  %{d} = {call}\n")),
                None => s.push_str(&format!("  {call}\n")),
            }
        }
        other if SYNC_I64_FNS.iter().any(|(f, _)| *f == other) => {
            let ops: Vec<String> = args.iter().map(|a| format!("i64 {}", i64_operand(a, consts))).collect();
            let call = format!("call i64 @{other}({})", ops.join(", "));
            match dest {
                Some(d) => s.push_str(&format!("  %{d} = {call}\n")),
                None => s.push_str(&format!("  {call}\n")),
            }
        }
        other if SYNC_FREE_FNS.contains(&other) => {
            let a = args.first().map(|a| i64_operand(a, consts)).unwrap_or_else(|| "0".into());
            s.push_str(&format!("  call void @{other}(i64 {a})\n"));
            if let Some(d) = dest {
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            }
        }
        other if EXTERN_FNS.with(|x| x.borrow().contains_key(other)) => {
            let e = EXTERN_FNS.with(|x| x.borrow()[other].clone());
            emit_extern_call(&e, dest, args, consts, s, tmp);
        }
        other if user_fns.contains_key(other) => {
            let uf = user_fns[other];
            let mut arg_ops = Vec::new();
            for (i, _) in uf.params.iter().enumerate() {
                let a = args.get(i).map(String::as_str).unwrap_or("0");
                arg_ops.push(format!("i64 {}", i64_operand(a, consts)));
            }
            let args_s = arg_ops.join(", ");
            if let Some(d) = dest {
                let mark = if tail { "tail " } else { "" };
                s.push_str(&format!("  %{d} = {mark}call i64 @{}({args_s})\n", llsym(other)));
                if let (Some(ptrs), Some(uid)) = (ptrs, ptr_uid) {
                    *uid += 1;
                    let p = format!("pret_{uid}");
                    s.push_str(&format!("  %{p} = inttoptr i64 %{d} to ptr\n"));
                    ptrs.insert(d.to_string(), p);
                }
            } else {
                s.push_str(&format!("  call i64 @{}({args_s})\n", llsym(other)));
            }
        }
        other => {
            // No runtime function or user fn of this name reached the backend. The qualify pass
            // rejects bare calls to fns the module cannot see (E_TYPE), so this is a compiler
            // bug, reported as E_INTERNAL by the caller.
            UNKNOWN_CALLEES.with(|u| u.borrow_mut().push(other.to_string()));
            if let Some(d) = dest {
                s.push_str(&format!("  ; call {other} -> %{d}\n"));
                s.push_str(&format!("  %{d} = add i64 0, 0\n"));
            } else {
                s.push_str(&format!("  ; call {other}\n"));
            }
        }
    }
}

/// Runtime functions of SPEC «Hilos» that take and return i64 (name, arity).
const SYNC_I64_FNS: &[(&str, usize)] = &[
    ("sal_thread_join", 1),
    ("sal_sem_new", 1),
    ("sal_sem_acquire", 1),
    ("sal_sem_try_acquire", 1),
    ("sal_sem_release", 1),
    ("sal_mutex_new", 1),
    ("sal_mutex_new_cell", 1),
    ("sal_mutex_new_slot", 1),
    ("sal_mutex_enter", 1),
    ("sal_mutex_leave", 1),
    ("sal_chan_new", 1),
    ("sal_chan_send", 2),
    ("sal_chan_recv", 1),
    ("sal_chan_close", 1),
];

/// Their drop glue: one i64 handle, no result.
const SYNC_FREE_FNS: &[&str] = &["sal_thread_free", "sal_sem_free", "sal_mutex_free", "sal_chan_free"];

fn emit_body_insts(
    f: &IrFunction,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
    tensor: Option<&mut TensorEmitCtx<'_>>,
) -> String {
    let mut label_id = 0u32;
    let mut tmp = 0u32;
    let mut cur_block = "sal.entry".to_string();
    let (ret, _, _) = emit_inst_list(
        &f.instructions,
        str_globals,
        user_fns,
        s,
        &mut label_id,
        &mut tmp,
        &mut cur_block,
        tensor,
    );
    ret
}

fn insts_through_return(instructions: &[IrInst]) -> &[IrInst] {
    match instructions
        .iter()
        .position(|i| matches!(i, IrInst::Return { .. }))
    {
        Some(p) => &instructions[..=p],
        None => instructions,
    }
}

fn inst_list_ends_with_return(instructions: &[IrInst]) -> bool {
    matches!(
        insts_through_return(instructions).last(),
        Some(IrInst::Return { .. })
    )
}

/// The arms of an `if` that may both run: at most a few constants and integer, comparison
/// or float operations that cannot trap (no division, no call, no memory access).
fn if_arms_speculatable(then_body: &[IrInst], else_body: &[IrInst]) -> bool {
    const MAX_ARM: usize = 6;
    let pure = |body: &[IrInst]| {
        body.len() <= MAX_ARM
            && body.iter().all(|inst| match inst {
                IrInst::ConstInt { .. } => true,
                IrInst::Binary { op, .. } => matches!(
                    op.as_str(),
                    "add" | "sub" | "mul" | "band" | "bxor" | "bor" | "shl" | "shr" | "eq"
                        | "ne" | "lt" | "le" | "gt" | "ge" | "neg"
                ),
                _ => false,
            })
    };
    pure(then_body) && pure(else_body)
}

fn emit_string_parts(s: &mut String, d: &str, parts: &[String]) {
    let k = parts.len();
    s.push_str(&format!("  %{d}_arr = alloca [{k} x ptr] ;;hoist\n"));
    for (i, p) in parts.iter().enumerate() {
        s.push_str(&format!(
            "  %{d}_g{i} = getelementptr [{k} x ptr], ptr %{d}_arr, i64 0, i64 {i}\n"
        ));
        s.push_str(&format!("  store ptr {p}, ptr %{d}_g{i}\n"));
    }
}

/// Fold only a counted loop whose entire body appends invariant strings and
/// increments the counter. Both loop results can be live after the loop.
fn emit_repeated_append(
    inst: &IrInst,
    globals: &HashMap<String, StrLitGlobal>,
    s: &mut String,
) -> bool {
    let IrInst::While { cond_insts, cond, body, carried } = inst else {
        return false;
    };
    let [bounds @ .., IrInst::Binary { dest, op, left, right }] = cond_insts.as_slice() else {
        return false;
    };
    if dest != cond || op != "lt" || carried.len() != 2 {
        return false;
    }
    let [
        literals @ ..,
        IrInst::Call { dest: Some(result), func, args },
        IrInst::ConstInt { dest: one, value: 1 },
        IrInst::Binary { dest: next, op: step, left: index, right: delta },
    ] = body.as_slice()
    else {
        return false;
    };
    if !matches!(func.as_str(), "sal_str_append" | "sal_str_append_n")
        || step != "add"
        || index != left
        || delta != one
    {
        return false;
    }
    let Some(counter) = carried.iter().find(|c| c.dest == *index && c.updated == *next) else {
        return false;
    };
    let Some(acc) = carried.iter().find(|c| c.updated == *result) else {
        return false;
    };
    let invariant = |name: &String| carried.iter().all(|c| &c.dest != name);
    if args.first() != Some(&acc.dest) || !args[1..].iter().all(invariant) {
        return false;
    }
    let limit = match bounds {
        [] if invariant(right) => i64_operand(right, &HashMap::new()),
        [IrInst::ConstInt { dest, value }] if dest == right => value.to_string(),
        _ => return false,
    };
    if !literals.iter().all(|inst| {
        matches!(inst, IrInst::ConstString { value, .. } if globals.contains_key(value))
    }) {
        return false;
    }
    for inst in literals {
        if let IrInst::ConstString { dest, value } = inst {
            emit_ir_const_string(s, dest, &globals[value]);
        }
    }

    // Signed bounds, unsigned distance: even MIN..MAX fits in one i64 bit pattern.
    let start = i64_operand(&counter.incoming, &HashMap::new());
    let d = &acc.dest;
    s.push_str(&format!("  %{d}_run = icmp slt i64 {start}, {limit}\n"));
    s.push_str(&format!("  %{index} = select i1 %{d}_run, i64 {limit}, i64 {start}\n"));
    s.push_str(&format!("  %{d}_count = sub i64 %{index}, {start}\n"));
    let mut parts = Vec::new();
    for (i, arg) in args[1..].iter().enumerate() {
        s.push_str(&format!("  %{d}_part{i} = inttoptr i64 %{arg} to ptr\n"));
        parts.push(format!("%{d}_part{i}"));
    }
    emit_string_parts(s, d, &parts);
    let initial = &acc.incoming;
    s.push_str(&format!("  %{d}_base = inttoptr i64 %{initial} to ptr\n"));
    let k = parts.len();
    s.push_str(&format!(
        "  %{d}_p = call ptr @sal_str_append_repeat(ptr %{d}_base, i64 {k}, ptr %{d}_arr, i64 %{d}_count)\n"
    ));
    s.push_str(&format!("  %{d} = ptrtoint ptr %{d}_p to i64\n"));
    true
}

fn restore_opt(tensor: &mut Option<&mut TensorEmitCtx<'_>>, scope: &Option<TensorScope>) {
    if let (Some(te), Some(scope)) = (tensor.as_deref_mut(), scope) {
        restore_scope(te, scope);
    }
}

/// The tensors `alias_live_branch` names again keep the buffer they had in the branch.
fn alias_live_tensors(
    tensor: &mut Option<&mut TensorEmitCtx<'_>>,
    val: &str,
    dest: &str,
    carried: &[crate::ir::IfCarry],
    pick: impl Fn(&crate::ir::IfCarry) -> &str,
) {
    let Some(te) = tensor.as_deref_mut() else { return };
    for (v, d) in std::iter::once((val, dest)).chain(carried.iter().map(|c| (pick(c), c.dest.as_str()))) {
        if let (true, Some(p)) = (te.tensor_names.contains(d), te.ptrs.get(v).cloned()) {
            te.ptrs.insert(d.to_string(), p);
        }
    }
}

/// The IR releases `name` in `body`, on a path that goes on to the next turn.
fn ir_frees_in_turn(body: &[IrInst], name: &str) -> bool {
    !inst_list_ends_with_return(body)
        && body.iter().any(|inst| match inst {
            IrInst::Call { func, args, .. } => func == "sal_tensor_free" && args.first().is_some_and(|a| a == name),
            IrInst::If { then_body, else_body, .. } => ir_frees_in_turn(then_body, name) || ir_frees_in_turn(else_body, name),
            IrInst::Switch { arms, default_body, .. } => {
                arms.iter().any(|a| ir_frees_in_turn(&a.body, name)) || ir_frees_in_turn(default_body, name)
            }
            IrInst::While { body, .. } => ir_frees_in_turn(body, name),
            _ => false,
        })
}

/// The tensors a loop replaces (`a = a * 2.0`) belong to it: each turn frees the one it got.
/// The last value of one the IR releases after the loop is the IR's, and so are all of them when
/// the IR releases it in the body too (a turn may move it). Gives the carried variable and the pointer of its value.
fn open_loop_tensors(
    te: &mut TensorEmitCtx<'_>,
    carried: &[crate::ir::WhileCarry],
    body: &[IrInst],
) -> Vec<(usize, String)> {
    let mut vars = Vec::new();
    for (j, c) in carried.iter().enumerate() {
        if !te.tensor_names.contains(&c.dest) || c.updated == c.dest {
            continue;
        }
        let by_ir = te.ir_freed.contains(&c.dest);
        if by_ir {
            // The IR frees the variable: what it starts with moves in.
            escape_tensor(te, &c.incoming);
        }
        if !by_ir || !ir_frees_in_turn(body, &c.dest) {
            *te.uid += 1;
            let p = format!("lp_{}", te.uid);
            te.ptrs.insert(c.dest.clone(), p.clone());
            te.owned.push(p.clone());
            vars.push((j, p));
        }
    }
    vars
}

/// The end of a turn: the next one gets the new values (copies of what the loop does not own),
/// and the old ones and the temporaries of the turn are freed.
fn end_turn(
    te: &mut TensorEmitCtx<'_>,
    turn: &TensorScope,
    vars: &[(usize, String)],
    carried: &[crate::ir::WhileCarry],
    updated: &mut [String],
    s: &mut String,
) {
    let mut given: HashSet<String> = HashSet::new();
    for (j, c) in carried.iter().enumerate().filter(|(_, c)| te.tensor_names.contains(&c.dest)) {
        let own = te
            .ptrs
            .get(&c.updated)
            .filter(|p| {
                let unchanged = vars.iter().any(|(v, lp)| *v == j && lp == *p);
                let mine = te.owned.contains(p)
                    && (unchanged || te.ir_freed.contains(&c.dest) || !turn.owned.contains(p));
                !given.contains(*p) && (mine || is_returned_tensor(te, p, &c.updated))
            })
            .cloned();
        if let Some(p) = own {
            given.insert(p);
        } else if vars.iter().any(|(v, _)| *v == j) {
            *te.uid += 1;
            let cp = format!("tcp_{}", te.uid);
            emit_tensor_copy(te.opts, &cp, &c.updated, s);
            updated[j] = format!("%{cp}_i");
        }
    }
    for p in te.owned.iter().filter(|p| !given.contains(*p)) {
        if !turn.owned.contains(p) || vars.iter().any(|(_, v)| v == p) {
            emit_free(te.opts, p, s);
        }
    }
}

/// After the loop: its variables own their last value. They started with a copy, as what they got
/// may be a loan.
fn end_loop(
    te: &mut TensorEmitCtx<'_>,
    before: &TensorScope,
    vars: &[(usize, String)],
    carried: &[crate::ir::WhileCarry],
    incoming: &mut [String],
    pre: &mut String,
) {
    restore_scope(te, before);
    for (j, _) in vars {
        let c = &carried[*j];
        if te.ir_freed.contains(&c.dest) {
            continue;
        }
        let given = te.ptrs.get(&c.incoming).filter(|q| is_returned_tensor(te, q, &c.incoming)).cloned();
        te.owned.retain(|p| given.as_ref() != Some(p));
        if given.is_none() && !c.incoming.chars().all(|ch| ch.is_ascii_digit()) {
            *te.uid += 1;
            let cp = format!("tcp_{}", te.uid);
            emit_tensor_copy(te.opts, &cp, &c.incoming, pre);
            incoming[*j] = format!("%{cp}_i");
        }
    }
    for (j, p) in vars {
        te.ptrs.insert(carried[*j].dest.clone(), p.clone());
        if !te.ir_freed.contains(&carried[*j].dest) {
            te.owned.push(p.clone());
        }
    }
}

fn emit_inst_list(
    instructions: &[IrInst],
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
    label_id: &mut u32,
    tmp: &mut u32,
    cur_block: &mut String,
    mut tensor: Option<&mut TensorEmitCtx<'_>>,
) -> (String, String, bool) {
    let consts = const_int_map_from(instructions);
    let mut ret = "0".to_string();
    let mut i = 0usize;
    while i < instructions.len() {
        if let IrInst::Return { value } = &instructions[i] {
            ret = i64_operand(value, &consts);
            if let Some(te) = tensor.as_deref() {
                free_before_return(te, value, s);
            }
            s.push_str(&format!("  ret i64 {ret}\n"));
            return (ret, cur_block.clone(), true);
        }
        if let IrInst::If {
            cond,
            then_body,
            else_body,
            then_val,
            else_val,
            dest,
            carried,
        } = &instructions[i]
        {
            let suffix = &instructions[i + 1..];
            let then_body = insts_through_return(then_body);
            let else_body = insts_through_return(else_body);
            let then_term = inst_list_ends_with_return(then_body);
            let else_term = inst_list_ends_with_return(else_body);
            let scope = tensor.as_deref().map(open_scope);
            if !suffix.is_empty() && then_term && !else_term {
                *label_id += 1;
                let id = *label_id;
                let then_l = format!("then{id}");
                let else_l = format!("else{id}");
                let c = i64_operand(cond, &consts);
                s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
                s.push_str(&format!(
                    "  br i1 %ifcond{id}, label %{then_l}, label %{else_l}\n"
                ));
                s.push_str(&format!("{then_l}:\n"));
                let mut then_block = then_l;
                emit_inst_list(
                    then_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut then_block,
                    tensor.as_deref_mut(),
                );
                restore_opt(&mut tensor, &scope);
                s.push_str(&format!("{else_l}:\n"));
                *cur_block = else_l;
                let (_, _, _) = emit_inst_list(
                    else_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor.as_deref_mut(),
                );
                alias_live_branch(s, else_body, else_val, dest, carried, |c| &c.else_val);
                alias_live_tensors(&mut tensor, else_val, dest, carried, |c| &c.else_val);
                return emit_inst_list(
                    suffix,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor,
                );
            }
            if !suffix.is_empty() && !then_term && else_term {
                *label_id += 1;
                let id = *label_id;
                let then_l = format!("then{id}");
                let else_l = format!("else{id}");
                let c = i64_operand(cond, &consts);
                s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
                s.push_str(&format!(
                    "  br i1 %ifcond{id}, label %{then_l}, label %{else_l}\n"
                ));
                s.push_str(&format!("{else_l}:\n"));
                let mut else_block = else_l.clone();
                emit_inst_list(
                    else_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut else_block,
                    tensor.as_deref_mut(),
                );
                restore_opt(&mut tensor, &scope);
                s.push_str(&format!("{then_l}:\n"));
                *cur_block = then_l;
                let (_, _, _) = emit_inst_list(
                    then_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor.as_deref_mut(),
                );
                alias_live_branch(s, then_body, then_val, dest, carried, |c| &c.then_val);
                alias_live_tensors(&mut tensor, then_val, dest, carried, |c| &c.then_val);
                return emit_inst_list(
                    suffix,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor,
                );
            }
            if !suffix.is_empty() && then_term && else_term {
                *label_id += 1;
                let id = *label_id;
                let then_l = format!("then{id}");
                let else_l = format!("else{id}");
                let c = i64_operand(cond, &consts);
                s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
                s.push_str(&format!(
                    "  br i1 %ifcond{id}, label %{then_l}, label %{else_l}\n"
                ));
                s.push_str(&format!("{then_l}:\n"));
                let mut then_block = then_l;
                emit_inst_list(
                    then_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut then_block,
                    tensor.as_deref_mut(),
                );
                restore_opt(&mut tensor, &scope);
                s.push_str(&format!("{else_l}:\n"));
                let mut else_block = else_l;
                emit_inst_list(
                    else_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut else_block,
                    tensor.as_deref_mut(),
                );
                return (ret, cur_block.clone(), true);
            }
            let joins_tensor = tensor.as_deref().is_some_and(|te| {
                te.tensor_names.contains(dest) || carried.iter().any(|c| te.tensor_names.contains(&c.dest))
            });
            if !joins_tensor && if_arms_speculatable(then_body, else_body) {
                // Both arms are a few pure operations (`a || b`, `if c then n = n + 1`): run
                // both and pick with `select`, so a data-dependent test is not a branch and
                // the loop around it can still be vectorized.
                *label_id += 1;
                let id = *label_id;
                let c = i64_operand(cond, &consts);
                for body in [then_body, else_body] {
                    emit_inst_list(
                        body,
                        str_globals,
                        user_fns,
                        s,
                        label_id,
                        tmp,
                        cur_block,
                        tensor.as_deref_mut(),
                    );
                }
                let then_consts = const_int_map_from(then_body);
                let else_consts = const_int_map_from(else_body);
                let arm = |v: &String, cs: &HashMap<String, i64>| {
                    if cs.contains_key(v) || v.chars().all(|c| c.is_ascii_digit()) {
                        i64_operand(v, cs)
                    } else {
                        format!("%{v}")
                    }
                };
                s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
                s.push_str(&format!(
                    "  %{dest} = select i1 %ifcond{id}, i64 {}, i64 {}\n",
                    arm(then_val, &then_consts),
                    arm(else_val, &else_consts)
                ));
                for carry in carried {
                    s.push_str(&format!(
                        "  %{} = select i1 %ifcond{id}, i64 {}, i64 {}\n",
                        carry.dest,
                        arm(&carry.then_val, &then_consts),
                        arm(&carry.else_val, &else_consts)
                    ));
                }
                i += 1;
                continue;
            }
            *label_id += 1;
            let id = *label_id;
            let then_l = format!("then{id}");
            let else_l = format!("else{id}");
            let join_l = format!("join{id}");
            let c = i64_operand(cond, &consts);
            s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
            s.push_str(&format!(
                "  br i1 %ifcond{id}, label %{then_l}, label %{else_l}\n"
            ));
            s.push_str(&format!("{then_l}:\n"));
            let mut then_block = then_l.clone();
            let then_consts = const_int_map_from(then_body);
            let (_, _, tt) = emit_inst_list(
                then_body,
                str_globals,
                user_fns,
                s,
                label_id,
                tmp,
                &mut then_block,
                tensor.as_deref_mut(),
            );
            let tv = if then_consts.contains_key(then_val)
                || then_val.chars().all(|c| c.is_ascii_digit())
            {
                i64_operand(then_val, &then_consts)
            } else {
                format!("%{then_val}")
            };
            let mut arms: Vec<TensorArm> = Vec::new();
            if let (Some(te), false) = (tensor.as_deref(), tt) {
                arms.push(end_arm(te, s));
            }
            restore_opt(&mut tensor, &scope);
            if !tt {
                s.push_str(&format!("  br label %{join_l}\n"));
            }
            s.push_str(&format!("{else_l}:\n"));
            let mut else_block = else_l.clone();
            let else_consts = const_int_map_from(else_body);
            let (_, _, et) = emit_inst_list(
                else_body,
                str_globals,
                user_fns,
                s,
                label_id,
                tmp,
                &mut else_block,
                tensor.as_deref_mut(),
            );
            let ev = if else_consts.contains_key(else_val)
                || else_val.chars().all(|c| c.is_ascii_digit())
            {
                i64_operand(else_val, &else_consts)
            } else {
                format!("%{else_val}")
            };
            if let (Some(te), false) = (tensor.as_deref(), et) {
                arms.push(end_arm(te, s));
            }
            if !et {
                s.push_str(&format!("  br label %{join_l}\n"));
            }
            let dests: Vec<String> = std::iter::once(dest).chain(carried.iter().map(|c| &c.dest)).cloned().collect();
            let mut handed: HashMap<(bool, usize), String> = HashMap::new();
            if let (Some(te), Some(scope)) = (tensor.as_deref_mut(), &scope) {
                let live: Vec<bool> = [(true, tt), (false, et)].iter().filter(|(_, term)| !term).map(|(k, _)| *k).collect();
                let values: Vec<Vec<String>> = (0..dests.len())
                    .map(|j| {
                        live.iter()
                            .map(|is_then| match (j, is_then) {
                                (0, true) => then_val.clone(),
                                (0, false) => else_val.clone(),
                                (_, true) => carried[j - 1].then_val.clone(),
                                (_, false) => carried[j - 1].else_val.clone(),
                            })
                            .collect()
                    })
                    .collect();
                for (j, row) in join_arms(te, scope, arms, &dests, &values, s).into_iter().enumerate() {
                    for (k, op) in row.into_iter().enumerate() {
                        if let Some(op) = op {
                            handed.insert((live[k], j), op);
                        }
                    }
                }
            }
            let tv = handed.get(&(true, 0)).cloned().unwrap_or(tv);
            let ev = handed.get(&(false, 0)).cloned().unwrap_or(ev);
            if !tt && !et {
                s.push_str(&format!("{join_l}:\n"));
                s.push_str(&format!(
                    "  %{dest} = phi i64 [ {tv}, %{then_block} ], [ {ev}, %{else_block} ]\n"
                ));
                for (j, carry) in carried.iter().enumerate() {
                    let ct = if let Some(op) = handed.get(&(true, j + 1)) {
                        op.clone()
                    } else if then_consts.contains_key(&carry.then_val)
                        || carry.then_val.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(&carry.then_val, &then_consts)
                    } else {
                        format!("%{}", carry.then_val)
                    };
                    let ce = if let Some(op) = handed.get(&(false, j + 1)) {
                        op.clone()
                    } else if else_consts.contains_key(&carry.else_val)
                        || carry.else_val.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(&carry.else_val, &else_consts)
                    } else {
                        format!("%{}", carry.else_val)
                    };
                    s.push_str(&format!(
                        "  %{} = phi i64 [ {ct}, %{then_block} ], [ {ce}, %{else_block} ]\n",
                        carry.dest
                    ));
                }
                *cur_block = join_l;
            } else if tt && !et {
                s.push_str(&format!("{join_l}:\n"));
                s.push_str(&format!(
                    "  %{dest} = phi i64 [ {ev}, %{else_block} ]\n"
                ));
                for (j, carry) in carried.iter().enumerate() {
                    let ce = if let Some(op) = handed.get(&(false, j + 1)) {
                        op.clone()
                    } else if else_consts.contains_key(&carry.else_val)
                        || carry.else_val.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(&carry.else_val, &else_consts)
                    } else {
                        format!("%{}", carry.else_val)
                    };
                    s.push_str(&format!(
                        "  %{} = phi i64 [ {ce}, %{else_block} ]\n",
                        carry.dest
                    ));
                }
                *cur_block = join_l;
            } else if !tt && et {
                s.push_str(&format!("{join_l}:\n"));
                s.push_str(&format!(
                    "  %{dest} = phi i64 [ {tv}, %{then_block} ]\n"
                ));
                for (j, carry) in carried.iter().enumerate() {
                    let ct = if let Some(op) = handed.get(&(true, j + 1)) {
                        op.clone()
                    } else if then_consts.contains_key(&carry.then_val)
                        || carry.then_val.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(&carry.then_val, &then_consts)
                    } else {
                        format!("%{}", carry.then_val)
                    };
                    s.push_str(&format!(
                        "  %{} = phi i64 [ {ct}, %{then_block} ]\n",
                        carry.dest
                    ));
                }
                *cur_block = join_l;
            }
            if let (Some(te), false) = (tensor.as_deref(), tt && et) {
                emit_joined_ptrs(te, &dests, s);
            }
            i += 1;
            continue;
        }
        let inst = &instructions[i];
        if let Some(te) = tensor.as_deref_mut() {
            match inst {
                IrInst::Aggregate { fields, .. } => fields.iter().for_each(|a| escape_tensor(te, a)),
                IrInst::EnumMake { payload, .. } => payload.iter().for_each(|a| escape_tensor(te, a)),
                IrInst::SretStore { values } => values.iter().for_each(|a| escape_tensor(te, a)),
                IrInst::AnyBox { payload, .. } => escape_tensor(te, payload),
                IrInst::CallSret { func, args, .. } => {
                    release_moved_tensor_args(func, args, &te.opts.fn_sigs, te.ptrs, te.owned);
                }
                _ => {}
            }
        }
        match inst {
            IrInst::ConstInt { dest, value } => {
                s.push_str(&format!("  %{dest} = add i64 0, {value}\n"));
            }
            IrInst::ConstSymbol { dest, name } => emit_ir_const_symbol(s, dest, name),
            IrInst::ConstString { dest, value } => {
                if let Some(g) = str_globals.get(value) {
                    emit_ir_const_string(s, dest, g);
                } else {
                    s.push_str(&format!("  %{dest} = ptrtoint ptr @.site.alloc to i64\n"));
                }
            }
            IrInst::Binary {
                dest,
                op,
                left,
                right,
            } => {
                let l = i64_operand(left, &consts);
                let r = i64_operand(right, &consts);
                match op.as_str() {
                    "add" => s.push_str(&format!("  %{dest} = add i64 {l}, {r}\n")),
                    "sub" => s.push_str(&format!("  %{dest} = sub i64 {l}, {r}\n")),
                    "mul" => s.push_str(&format!("  %{dest} = mul i64 {l}, {r}\n")),
                    "div" => s.push_str(&format!("  %{dest} = sdiv i64 {l}, {r}\n")),
                    "mod" => s.push_str(&format!("  %{dest} = srem i64 {l}, {r}\n")),
                    "band" => s.push_str(&format!("  %{dest} = and i64 {l}, {r}\n")),
                    "bxor" => s.push_str(&format!("  %{dest} = xor i64 {l}, {r}\n")),
                    "bor" => s.push_str(&format!("  %{dest} = or i64 {l}, {r}\n")),
                    "shl" => s.push_str(&format!("  %{dest} = shl i64 {l}, {r}\n")),
                    "shr" => s.push_str(&format!("  %{dest} = ashr i64 {l}, {r}\n")),
                    "eq" => {
                        s.push_str(&format!("  %{dest}_c = icmp eq i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "ne" => {
                        s.push_str(&format!("  %{dest}_c = icmp ne i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "lt" => {
                        s.push_str(&format!("  %{dest}_c = icmp slt i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "le" => {
                        s.push_str(&format!("  %{dest}_c = icmp sle i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "gt" => {
                        s.push_str(&format!("  %{dest}_c = icmp sgt i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "ge" => {
                        s.push_str(&format!("  %{dest}_c = icmp sge i64 {l}, {r}\n"));
                        s.push_str(&format!("  %{dest} = zext i1 %{dest}_c to i64\n"));
                    }
                    "fadd" | "fsub" | "fmul" | "fdiv" | "feq" | "fne" | "flt" | "fle" | "fgt" | "fge"
                    | "fneg" => s.push_str(&float_op_text(dest, op, &l, &r)),
                    "neg" => s.push_str(&format!("  %{dest} = sub i64 0, {l}\n")),
                    "not" => s.push_str(&format!("  %{dest} = call i64 @sal_not(i64 {l})\n")),
                    _ => s.push_str(&format!("  %{dest} = add i64 {l}, 0\n")),
                }
            }
            IrInst::CallSret { dests, func, args } => {
                emit_call_sret(dests, func, args, &consts, s);
            }
            IrInst::SretStore { values } => emit_sret_store(values, &consts, s),
            IrInst::Aggregate {
                dest,
                struct_name,
                fields,
            } => {
                let fused = FUSED_AGG.with(|m| m.borrow().get(dest).cloned());
                if let Some((slots, n)) = fused {
                    for (i, f) in fields.iter().enumerate() {
                        let op = i64_operand(f, &consts);
                        *tmp += 1;
                        let p = format!("fzs{tmp}");
                        s.push_str(&format!(
                            "  %{p} = getelementptr inbounds [{n} x i64], ptr %{slots}, i64 0, i64 {i}\n"
                        ));
                        s.push_str(&format!("  store i64 {op}, ptr %{p}\n"));
                    }
                } else {
                    let ops: Vec<String> = fields.iter().map(|f| i64_operand(f, &consts)).collect();
                    emit_agg_alloc(dest, &ops, s, tmp);
                    EMIT_AGG.with(|a| {
                        a.borrow_mut()
                            .insert(dest.clone(), struct_name.clone());
                    });
                }
            }
            IrInst::Extract {
                dest,
                base,
                field_index,
                ..
            } => {
                let b = i64_operand(base, &consts);
                emit_agg_load(dest, &b, *field_index as usize, s, tmp);
            }
            IrInst::EnumMake {
                dest,
                variant_index,
                payload,
                owned,
                ..
            } => {
                let base: i64 = if payload.is_empty() && *variant_index == 0 {
                    0
                } else {
                    *variant_index as i64 + 1
                };
                let tag = base + ((*owned as i64) << 8);
                if payload.is_empty() {
                    s.push_str(&format!("  %{dest} = add i64 0, {tag}\n"));
                } else {
                    s.push_str(&format!(
                        "  %{dest} = call i64 @sal_enum_new(i64 {tag}, i64 {})\n",
                        payload.len()
                    ));
                    for (i, p) in payload.iter().enumerate() {
                        let pop = i64_operand(p, &consts);
                        *tmp += 1;
                        s.push_str(&format!(
                            "  %em{tmp} = call i64 @sal_enum_set(i64 %{dest}, i64 {i}, i64 {pop})\n"
                        ));
                    }
                }
            }
            IrInst::EnumTag { dest, value } => {
                let v = i64_operand(value, &consts);
                s.push_str(&format!("  %{dest} = call i64 @sal_enum_tag(i64 {v})\n"));
            }
            IrInst::EnumField { dest, value, index } => {
                let v = i64_operand(value, &consts);
                s.push_str(&format!(
                    "  %{dest} = call i64 @sal_enum_field(i64 {v}, i64 {index})\n"
                ));
            }
            IrInst::ConstFloat { dest, value } => {
                if let Some(te) = tensor.as_deref_mut() {
                    s.push_str(&format!("  ; float const %{dest} = {value}\n"));
                    let _ = te;
                }
                // Scalar floats travel as the i64 bit pattern of the f64.
                s.push_str(&format!("  %{dest} = add i64 0, {}\n", (*value).to_bits() as i64));
            }
            IrInst::TensorBroadcast { left, right, .. } => {
                if let Some(te) = tensor.as_deref_mut() {
                    ensure_tensor_ptr(te, left, s);
                    ensure_tensor_ptr(te, right, s);
                    emit_one_tensor_broadcast(
                        te.opts, s, te.uid, te.ptrs, te.buf_bytes, te.owned, te.info, inst,
                    );
                }
            }
            IrInst::TensorBin {
                dest,
                op,
                elem,
                place,
                left,
                right,
                len,
                right_scalar,
            } => {
                if let Some(te) = tensor.as_deref_mut() {
                    ensure_tensor_ptr(te, left, s);
                    if !*right_scalar {
                        ensure_tensor_ptr(te, right, s);
                    }
                    emit_one_tensor_bin(
                        te.opts,
                        s,
                        te.uid,
                        te.ptrs,
                        te.buf_bytes,
                        te.owned,
                        te.consts,
                        te.floats,
                        dest,
                        op,
                        place,
                        left,
                        right,
                        len,
                        *right_scalar,
                        *elem,
                    );
                }
            }
            IrInst::TensorUnary {
                dest,
                op,
                elem,
                place,
                input,
                len,
            } => {
                if let Some(te) = tensor.as_deref_mut() {
                    ensure_tensor_ptr(te, input, s);
                    emit_one_tensor_unary(
                        te.opts,
                        s,
                        te.uid,
                        te.ptrs,
                        te.buf_bytes,
                        te.owned,
                        te.consts,
                        dest,
                        op,
                        place,
                        input,
                        len,
                        *elem,
                    );
                }
            }
            IrInst::AnyBox {
                dest,
                vtable,
                payload,
                drop_slot,
            } => {
                let vt = format!("@{vtable}");
                let pl = i64_operand(payload, &consts);
                s.push_str(&format!(
                    "  %{dest} = call i64 @sal_any_box(i64 ptrtoint (ptr {vt} to i64), i64 {drop_slot}, i64 {pl})\n"
                ));
            }
            IrInst::AnyCall {
                dest,
                receiver,
                slot,
                args,
            } => {
                let recv = i64_operand(receiver, &consts);
                let n = args.len();
                let a0 = args.first().map(|x| i64_operand(x, &consts)).unwrap_or_else(|| "0".into());
                let a1 = args.get(1).map(|x| i64_operand(x, &consts)).unwrap_or_else(|| "0".into());
                let a2 = args.get(2).map(|x| i64_operand(x, &consts)).unwrap_or_else(|| "0".into());
                let a3 = args.get(3).map(|x| i64_operand(x, &consts)).unwrap_or_else(|| "0".into());
                if let Some(d) = dest {
                    s.push_str(&format!(
                        "  %{d} = call i64 @sal_any_call(i64 {recv}, i64 {slot}, i64 {n}, i64 {a0}, i64 {a1}, i64 {a2}, i64 {a3})\n"
                    ));
                } else {
                    s.push_str(&format!(
                        "  call i64 @sal_any_call(i64 {recv}, i64 {slot}, i64 {n}, i64 {a0}, i64 {a1}, i64 {a2}, i64 {a3})\n"
                    ));
                }
            }
            IrInst::Call { dest, func, args } => {
                if crate::ir::is_fixed_array_op(func) {
                    emit_fixed_int_array_call(dest.as_deref(), func, args, &consts, s, tmp, label_id, cur_block);
                    i += 1;
                    continue;
                }
                if let Some(te) = tensor.as_deref_mut() {
                    if emit_tensor_call(te, func, args, dest.as_deref(), str_globals, s) {
                        leave_to_ir(te, dest.as_deref());
                        i += 1;
                        continue;
                    }
                    if !user_fns.contains_key(func) && !lends_tensors(func) {
                        args.iter().for_each(|a| escape_tensor(te, a));
                    }
                }
                let fused_push = func == "sal_list_push"
                    && args
                        .get(1)
                        .is_some_and(|v| FUSED_AGG.with(|m| m.borrow().contains_key(v)));
                if func == "sal_list_push" && !fused_push && !EMIT_INSTRUMENT.with(|f| f.get()) {
                    emit_inline_list_push(
                        dest.as_deref(),
                        args,
                        &consts,
                        s,
                        tmp,
                        label_id,
                        cur_block,
                    );
                } else if func == "sal_list_set" && !EMIT_INSTRUMENT.with(|f| f.get()) {
                    emit_inline_list_set(
                        dest.as_deref(),
                        args,
                        &consts,
                        s,
                        tmp,
                        label_id,
                        cur_block,
                    );
                } else if func == "sal_list_get"
                    && dest.is_some()
                    && !EMIT_INSTRUMENT.with(|f| f.get())
                {
                    emit_inline_list_get(
                        dest.as_deref().unwrap_or_default(),
                        args,
                        &consts,
                        s,
                        tmp,
                        label_id,
                        cur_block,
                    );
                } else if let Some(te) = tensor.as_deref_mut() {
                    release_moved_tensor_args(func, args, &te.opts.fn_sigs, te.ptrs, te.owned);
                    emit_runtime_or_user_call(
                        dest.as_deref(),
                        func,
                        args,
                        &consts,
                        str_globals,
                        user_fns,
                        s,
                        tmp,
                        false,
                        Some(te.ptrs),
                        Some(te.uid),
                    );
                    own_returned_tensor(te, func, dest.as_deref());
                } else {
                    emit_runtime_or_user_call(
                        dest.as_deref(),
                        func,
                        args,
                        &consts,
                        str_globals,
                        user_fns,
                        s,
                        tmp,
                        false,
                        None,
                        None,
                    );
                }
            }
            IrInst::PlaceCopy {
                dest,
                from,
                to_place,
            } => {
                if let Some(te) = tensor.as_deref_mut() {
                    ensure_tensor_ptr(te, from, s);
                    let place_i = place_to_i32(to_place);
                    let mut nbytes = te
                        .buf_bytes
                        .get(from)
                        .copied()
                        .or_else(|| te.buf_bytes.get(dest).copied())
                        .unwrap_or(0);
                    if nbytes == 0 {
                        let dim = format!("{from}_d0");
                        if let Some(len) = te.consts.get(&dim) {
                            nbytes = (*len as u64).saturating_mul(4);
                        }
                    }
                    if let Some(p) = te.ptrs.get(from).cloned() {
                        if nbytes > 0 {
                            *te.uid += 1;
                            let dst = format!("pcopy_{}", te.uid);
                            s.push_str(&format!(
                                "  %{dst} = call ptr @sal_place_copy(ptr %{p}, i64 {nbytes}, i32 {place_i})\n"
                            ));
                            if te.opts.instrument {
                                s.push_str(&format!(
                                    "  call void @sal_instrument_alloc(ptr %{dst}, i64 {nbytes}, i32 {place_i}, ptr @.site.access)\n"
                                ));
                            }
                            free_moved_source(te, from, &p, s);
                            te.ptrs.insert(dest.clone(), dst.clone());
                            te.buf_bytes.insert(dest.clone(), nbytes);
                            te.owned.push(dst);
                        } else {
                            *te.uid += 1;
                            let dst = format!("pmove_{}", te.uid);
                            emit_place_move(te.opts, &p, &dst, place_i, s);
                            take_moved_tensor(te.ptrs, te.owned, &p, dest, &dst);
                        }
                        s.push_str(&format!(
                            "  %{dest} = ptrtoint ptr {} to i64\n",
                            te.ptrs
                                .get(dest)
                                .map(|x| format!("%{x}"))
                                .unwrap_or_else(|| "null".into())
                        ));
                    }
                }
            }
            IrInst::TensorRebind { dest, src } => {
                if let Some(te) = tensor.as_deref_mut() {
                    ensure_tensor_ptr(te, src, s);
                    if let Some(p) = te.ptrs.get(src).cloned() {
                        te.ptrs.insert(dest.clone(), p.clone());
                        s.push_str(&format!("  %{dest} = ptrtoint ptr %{p} to i64\n"));
                    } else {
                        s.push_str(&format!("  %{dest} = add i64 0, 0\n"));
                    }
                }
            }
            IrInst::Drop { name } => {
                if let Some(te) = tensor.as_deref_mut() {
                    if let Some(p) = te.ptrs.get(name).cloned() {
                        emit_free(te.opts, &p, s);
                        te.owned.retain(|x| x != &p);
                    }
                }
            }
            IrInst::KernelGrid {
                place,
                index_names,
                bounds,
                body,
                tail,
                dest,
            } => {
                let place_i = place_to_i32(place);
                if !place_i.is_cpu() {
                    s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
                }
                let kconsts = consts.clone();
                emit_kernel_grid_body(
                    s,
                    tmp,
                    index_names,
                    bounds,
                    body,
                    tail,
                    dest,
                    &kconsts,
                    str_globals,
                );
            }
            IrInst::Switch {
                scrut,
                arms,
                default_body,
                default_val,
                dest,
            } => {
                *label_id += 1;
                let id = *label_id;
                let scrut_op = i64_operand(scrut, &consts);
                *tmp += 1;
                let tag = format!("swtag{tmp}");
                s.push_str(&format!("  %{tag} = call i64 @sal_enum_tag(i64 {scrut_op})\n"));
                let join = format!("swjoin{id}");
                let def_l = format!("swdef{id}");
                s.push_str(&format!("  switch i64 %{tag}, label %{def_l} [\n"));
                for (i, arm) in arms.iter().enumerate() {
                    s.push_str(&format!("    i64 {}, label %sw{id}_{i}\n", arm.tag));
                }
                s.push_str("  ]\n");
                let mut incoming: Vec<(String, String)> = Vec::new();
                let scope = tensor.as_deref().map(open_scope);
                let mut ends: Vec<TensorArm> = Vec::new();
                let mut values: Vec<String> = Vec::new();
                for (i, arm) in arms.iter().enumerate() {
                    let lab = format!("sw{id}_{i}");
                    s.push_str(&format!("{lab}:\n"));
                    let mut block = lab.clone();
                    let (_, _, term) = emit_inst_list(
                        &arm.body,
                        str_globals,
                        user_fns,
                        s,
                        label_id,
                        tmp,
                        &mut block,
                        tensor.as_deref_mut(),
                    );
                    // An arm that returns does not reach the join: no edge, no phi entry
                    // (its value is never defined).
                    if let (Some(te), false) = (tensor.as_deref(), term) {
                        ends.push(end_arm(te, s));
                        values.push(arm.value.clone());
                    }
                    restore_opt(&mut tensor, &scope);
                    if term {
                        continue;
                    }
                    let arm_consts = const_int_map_from(&arm.body);
                    let v = if arm_consts.contains_key(&arm.value)
                        || arm.value.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(&arm.value, &arm_consts)
                    } else {
                        format!("%{}", arm.value)
                    };
                    s.push_str(&format!("  br label %{join}\n"));
                    incoming.push((v, block));
                }
                s.push_str(&format!("{def_l}:\n"));
                let mut def_block = def_l.clone();
                let (_, _, def_term) = emit_inst_list(
                    default_body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut def_block,
                    tensor.as_deref_mut(),
                );
                if let (Some(te), false) = (tensor.as_deref(), def_term) {
                    ends.push(end_arm(te, s));
                    values.push(default_val.clone());
                }
                restore_opt(&mut tensor, &scope);
                if !def_term {
                    let def_consts = const_int_map_from(default_body);
                    let dv = if def_consts.contains_key(default_val)
                        || default_val.chars().all(|c| c.is_ascii_digit())
                    {
                        i64_operand(default_val, &def_consts)
                    } else {
                        format!("%{default_val}")
                    };
                    s.push_str(&format!("  br label %{join}\n"));
                    incoming.push((dv, def_block));
                }
                let dests = [dest.clone()];
                if let (Some(te), Some(scope), false) = (tensor.as_deref_mut(), &scope, ends.is_empty()) {
                    let copies = join_arms(te, scope, ends, &dests, &[values], s);
                    for (k, op) in copies.into_iter().flatten().enumerate() {
                        if let Some(op) = op {
                            incoming[k].0 = op;
                        }
                    }
                }
                s.push_str(&format!("{join}:\n"));
                if incoming.is_empty() {
                    // Every arm returns: the join is unreachable, but what follows the
                    // `match` is still emitted after it and may name its value.
                    s.push_str(&format!("  %{dest} = add i64 0, 0\n"));
                } else {
                    let phi = incoming
                        .iter()
                        .map(|(v, b)| format!("[ {v}, %{b} ]"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    s.push_str(&format!("  %{dest} = phi i64 {phi}\n"));
                    if let Some(te) = tensor.as_deref() {
                        emit_joined_ptrs(te, &dests, s);
                    }
                }
                *cur_block = join;
            }
            IrInst::While {
                cond_insts,
                cond,
                body,
                carried,
            } => {
                if emit_repeated_append(inst, str_globals, s) {
                    i += 1;
                    continue;
                }
                *label_id += 1;
                let id = *label_id;
                let head = format!("wh{id}");
                let body_l = format!("wb{id}");
                let latch = format!("wl{id}");
                let end_l = format!("we{id}");
                let pred = cur_block.clone();
                let mut before = tensor.as_deref().map(open_scope);
                let vars = tensor.as_deref_mut().map(|te| open_loop_tensors(te, carried, body)).unwrap_or_default();
                if let (Some(te), Some(before)) = (tensor.as_deref(), before.as_mut()) {
                    before.owned.retain(|p| te.owned.contains(p));
                }
                let turn = tensor.as_deref().map(open_scope);
                let pre_at = s.len();
                s.push_str(&format!("  br label %{head}\n"));
                s.push_str(&format!("{head}:\n"));
                let phi_at = s.len();
                let mut head_block = head.clone();
                emit_inst_list(
                    cond_insts,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut head_block,
                    tensor.as_deref_mut(),
                );
                if let (Some(te), Some(turn)) = (tensor.as_deref_mut(), &turn) {
                    for p in te.owned.iter().filter(|p| !turn.owned.contains(p)) {
                        emit_free(te.opts, p, s);
                    }
                    restore_scope(te, turn);
                }
                let cconsts = const_int_map_from(cond_insts);
                let c = i64_operand(cond, &cconsts);
                s.push_str(&format!("  %whc{id} = icmp ne i64 {c}, 0\n"));
                s.push_str(&format!(
                    "  br i1 %whc{id}, label %{body_l}, label %{end_l}\n"
                ));
                s.push_str(&format!("{body_l}:\n"));
                let mut body_block = body_l.clone();
                let body = insts_through_return(body);
                let (_, _, body_term) = emit_inst_list(
                    body,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    &mut body_block,
                    tensor.as_deref_mut(),
                );
                let mut updated: Vec<String> =
                    carried.iter().map(|c| i64_operand(&c.updated, &HashMap::new())).collect();
                let mut incoming: Vec<String> =
                    carried.iter().map(|c| i64_operand(&c.incoming, &HashMap::new())).collect();
                if let (Some(te), Some(turn), false) = (tensor.as_deref_mut(), &turn, body_term) {
                    end_turn(te, turn, &vars, carried, &mut updated, s);
                }
                if !body_term {
                    s.push_str(&format!("  br label %{latch}\n"));
                }
                s.push_str(&format!("{latch}:\n"));
                s.push_str(&format!("  br label %{head}\n"));
                s.push_str(&format!("{end_l}:\n"));
                let mut pre = String::new();
                if let (Some(te), Some(before)) = (tensor.as_deref_mut(), &before) {
                    end_loop(te, before, &vars, carried, &mut incoming, &mut pre);
                }
                let mut phis = String::new();
                for (j, carry) in carried.iter().enumerate() {
                    phis.push_str(&format!(
                        "  %{} = phi i64 [ {}, %{pred} ], [ {}, %{latch} ]\n",
                        carry.dest, incoming[j], updated[j]
                    ));
                }
                for (j, p) in &vars {
                    phis.push_str(&format!("  %{p} = inttoptr i64 %{} to ptr\n", carried[*j].dest));
                }
                s.insert_str(phi_at, &phis);
                s.insert_str(pre_at, &pre);
                *cur_block = end_l;
            }
            IrInst::Return { .. } | IrInst::If { .. } => unreachable!("handled above"),
        }
        if let Some(te) = tensor.as_deref_mut() {
            match inst {
                IrInst::TensorBin { dest, .. } | IrInst::TensorBroadcast { dest, .. } | IrInst::TensorUnary { dest, .. }
                | IrInst::PlaceCopy { dest, .. } | IrInst::TensorRebind { dest, .. } => leave_to_ir(te, Some(dest)),
                _ => {}
            }
        }
        i += 1;
    }
    (ret, cur_block.clone(), false)
}

/// Names the values of the branch that falls through as the `if`'s result and carried
/// variables, when the other branch returns and no join block exists.
fn alias_live_branch(
    s: &mut String,
    body: &[IrInst],
    val: &str,
    dest: &str,
    carried: &[crate::ir::IfCarry],
    pick: impl Fn(&crate::ir::IfCarry) -> &str,
) {
    let consts = const_int_map_from(body);
    let operand = |v: &str| {
        if consts.contains_key(v) || v.chars().all(|c| c.is_ascii_digit()) {
            i64_operand(v, &consts)
        } else {
            format!("%{v}")
        }
    };
    if !val.is_empty() {
        s.push_str(&format!("  %{dest} = add i64 0, {}\n", operand(val)));
    }
    for carry in carried {
        s.push_str(&format!("  %{} = add i64 0, {}\n", carry.dest, operand(pick(carry))));
    }
}

fn const_int_map_from(instructions: &[IrInst]) -> HashMap<String, i64> {
    let mut m = HashMap::new();
    for inst in instructions {
        if let IrInst::ConstInt { dest, value } = inst {
            m.insert(dest.clone(), *value);
        }
    }
    m
}

/// Marks the struct values of `instructions` that are built only to be stored in a list (an
/// `Aggregate` immediately followed by `sal_list_push` or `sal_list_set` of that value): LLVM
/// can store the fields straight into an alloca and call `sal_list_push_flat` /
/// `sal_list_set_flat`, so no box is allocated.
fn collect_fused_aggs(instructions: &[IrInst], out: &mut HashMap<String, (String, usize)>) {
    for w in instructions.windows(2) {
        let IrInst::Aggregate { dest, fields, .. } = &w[0] else {
            continue;
        };
        let IrInst::Call { func, args, .. } = &w[1] else {
            continue;
        };
        let stored = match func.as_str() {
            "sal_list_push" => args.get(1),
            "sal_list_set" => args.get(2),
            _ => None,
        };
        if stored.is_some_and(|a| a == dest) {
            out.insert(dest.clone(), (format!("fz_{dest}"), fields.len()));
        }
    }
    for inst in instructions {
        match inst {
            IrInst::If {
                then_body,
                else_body,
                ..
            } => {
                collect_fused_aggs(then_body, out);
                collect_fused_aggs(else_body, out);
            }
            IrInst::While { body, .. } => collect_fused_aggs(body, out),
            _ => {}
        }
    }
}

/// How a list keeps its elements, read from its descriptor (`sal_list_new_desc`).
#[derive(Clone, Copy, PartialEq, Debug)]
enum ListShape {
    /// One i64 per element (`i`, `s`, `E`).
    Word,
    /// One byte per element (`b`, a `List[Bool]`).
    Byte,
    /// `n` i64 slots per element, inline (`S(..)`).
    Flat(usize),
}

/// A list whose descriptor the emitter saw: `plain` when overwriting or dropping an element
/// releases nothing (Copy scalars, or a flat struct of them) and no glue was set.
#[derive(Clone, Copy, Debug)]
struct KnownList {
    shape: ListShape,
    plain: bool,
}

/// The shape of a list descriptor (`+` marks ownership and does not change the layout).
fn known_list_of_desc(desc: &str) -> Option<KnownList> {
    let d = desc.strip_prefix('+').unwrap_or(desc);
    match d {
        "i" => return Some(KnownList { shape: ListShape::Word, plain: true }),
        "b" => return Some(KnownList { shape: ListShape::Byte, plain: true }),
        "s" | "E" => return Some(KnownList { shape: ListShape::Word, plain: false }),
        _ => {}
    }
    let body = d.strip_prefix("S(")?;
    // Count the top-level fields: a nested `S(..)` is one boxed slot.
    let (mut n, mut depth, mut plain) = (0usize, 0usize, true);
    for c in body.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => {
                return (n > 0).then_some(KnownList { shape: ListShape::Flat(n), plain });
            }
            ')' => depth -= 1,
            _ if depth > 0 => {}
            'i' => n += 1,
            's' | 'E' | 'S' | 'b' => {
                n += 1;
                plain = false;
            }
            _ => return None,
        }
    }
    None
}

/// Lists created in `instructions` (`sal_list_new_desc` of a constant descriptor). A list
/// that later gets element glue (`sal_list_set_drop`) is not plain.
fn collect_known_lists(instructions: &[IrInst], out: &mut HashMap<String, KnownList>) {
    fn walk(
        insts: &[IrInst],
        strs: &mut HashMap<String, String>,
        out: &mut HashMap<String, KnownList>,
        glued: &mut Vec<String>,
    ) {
        for inst in insts {
            match inst {
                IrInst::ConstString { dest, value } => {
                    strs.insert(dest.clone(), value.clone());
                }
                IrInst::Call { dest: Some(d), func, args } if func == "sal_list_new_desc" => {
                    if let Some(k) = args
                        .first()
                        .and_then(|a| strs.get(a))
                        .and_then(|v| known_list_of_desc(v))
                    {
                        out.insert(d.clone(), k);
                    }
                }
                IrInst::Call { func, args, .. } if func == "sal_list_set_drop" => {
                    glued.extend(args.first().cloned());
                }
                IrInst::If { then_body, else_body, .. } => {
                    walk(then_body, strs, out, glued);
                    walk(else_body, strs, out, glued);
                }
                IrInst::While { cond_insts, body, .. } => {
                    walk(cond_insts, strs, out, glued);
                    walk(body, strs, out, glued);
                }
                _ => {}
            }
        }
    }
    let mut strs = HashMap::new();
    let mut glued = Vec::new();
    walk(instructions, &mut strs, out, &mut glued);
    for g in glued {
        if let Some(k) = out.get_mut(&g) {
            k.plain = false;
        }
    }
}

fn known_list(name: &str) -> Option<KnownList> {
    KNOWN_LISTS.with(|m| m.borrow().get(name).copied())
}

/// Reserves the alloca of each struct built only to be stored in a list (see
/// `collect_fused_aggs`) and publishes them for the `Aggregate` and list-call emitters.
/// Must sit in the entry block; `FUSED_AGG` is cleared when the function ends.
/// Allocate a slot for each lexical declaration, not each execution of it.
fn emit_fixed_array_slots(instructions: &[IrInst], s: &mut String) {
    for inst in instructions {
        match inst {
            IrInst::Call { dest: Some(d), func, args } if func == crate::ir::ARRAY_I64_INIT || func == crate::ir::ARRAY_STRING_RESERVE => {
                let n: u64 = args[0].parse().expect("static Array length");
                if func == crate::ir::ARRAY_STRING_RESERVE {
                    assert_eq!(args.len(), 1);
                } else {
                    assert_eq!(u64::try_from(args.len() - 1).ok(), Some(n));
                }
                assert!(crate::layout::fixed_array_layout(8, 8, n, i64::MAX as u64).is_some());
                if n != 0 {
                    s.push_str(&format!("  %sal_arr_storage_{d} = alloca [{n} x i64], align 8\n"));
                }
            }
            IrInst::If { then_body, else_body, .. } => {
                emit_fixed_array_slots(then_body, s);
                emit_fixed_array_slots(else_body, s);
            }
            IrInst::While { cond_insts, body, .. } => {
                emit_fixed_array_slots(cond_insts, s);
                emit_fixed_array_slots(body, s);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { emit_fixed_array_slots(&arm.body, s); }
                emit_fixed_array_slots(default_body, s);
            }
            _ => {}
        }
    }
}

fn begin_fused_aggs(f: &IrFunction, sig: Option<&crate::scalarize::FnSig>, s: &mut String) {
    emit_fixed_array_slots(&f.instructions, s);
    let mut fused = HashMap::new();
    collect_fused_aggs(&f.instructions, &mut fused);
    let mut slots: Vec<_> = fused.values().collect();
    slots.sort();
    for (name, n) in slots {
        s.push_str(&format!("  %{name} = alloca [{n} x i64]\n"));
    }
    FUSED_AGG.with(|m| *m.borrow_mut() = fused);
    let mut known = HashMap::new();
    for name in sig.map(|g| g.word_list_params.as_slice()).unwrap_or_default() {
        if f.params.contains(name) {
            known.insert(name.clone(), KnownList { shape: ListShape::Word, plain: true });
        }
    }
    collect_known_lists(&f.instructions, &mut known);
    KNOWN_LISTS.with(|m| *m.borrow_mut() = known);
}

fn emit_general_fn(
    f: &IrFunction,
    opts: &LlvmOptions,
    tensors: &HashMap<String, HostTensor>,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    struct_defs: &HashMap<String, StructDef>,
    s: &mut String,
) {
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| param_decl(p))
        .collect();
    s.push_str(&format!(
        "define i64 @{}({}) {{\n",
        llsym(&f.name),
        params.join(", ")
    ));
    s.push_str("sal.entry:\n");
    begin_fused_aggs(f, opts.fn_sigs.get(&f.name), s);
    emit_layout_scope(struct_defs, || {
        let (mut consts, floats) = all_consts(f);
        let mut ptrs = HashMap::new();
        let mut buf_bytes = HashMap::new();
        let mut owned = Vec::new();
        let mut uid = 0u32;
        let mut info = BufInfo::default();
        let buffers = insts_use_buffers(&f.instructions);
        let mut ir_freed = HashSet::new();
        collect_tensor_frees(&f.instructions, &mut ir_freed);
        let tensor_names = if buffers { tensor_value_names(f, opts) } else { HashSet::new() };
        if fn_has_tensor_ops(f) {
            seed_tensor_ptrs_for_fn(
                f,
                tensors,
                s,
                &mut ptrs,
                &mut uid,
                &mut consts,
            );
        }
        if buffers {
            emit_tensor_params(f, opts, true, &ptrs, &mut info, &consts, s);
        }
        let mut tctx = if fn_has_tensor_ops(f) {
            Some(TensorEmitCtx {
                f,
                tensors,
                info: &mut info,
                regions: false,
                ir_freed: &ir_freed,
                tensor_names: &tensor_names,
                opts,
                ptrs: &mut ptrs,
                buf_bytes: &mut buf_bytes,
                owned: &mut owned,
                consts: &consts,
                floats: &floats,
                uid: &mut uid,
            })
        } else {
            None
        };
        let mut label_id = 0u32;
        let mut tmp = 0u32;
        let mut cur_block = "sal.entry".to_string();
        if let Some(IrInst::Return { value }) = f.instructions.last() {
            let prefix = &f.instructions[..f.instructions.len() - 1];
            if buffers {
                // A tensor fn releases the buffers it allocated for its temporaries (`v * 2.0` of
                // `v * 2.0 + v`) before it returns, as `emit_host_tensor_fn` does.
                let (_, _, term) = emit_inst_list(
                    prefix,
                    str_globals,
                    user_fns,
                    s,
                    &mut label_id,
                    &mut tmp,
                    &mut cur_block,
                    tctx.as_mut(),
                );
                if !term {
                    if let Some(te) = &tctx {
                        free_before_return(te, value, s);
                    }
                    let op = i64_operand(value, &const_int_map_from(prefix));
                    s.push_str(&format!("  ret i64 {op}\n"));
                }
            } else {
                emit_value_as_return(
                    prefix,
                    value,
                    str_globals,
                    user_fns,
                    s,
                    &mut label_id,
                    &mut tmp,
                    &mut cur_block,
                    tctx.as_mut(),
                );
            }
        } else {
            let ret = emit_body_insts(f, str_globals, user_fns, s, tctx.as_mut());
            s.push_str(&format!("  ret i64 {ret}\n"));
        }
    });
    FUSED_AGG.with(|m| m.borrow_mut().clear());
    KNOWN_LISTS.with(|m| m.borrow_mut().clear());
    s.push_str("}\n");
}

/// Emit `body` and return `val` from every path. A trailing call or `if` becomes
/// a tail call so the recursive loops of the self-hosted compiler are jumps.
fn emit_value_as_return(
    body: &[IrInst],
    val: &str,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
    label_id: &mut u32,
    tmp: &mut u32,
    cur_block: &mut String,
    mut tensor: Option<&mut TensorEmitCtx<'_>>,
) {
    if let Some(IrInst::If {
        cond,
        then_body,
        else_body,
        then_val,
        else_val,
        dest,
        carried: _,
    }) = body.last()
    {
        if dest == val {
            let prefix = &body[..body.len() - 1];
            if !prefix.is_empty() {
                emit_inst_list(
                    prefix,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor.as_deref_mut(),
                );
            }
            emit_if_as_return(
                cond,
                then_body,
                else_body,
                then_val,
                else_val,
                str_globals,
                user_fns,
                s,
                label_id,
                tmp,
                cur_block,
                tensor,
            );
            return;
        }
    }
    if let Some(IrInst::Call {
        dest: Some(d),
        func,
        args,
    }) = body.last()
    {
        if d == val && user_fns.contains_key(func) {
            let prefix = &body[..body.len() - 1];
            if !prefix.is_empty() {
                emit_inst_list(
                    prefix,
                    str_globals,
                    user_fns,
                    s,
                    label_id,
                    tmp,
                    cur_block,
                    tensor.as_deref_mut(),
                );
            }
            let consts = const_int_map_from(body);
            if let Some(te) = tensor.as_deref_mut() {
                release_moved_tensor_args(func, args, &te.opts.fn_sigs, te.ptrs, te.owned);
                emit_runtime_or_user_call(
                    Some(d),
                    func,
                    args,
                    &consts,
                    str_globals,
                    user_fns,
                    s,
                    tmp,
                    true,
                    Some(te.ptrs),
                    Some(te.uid),
                );
            } else {
                emit_runtime_or_user_call(
                    Some(d),
                    func,
                    args,
                    &consts,
                    str_globals,
                    user_fns,
                    s,
                    tmp,
                    true,
                    None,
                    None,
                );
            }
            s.push_str(&format!("  ret i64 %{d}\n"));
            return;
        }
    }
    if !body.is_empty() {
        let (_, _, term) = emit_inst_list(
            body,
            str_globals,
            user_fns,
            s,
            label_id,
            tmp,
            cur_block,
            tensor.as_deref_mut(),
        );
        if term {
            return;
        }
    }
    let consts = const_int_map_from(body);
    let op = i64_operand(val, &consts);
    s.push_str(&format!("  ret i64 {op}\n"));
}

fn emit_if_as_return(
    cond: &str,
    then_body: &[IrInst],
    else_body: &[IrInst],
    then_val: &str,
    else_val: &str,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
    label_id: &mut u32,
    tmp: &mut u32,
    cur_block: &mut String,
    mut tensor: Option<&mut TensorEmitCtx<'_>>,
) {
    *label_id += 1;
    let id = *label_id;
    let then_l = format!("then{id}");
    let else_l = format!("else{id}");
    let consts = const_int_map_from(&[]);
    let c = i64_operand(cond, &consts);
    s.push_str(&format!("  %ifcond{id} = icmp ne i64 {c}, 0\n"));
    s.push_str(&format!(
        "  br i1 %ifcond{id}, label %{then_l}, label %{else_l}\n"
    ));
    s.push_str(&format!("{then_l}:\n"));
    let mut then_block = then_l.clone();
    emit_value_as_return(
        then_body,
        then_val,
        str_globals,
        user_fns,
        s,
        label_id,
        tmp,
        &mut then_block,
        tensor.as_deref_mut(),
    );
    s.push_str(&format!("{else_l}:\n"));
    let mut else_block = else_l;
    emit_value_as_return(
        else_body,
        else_val,
        str_globals,
        user_fns,
        s,
        label_id,
        tmp,
        &mut else_block,
        tensor,
    );
    *cur_block = format!("join{id}");
}

/// LLVM symbol of a Sal function. User code must not define libc names such as
/// `getenv` or `read`: the runtime links against libc and would call itself.
fn llsym(name: &str) -> String {
    if name == "main" {
        name.to_string()
    } else {
        format!("sal_u_{name}")
    }
}

fn emit_main_general(
    f: &IrFunction,
    opts: &LlvmOptions,
    tensors: &HashMap<String, HostTensor>,
    str_globals: &HashMap<String, StrLitGlobal>,
    user_fns: &HashMap<String, &IrFunction>,
    s: &mut String,
) {
    emit_main_header(opts, s);
    s.push_str("sal.entry:\n");
    begin_fused_aggs(f, opts.fn_sigs.get(&f.name), s);
    s.push_str("  call void @sal_runtime_init(i64 %argc, ptr %argv)\n");
    if opts.instrument {
        s.push_str("  call void @sal_instrument_init()\n");
    }
    let (mut consts, floats) = all_consts(f);
    let mut info = BufInfo::default();
    let mut ir_freed = HashSet::new();
    collect_tensor_frees(&f.instructions, &mut ir_freed);
    let mut ptrs = HashMap::new();
    let mut buf_bytes = HashMap::new();
    let mut owned = Vec::new();
    let mut uid = 0u32;
    // A literal passed straight to a call has no tensor instruction. Keep the
    // context that tracks its buffer so release_moved_tensor_args sees the call.
    let needs_tensor_emit = fn_has_tensor_ops(f);
    let tensor_names = if needs_tensor_emit { tensor_value_names(f, opts) } else { HashSet::new() };
    if needs_tensor_emit {
        seed_tensor_ptrs_for_fn(
            f,
            tensors,
            s,
            &mut ptrs,
            &mut uid,
            &mut consts,
        );
    }
    let mut tctx = if needs_tensor_emit {
        Some(TensorEmitCtx {
            f,
            tensors,
            info: &mut info,
            regions: false,
            ir_freed: &ir_freed,
            tensor_names: &tensor_names,
            opts,
            ptrs: &mut ptrs,
            buf_bytes: &mut buf_bytes,
            owned: &mut owned,
            consts: &consts,
            floats: &floats,
            uid: &mut uid,
        })
    } else {
        None
    };
    let mut label_id = 0u32;
    let mut tmp = 0u32;
    let mut cur_block = "sal.entry".to_string();
    if let Some(IrInst::Return { value }) = f.instructions.last() {
        let prefix = &f.instructions[..f.instructions.len() - 1];
        let (_, _, term) = emit_inst_list(
            prefix,
            str_globals,
            user_fns,
            s,
            &mut label_id,
            &mut tmp,
            &mut cur_block,
            tctx.as_mut(),
        );
        if let (Some(te), false) = (&tctx, term) {
            free_before_return(te, value, s);
        }
        if opts.instrument {
            s.push_str("  call void @sal_instrument_shutdown()\n");
        }
        if !term {
            let consts = const_int_map(f);
            let op = i64_operand(value, &consts);
            s.push_str(&format!("  ret i64 {op}\n"));
        }
    } else {
        let ret = emit_body_insts(f, str_globals, user_fns, s, tctx.as_mut());
        if opts.instrument {
            s.push_str("  call void @sal_instrument_shutdown()\n");
        }
        s.push_str(&format!("  ret i64 {ret}\n"));
    }
    FUSED_AGG.with(|m| m.borrow_mut().clear());
    KNOWN_LISTS.with(|m| m.borrow_mut().clear());
    s.push_str("}\n");
}

fn collect_tensor_frees(insts: &[IrInst], out: &mut HashSet<String>) {
    for inst in insts {
        match inst {
            // The glue of a struct whose only field is a tensor takes the tensor itself.
            IrInst::Call { func, args, .. } if func == "sal_tensor_free" || func.starts_with("drop.") => {
                out.extend(args.first().cloned())
            }
            IrInst::Drop { name } => {
                out.insert(name.clone());
            }
            IrInst::If { then_body, else_body, .. } => {
                collect_tensor_frees(then_body, out);
                collect_tensor_frees(else_body, out);
            }
            IrInst::While { cond_insts, body, .. } => {
                collect_tensor_frees(cond_insts, out);
                collect_tensor_frees(body, out);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms {
                    collect_tensor_frees(&arm.body, out);
                }
                collect_tensor_frees(default_body, out);
            }
            _ => {}
        }
    }
}

fn emit_kernel_grid_body(
    s: &mut String,
    uid: &mut u32,
    index_names: &[String],
    bounds: &[u64],
    body: &[IrInst],
    tail: &str,
    dest: &str,
    consts: &HashMap<String, i64>,
    str_globals: &HashMap<String, StrLitGlobal>,
) {
    if index_names.len() != bounds.len() {
        s.push_str("  ; kernel grid: index/bounds mismatch\n");
        s.push_str(&format!("  %{dest} = add i64 0, 0\n"));
        return;
    }
    *uid += 1;
    let done = format!("kg_done_{uid}");
    let mut prefix = Vec::new();
    emit_kernel_product(
        s,
        0,
        index_names,
        bounds,
        body,
        tail,
        dest,
        consts,
        str_globals,
        &mut prefix,
    );
    s.push_str(&format!("  br label %{done}\n"));
    s.push_str(&format!("{done}:\n"));
}

fn emit_kernel_product(
    s: &mut String,
    depth: usize,
    index_names: &[String],
    bounds: &[u64],
    body: &[IrInst],
    tail: &str,
    dest: &str,
    consts: &HashMap<String, i64>,
    str_globals: &HashMap<String, StrLitGlobal>,
    prefix: &mut Vec<i64>,
) {
    if depth >= index_names.len() {
        let mut local = consts.clone();
        for (name, val) in index_names.iter().zip(prefix.iter()) {
            local.insert(format!("__{name}"), *val);
        }
        let body_consts = const_int_map_from(body);
        local.extend(body_consts);
        for inst in body {
            match inst {
                IrInst::ConstInt { dest: d, value } => {
                    s.push_str(&format!("  %{d} = add i64 0, {value}\n"));
                }
                IrInst::ConstSymbol { dest: d, name } => emit_ir_const_symbol(s, d, name),
                IrInst::ConstString { dest: d, value } => {
                    if let Some(g) = str_globals.get(value) {
                        emit_ir_const_string(s, d, g);
                    } else {
                        s.push_str(&format!("  %{d} = ptrtoint ptr @.site.alloc to i64\n"));
                    }
                }
                IrInst::Binary {
                    dest: d,
                    op,
                    left,
                    right,
                } => {
                    let l = i64_operand(left, &local);
                    let r = i64_operand(right, &local);
                    match op.as_str() {
                        "add" => s.push_str(&format!("  %{d} = add i64 {l}, {r}\n")),
                        "sub" => s.push_str(&format!("  %{d} = sub i64 {l}, {r}\n")),
                        "mul" => s.push_str(&format!("  %{d} = mul i64 {l}, {r}\n")),
                        "neg" => s.push_str(&format!("  %{d} = sub i64 0, {l}\n")),
                        "not" => s.push_str(&format!("  %{d} = call i64 @sal_not(i64 {l})\n")),
                        _ => s.push_str(&format!("  %{d} = add i64 {l}, 0\n")),
                    }
                }
                _ => {}
            }
        }
        let tv = i64_operand(tail, &local);
        s.push_str(&format!("  %{dest} = add i64 {tv}, 0\n"));
        return;
    }
    let b = bounds[depth];
    for v in 0..b {
        prefix.push(v as i64);
        emit_kernel_product(
            s,
            depth + 1,
            index_names,
            bounds,
            body,
            tail,
            dest,
            consts,
            str_globals,
            prefix,
        );
        prefix.pop();
    }
}

fn tensor_ptr_operand(name: &str, ptrs: &HashMap<String, String>) -> String {
    if let Some(p) = ptrs.get(name) {
        if p == "null" {
            "null".into()
        } else {
            format!("%{p}")
        }
    } else if name.chars().all(|c| c.is_ascii_digit()) {
        name.to_string()
    } else {
        format!("%{name}")
    }
}

fn emit_one_tensor_bin(
    opts: &LlvmOptions,
    s: &mut String,
    uid: &mut u32,
    ptrs: &mut HashMap<String, String>,
    buf_bytes: &mut HashMap<String, u64>,
    owned: &mut Vec<String>,
    consts: &HashMap<String, i64>,
    floats: &HashMap<String, f64>,
    dest: &str,
    op: &str,
    place: &str,
    left: &str,
    right: &str,
    len: &str,
    right_scalar: bool,
    elem: TensorElem,
) {
    if elem != TensorElem::F32 {
        s.push_str("  ; tensor bin skipped: only F32 lowered today\n");
        return;
    }
    let place_i = place_to_i32(place);
    if !place_i.is_cpu() {
        s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
    }
    let len_op = i64_operand(len, consts);
    *uid += 1;
    let out = format!("tbin_{uid}");
    let elem_sz = if is_tensor_cmp_op(op) { 1 } else { 4 };
    s.push_str(&format!("  %{out}_bytes = mul i64 {len_op}, {elem_sz}\n"));
    if opts.instrument {
        s.push_str(&format!(
            "  %{out} = call ptr @sal_instrument_malloc(i64 %{out}_bytes, i32 {place_i}, ptr @.site.access)\n"
        ));
    } else {
        s.push_str(&format!(
            "  %{out} = call ptr @sal_place_malloc(i64 %{out}_bytes, i32 {place_i})\n"
        ));
    }
    owned.push(out.clone());
    let a_op = tensor_ptr_operand(left, ptrs);
    let b_op = if right_scalar {
        "null".into()
    } else {
        tensor_ptr_operand(right, ptrs)
    };
    // A scalar that is no constant travels as the bits of its f64.
    let at_run_time = right_scalar && !floats.contains_key(right) && !consts.contains_key(right)
        && !right.chars().all(|c| c.is_ascii_digit());
    let scalar_v = if right_scalar {
        floats
            .get(right)
            .copied()
            .or_else(|| consts.get(right).map(|v| *v as f64))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let scalar_i = if right_scalar { 1 } else { 0 };
    let scalar_lit = if at_run_time {
        s.push_str(&format!("  %{out}_sv = bitcast i64 %{right} to double\n"));
        format!("%{out}_sv")
    } else {
        fmt_double(scalar_v)
    };
    let opcode = tensor_bin_op_code(op);
    if is_tensor_cmp_op(op) {
        s.push_str(&format!(
            "  call void @sal_tensor_cmp_f32(i32 {opcode}, ptr %{out}, ptr {a_op}, ptr {b_op}, i64 {len_op}, i32 {scalar_i}, double {scalar_lit})\n"
        ));
    } else {
        s.push_str(&format!(
            "  call void @sal_tensor_bin_f32(i32 {opcode}, ptr %{out}, ptr {a_op}, ptr {b_op}, i64 {len_op}, i32 {scalar_i}, double {scalar_lit})\n"
        ));
    }
    ptrs.insert(dest.to_string(), out.clone());
    buf_bytes.insert(dest.to_string(), 0);
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{out} to i64\n"));
}

/// `TensorBroadcast`: the runtime pairs the axes, and reads the length of a buffer with a `?`.
fn emit_one_tensor_broadcast(
    opts: &LlvmOptions,
    s: &mut String,
    uid: &mut u32,
    ptrs: &mut HashMap<String, String>,
    buf_bytes: &mut HashMap<String, u64>,
    owned: &mut Vec<String>,
    info: &mut BufInfo,
    inst: &IrInst,
) {
    let IrInst::TensorBroadcast { dest, op, elem, place, left, right, left_dims, right_dims } = inst else {
        return;
    };
    if *elem != TensorElem::F32 {
        s.push_str("  ; tensor bin skipped: only F32 lowered today\n");
        return;
    }
    let place_i = place_to_i32(place);
    if !place_i.is_cpu() {
        s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
    }
    *uid += 1;
    let out = format!("tbin_{uid}");
    let a_op = tensor_ptr_operand(left, ptrs);
    let b_op = tensor_ptr_operand(right, ptrs);
    for (side, ptr, dims) in [("a", &a_op, left_dims), ("b", &b_op, right_dims)] {
        if dims.contains(&-1) {
            s.push_str(&format!("  %{out}_{side}sz = call i64 @sal_place_size(ptr {ptr})\n"));
            s.push_str(&format!("  %{out}_{side}n = sdiv i64 %{out}_{side}sz, 4\n"));
        } else {
            s.push_str(&format!("  %{out}_{side}n = add i64 0, {}\n", dims.iter().product::<i64>()));
        }
    }
    let axes: String = left_dims.iter().chain(right_dims).map(|d| format!(", i64 {d}")).collect();
    let shapes = format!("i64 %{out}_an, i64 %{out}_bn, i64 {}{axes}", left_dims.len());
    s.push_str(&format!("  %{out}_len = call i64 (i64, i64, i64, ...) @sal_tensor_bcast_len({shapes})\n"));
    let elem_sz = if is_tensor_cmp_op(op) { 1 } else { 4 };
    s.push_str(&format!("  %{out}_bytes = mul i64 %{out}_len, {elem_sz}\n"));
    if opts.instrument {
        s.push_str(&format!(
            "  %{out} = call ptr @sal_instrument_malloc(i64 %{out}_bytes, i32 {place_i}, ptr @.site.access)\n"
        ));
    } else {
        s.push_str(&format!("  %{out} = call ptr @sal_place_malloc(i64 %{out}_bytes, i32 {place_i})\n"));
    }
    owned.push(out.clone());
    s.push_str(&format!(
        "  call void (i64, ptr, ptr, ptr, i64, i64, i64, ...) @sal_tensor_bcast_f32(i64 {}, ptr %{out}, ptr {a_op}, ptr {b_op}, {shapes})\n",
        tensor_bin_op_code(op)
    ));
    ptrs.insert(dest.clone(), out.clone());
    buf_bytes.insert(dest.clone(), 0);
    info.ssa_rt_elems.insert(dest.clone(), format!("%{out}_len"));
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{out} to i64\n"));
}

fn emit_one_tensor_unary(
    opts: &LlvmOptions,
    s: &mut String,
    uid: &mut u32,
    ptrs: &mut HashMap<String, String>,
    buf_bytes: &mut HashMap<String, u64>,
    owned: &mut Vec<String>,
    consts: &HashMap<String, i64>,
    dest: &str,
    op: &str,
    place: &str,
    input: &str,
    len: &str,
    elem: TensorElem,
) {
    let place_i = place_to_i32(place);
    if !place_i.is_cpu() {
        s.push_str(&format!("  call void @sal_on_enter(i64 {})\n", place_i.i64()));
    }
    let len_op = i64_operand(len, consts);
    *uid += 1;
    let out = format!("tun_{uid}");
    let elem_sz = if op == "not" { 1 } else { 4 };
    s.push_str(&format!("  %{out}_bytes = mul i64 {len_op}, {elem_sz}\n"));
    if opts.instrument {
        s.push_str(&format!(
            "  %{out} = call ptr @sal_instrument_malloc(i64 %{out}_bytes, i32 {place_i}, ptr @.site.access)\n"
        ));
    } else {
        s.push_str(&format!(
            "  %{out} = call ptr @sal_place_malloc(i64 %{out}_bytes, i32 {place_i})\n"
        ));
    }
    owned.push(out.clone());
    let a_op = tensor_ptr_operand(input, ptrs);
    if op == "not" && elem == TensorElem::I8 {
        s.push_str(&format!(
            "  call void @sal_tensor_not_i8(ptr %{out}, ptr {a_op}, i64 {len_op})\n"
        ));
    } else if op == "neg" && elem == TensorElem::F32 {
        s.push_str(&format!(
            "  call void @sal_tensor_neg_f32(ptr %{out}, ptr {a_op}, i64 {len_op})\n"
        ));
    }
    ptrs.insert(dest.to_string(), out.clone());
    buf_bytes.insert(dest.to_string(), 0);
    s.push_str(&format!("  %{dest} = ptrtoint ptr %{out} to i64\n"));
}
