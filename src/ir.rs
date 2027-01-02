use std::cell::RefCell;
use std::rc::Rc;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::ast::*;
use crate::span::Span;
use crate::layout::{enum_variant_index, is_transparent_struct, struct_field_index};
use crate::string_expr::{
    add_left_is_fresh_call, add_right_is_fresh_temp, StringEnv,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrModule {
    pub functions: Vec<IrFunction>,
    #[serde(default)]
    pub any_vtables: Vec<AnyVtableDef>,
    /// The `extern fn`s this module can call (SPEC «Enlace con Rust»): LLVM declares each
    /// symbol with its C types and converts the i64 operands at the call.
    #[serde(default)]
    pub extern_fns: Vec<IrExternFn>,
}

/// An `extern fn` as the backend sees it: `name` is the callee in `Call`, `symbol` the Rust one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrExternFn {
    pub name: String,
    pub symbol: String,
    pub params: Vec<FfiTy>,
    pub ret: FfiTy,
}

/// The C type of an `extern fn` parameter or result. `Str`/`Bytes` are owned (moved to Rust or
/// returned to sal); `StrRef`/`BytesRef` are borrowed for the call.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum FfiTy {
    Int,
    Float,
    Bool,
    Unit,
    Str,
    StrRef,
    Bytes,
    BytesRef,
}

impl FfiTy {
    /// The type `check_extern_fn` (infer) already admitted.
    pub fn of(ty: &Type) -> FfiTy {
        let bare = |t: &Type| match t {
            Type::Named { name, .. } => name.clone(),
            _ => String::new(),
        };
        match ty {
            Type::Ref { inner, .. } if bare(inner) == "String" => FfiTy::StrRef,
            Type::Ref { .. } => FfiTy::BytesRef,
            t => match bare(t).as_str() {
                "Float" => FfiTy::Float,
                "Bool" => FfiTy::Bool,
                "Unit" => FfiTy::Unit,
                "String" => FfiTy::Str,
                "Bytes" => FfiTy::Bytes,
                _ => FfiTy::Int,
            },
        }
    }

    pub fn c_name(self) -> &'static str {
        match self {
            FfiTy::Int => "i64",
            FfiTy::Float => "double",
            FfiTy::Bool => "i1",
            FfiTy::Unit => "void",
            FfiTy::Str | FfiTy::StrRef | FfiTy::Bytes | FfiTy::BytesRef => "ptr",
        }
    }
}

/// The `extern fn`s of `prog` and of the module graph (`callees`), once each by name.
fn collect_extern_fns(prog: &Program, callees: &[&FnDef]) -> Vec<IrExternFn> {
    let mut out: Vec<IrExternFn> = Vec::new();
    let own = prog.items.iter().filter_map(|i| match i {
        Item::Fn(f) => Some(f),
        _ => None,
    });
    for f in own.chain(callees.iter().copied()) {
        let Some(sym) = &f.extern_sym else { continue };
        if out.iter().any(|e| e.name == f.name) {
            continue;
        }
        out.push(IrExternFn {
            name: f.name.clone(),
            symbol: sym.clone(),
            params: f.params.iter().map(|p| FfiTy::of(&p.ty)).collect(),
            ret: FfiTy::of(&f.ret),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnyVtableDef {
    pub type_name: String,
    pub protocol: String,
    pub global: String,
    pub entries: Vec<String>,
}

/// Host `tensor[[…]]` literal materialised in LLVM with this SSA name (`tN`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrHostLiteral {
    pub ir_name: String,
    pub rows: u64,
    pub cols: u64,
    pub data: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrFunction {
    pub name: String,
    pub params: Vec<String>,
    pub instructions: Vec<IrInst>,
    pub regions: Vec<FusedRegion>,
    /// Runtime i64 lengths for each `?` axis on tensor params (`{param}_d{axis}`).
    #[serde(default)]
    pub dim_params: Vec<String>,
    /// Tensor literals lowered in this function (`tN` matches `lower_expr` / `env`).
    #[serde(default)]
    pub host_literals: Vec<IrHostLiteral>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum IrInst {
    ConstInt { dest: String, value: i64 },
    ConstString { dest: String, value: String },
    /// `:nombre` (subplan 19): the address of the bytes of the rodata `String` named
    /// `sal.sym.<hex of nombre>`, one per program (`linkonce_odr`), so the same symbol is the
    /// same value in every module.
    ConstSymbol { dest: String, name: String },
    Binary {
        dest: String,
        op: String,
        left: String,
        right: String,
    },
    ConstFloat {
        dest: String,
        value: f64,
    },
    /// Element-wise tensor op; `right_scalar` when the RHS is Int/Float, not a tensor buffer.
    TensorBin {
        dest: String,
        op: String,
        elem: TensorElem,
        place: String,
        left: String,
        right: String,
        len: String,
        right_scalar: bool,
    },
    /// `TensorBin` of two tensors whose shapes are not known to be the same: the axes of each one,
    /// aligned at the end and filled with 1 (-1 is a `?`).
    TensorBroadcast {
        dest: String,
        op: String,
        elem: TensorElem,
        place: String,
        left: String,
        right: String,
        left_dims: Vec<i64>,
        right_dims: Vec<i64>,
    },
    TensorUnary {
        dest: String,
        op: String,
        elem: TensorElem,
        place: String,
        input: String,
        len: String,
    },
    Call {
        dest: Option<String>,
        func: String,
        args: Vec<String>,
    },
    AnyBox {
        dest: String,
        vtable: String,
        payload: String,
        drop_slot: u32,
    },
    AnyCall {
        dest: Option<String>,
        receiver: String,
        slot: u32,
        args: Vec<String>,
    },
    PlaceCopy {
        dest: String,
        from: String,
        to_place: String,
    },
    /// Same storage as `src`, new shape metadata only (reshape / transpose view).
    TensorRebind { dest: String, src: String },
    Return { value: String },
    Drop { name: String },
    /// Structured if: then/else are nested instruction lists; `dest` is the phi result.
    /// `carried` are assignments visible after the if.
    If {
        cond: String,
        then_body: Vec<IrInst>,
        else_body: Vec<IrInst>,
        then_val: String,
        else_val: String,
        dest: String,
        #[serde(default)]
        carried: Vec<IfCarry>,
    },
    /// Condition instructions run on every iteration. `carried` are the phi values.
    While {
        cond_insts: Vec<IrInst>,
        cond: String,
        body: Vec<IrInst>,
        #[serde(default)]
        carried: Vec<WhileCarry>,
    },
    /// Explicit grid for `on gpu kernel i, j in …`: nested loops over static bounds.
    KernelGrid {
        place: String,
        index_names: Vec<String>,
        bounds: Vec<u64>,
        body: Vec<IrInst>,
        tail: String,
        dest: String,
    },
    /// Multi-field struct value (LLVM aggregate lowered to i64 slots packed in one SSA name).
    Aggregate {
        dest: String,
        struct_name: String,
        fields: Vec<String>,
    },
    Extract {
        dest: String,
        base: String,
        struct_name: String,
        field_index: u32,
    },
    /// Enum as one i64: a unit variant is its tag alone; a variant with fields is
    /// a heap box `[tag, field0, field1, …]` and the i64 is its address.
    EnumMake {
        dest: String,
        enum_name: String,
        variant_index: u32,
        payload: Vec<String>,
        /// Two bits per field: 1 owned `String`, 2 owned enum, 3 owned `List` or struct with glue.
        owned: u64,
    },
    /// Tag of an enum value, whether unit (the i64 itself) or boxed.
    EnumTag {
        dest: String,
        value: String,
    },
    /// Field `index` of a boxed enum value.
    EnumField {
        dest: String,
        value: String,
        index: u32,
    },
    /// `match` on an enum: dispatch on the low tag byte.
    Switch {
        scrut: String,
        arms: Vec<SwitchArm>,
        default_body: Vec<IrInst>,
        default_val: String,
        dest: String,
    },
    /// Call of a function that returns a scalarised struct (see `scalarize`): the callee
    /// writes its slots through a hidden buffer and `dests` receive them. Only produced
    /// just before LLVM emission, never by lowering.
    CallSret {
        dests: Vec<String>,
        func: String,
        args: Vec<String>,
    },
    /// Store the slots of the struct a function returns into its hidden `sret` buffer.
    SretStore { values: Vec<String> },
}

/// Compiler-only array operations. The initial local Int cut uses the
/// existing Call envelope so IR text and operand passes preserve the same
/// representation in bootstrap and selfhost. These are never runtime calls.
pub(crate) const ARRAY_I64_INIT: &str = "$array_i64_init";
pub(crate) const ARRAY_I64_GET: &str = "$array_i64_get";
pub(crate) const ARRAY_I64_SET: &str = "$array_i64_set";
pub(crate) const ARRAY_I64_AXIS: &str = "$array_i64_axis";
pub(crate) const ARRAY_STRING_DROP_PREFIX: &str = "$array_string_drop_prefix";
pub(crate) const ARRAY_STRING_REPLACE: &str = "$array_string_replace";
pub(crate) const ARRAY_STRING_RESERVE: &str = "$array_string_reserve";
pub(crate) const ARRAY_STRING_APPEND: &str = "$array_string_append";
pub(crate) const ARRAY_STRING_TAKE: &str = "$array_string_take";
pub(crate) const ARRAY_STRING_AT: &str = "$array_string_at";
pub(crate) const ARRAY_STRING_AT_MUT: &str = "$array_string_at_mut";

/// Compiler-only AST and IR operations with identical operand ordering.
pub(crate) fn owned_array_prefix_name(storage: &str) -> String {
    format!("$array_prefix_{storage}")
}

pub(crate) fn is_owned_array_op(name: &str) -> bool {
    matches!(name, ARRAY_STRING_RESERVE | ARRAY_STRING_APPEND | ARRAY_STRING_REPLACE | ARRAY_STRING_DROP_PREFIX | ARRAY_STRING_TAKE | ARRAY_STRING_AT | ARRAY_STRING_AT_MUT)
}

pub(crate) fn owned_array_takes_arg(name: &str, i: usize, nargs: usize) -> bool {
    matches!(name, ARRAY_STRING_APPEND | ARRAY_STRING_REPLACE) && nargs == 4 && i == 3
}

pub(crate) fn is_fixed_array_op(name: &str) -> bool {
    matches!(name, ARRAY_I64_INIT | ARRAY_I64_GET | ARRAY_I64_SET | ARRAY_I64_AXIS
        | ARRAY_STRING_DROP_PREFIX | ARRAY_STRING_REPLACE | ARRAY_STRING_RESERVE | ARRAY_STRING_APPEND | ARRAY_STRING_TAKE | ARRAY_STRING_AT | ARRAY_STRING_AT_MUT)
}

/// A local, fully initialized Array[Int,N] storage identity. Do not expose
/// this handle as a value, return it, merge it into phis, or pass it to calls.
/// The backends reserve one slot per declaration in the function prologue.
/// Each execution initializes the slot again; the frontend must enforce
/// lexical visibility and nonescape before permitting loops/conditionals.
#[derive(Debug, Clone)]
pub struct FixedIntArrayLocal {
    storage: String,
    len: u64,
}

impl FixedIntArrayLocal {
    pub fn init(storage: String, len: u64, values: Vec<String>, max_object_size: u64)
        -> Result<(Self, IrInst), &'static str> {
        if storage.is_empty() || u64::try_from(values.len()).ok() != Some(len) {
            return Err("Array literal length mismatch");
        }
        if crate::layout::fixed_array_layout(8, 8, len, max_object_size.min(i64::MAX as u64)).is_none() {
            return Err("Array layout exceeds target object size");
        }
        let mut args = Vec::with_capacity(values.len() + 1);
        args.push(len.to_string());
        args.extend(values);
        let inst = IrInst::Call { dest: Some(storage.clone()), func: ARRAY_I64_INIT.into(), args };
        Ok((Self { storage, len }, inst))
    }

    pub fn read(&self, dest: String, index: String) -> IrInst {
        IrInst::Call { dest: Some(dest), func: ARRAY_I64_GET.into(),
            args: vec![self.storage.clone(), self.len.to_string(), index] }
    }

    pub fn replace(&self, index: String, value: String) -> IrInst {
        IrInst::Call { dest: None, func: ARRAY_I64_SET.into(),
            args: vec![self.storage.clone(), self.len.to_string(), index, value] }
    }

    pub fn len(&self) -> u64 { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
}

/// Compiler-only inline word aggregate. The layout retains shape and
/// nominal field identities while the native backing storage is flat.
/// This helper is not a source-level aggregate ABI. In particular only
/// statically verified scalar projections are exposed here.
pub struct FixedWordAggregateLocal {
    storage: FixedIntArrayLocal,
    layout: crate::layout::WordAggregateLayout,
}

impl FixedWordAggregateLocal {
    pub fn init(storage: String, layout: crate::layout::WordAggregateLayout,
        values: Vec<String>, max_object_size: u64) -> Result<(Self, IrInst), &'static str> {
        if layout.contains_owned_string_type() {
            return Err("owned String layout requires ownership-aware lowering");
        }
        let (storage, inst) = FixedIntArrayLocal::init(storage, layout.words, values, max_object_size)?;
        Ok((Self { storage, layout }, inst))
    }

    pub fn read(&self, dest: String, path: &[crate::layout::WordProjection<'_>]) -> Option<IrInst> {
        let offset = self.layout.scalar_offset(path)?;
        Some(self.storage.read(dest, offset.to_string()))
    }

    pub fn replace(&self, path: &[crate::layout::WordProjection<'_>], value: String) -> Option<IrInst> {
        let offset = self.layout.scalar_offset(path)?;
        Some(self.storage.replace(offset.to_string(), value))
    }
}

/// Internal Array[String,N] operations. Every value passed to init,
/// append or replace must already be a nonnull uniquely transferred owner.
/// The initialized prefix is a high-water mark, with zero tombstones for
/// moved slots. The caller arranges cleanup on all exits and must not
/// replace uninitialized words outside that prefix. Never expose storage
/// as an ordinary scalar value.
pub struct FixedOwnedStringArrayLocal {
    storage: FixedIntArrayLocal,
}

impl FixedOwnedStringArrayLocal {
    /// Reserve uninitialized native storage. Each execution starts a new
    /// construction with prefix length zero; previous owners must already
    /// have been destroyed. No element is read or written by this operation.
    pub fn reserve(storage: String, len: u64, max_object_size: u64)
        -> Result<(Self, IrInst), &'static str> {
        if storage.is_empty() { return Err("missing Array storage identity"); }
        if crate::layout::fixed_array_layout(8, 8, len, max_object_size.min(i64::MAX as u64)).is_none() {
            return Err("Array layout exceeds target object size");
        }
        let inst = IrInst::Call { dest: Some(storage.clone()), func: ARRAY_STRING_RESERVE.into(),
            args: vec![len.to_string()] };
        Ok((Self { storage: FixedIntArrayLocal { storage, len } }, inst))
    }

    /// Initialize exactly the next slot, without dropping uninitialized
    /// memory. Return the new prefix length only after storing the owner.
    /// The caller must pass the current live prefix, a fresh SSA destination
    /// and a uniquely transferred owner, and use the new prefix on every exit.
    pub fn append(&self, dest: String, initialized: String, moved_owner: String) -> IrInst {
        IrInst::Call { dest: Some(dest), func: ARRAY_STRING_APPEND.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), initialized, moved_owner,
        ] }
    }

    pub fn init(storage: String, len: u64, moved_owners: Vec<String>, max_object_size: u64)
        -> Result<(Self, IrInst), &'static str> {
        let (storage, inst) = FixedIntArrayLocal::init(storage, len, moved_owners, max_object_size)?;
        Ok((Self { storage }, inst))
    }

    /// Move an initialized live slot out, leaving a zero tombstone. The
    /// prefix is a high-water mark, not a count of remaining owners.
    /// Both prefix bounds and slot liveness are checked before the move.
    pub fn take(&self, dest: String, initialized: String, index: String) -> IrInst {
        IrInst::Call { dest: Some(dest), func: ARRAY_STRING_TAKE.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), initialized, index,
        ] }
    }

    /// Borrow a live String word without transferring ownership or clearing
    /// the slot. The common borrow checker must keep its storage alive.
    pub fn at(&self, dest: String, initialized: String, index: String) -> IrInst {
        IrInst::Call { dest: Some(dest), func: ARRAY_STRING_AT.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), initialized, index,
        ] }
    }

    /// Exclusively borrow the address of an initialized live word. This
    /// is an ordinary non-owning cell handle, never an allocated cell.
    pub fn at_mut(&self, dest: String, initialized: String, index: String) -> IrInst {
        IrInst::Call { dest: Some(dest), func: ARRAY_STRING_AT_MUT.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), initialized, index,
        ] }
    }

    /// Replace a slot within a fully initialized prefix, including a hole.
    /// The incoming String must be nonnull and uniquely transferred.
    pub fn replace(&self, index: String, moved_owner: String) -> IrInst {
        IrInst::Call { dest: None, func: ARRAY_STRING_REPLACE.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), index, moved_owner,
        ] }
    }

    /// Also usable by future partial initialization lowering, given a
    /// backing slot with a tracked initialized prefix. Bounds are checked
    /// before touching any word, and zero never dereferences storage.
    pub fn drop_prefix(&self, initialized: String) -> IrInst {
        IrInst::Call { dest: None, func: ARRAY_STRING_DROP_PREFIX.into(), args: vec![
            self.storage.storage.clone(), self.storage.len.to_string(), initialized,
        ] }
    }
}

/// One `match` arm lowered to a switch case.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SwitchArm {
    pub tag: i64,
    pub body: Vec<IrInst>,
    pub value: String,
}

/// Assignment merged at the join of an `if`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IfCarry {
    pub dest: String,
    pub then_val: String,
    pub else_val: String,
}

/// Assignment fed back into the next `while` iteration and visible after the loop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WhileCarry {
    pub dest: String,
    pub incoming: String,
    pub updated: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FusedRegion {
    pub place: String,
    pub ops: Vec<FusedOp>,
    /// Static peak bytes per place (element bytes of live tensors). 0 when fully symbolic.
    pub peak_bytes: BTreeMap<String, u64>,
    /// When any axis is `?`, human-readable formula documenting the symbolic size.
    #[serde(default)]
    pub peak_symbolic: BTreeMap<String, String>,
    pub fused: bool,
    /// Results of the `matmul` calls of this region, which run on its place.
    #[serde(default)]
    pub matmuls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum FusedOp {
    Matmul { lhs: String, rhs: String, dest: String },
    /// `map`/`relu` fused into the matmul epilogue; no separate intermediate buffer.
    MapEpilogue { op: String, input: String, dest: String },
    Softmax { input: String, dest: String },
    Load { path: String, dest: String },
    /// Fused element-wise binop inside `on` (no separate intermediate buffer).
    ColumnBin {
        op: String,
        left: String,
        right: String,
        dest: String,
        scalar: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct TensorInfo {
    elem: TensorElem,
    dims: Vec<Dim>,
    place: Place,
    /// When a literal (or other known extent) resolves a `?` axis, that length lives here.
    concrete: Vec<Option<u64>>,
}

pub fn lower_program(prog: &Program) -> IrModule {
    let fn_names: HashMap<String, ()> = prog
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Fn(f) => Some((f.name.clone(), ())),
            _ => None,
        })
        .collect();
    lower_program_with_callables(prog, &fn_names)
}

pub fn lower_program_with_callables(
    prog: &Program,
    callable_fns: &HashMap<String, ()>,
) -> IrModule {
    let infer = crate::infer::infer_program(prog).ok();
    if let Some(out) = &infer {
        crate::ref_choice::note_program(prog, out);
    }
    let strings = match &infer {
        Some(out) => StringEnv::from_program(prog).with_infer(out),
        None => StringEnv::from_program(prog),
    };
    set_struct_drops(&strings);
    let desugared = crate::drops::desugar_moves(prog, &strings.types, &strings.structs, &strings.enums, &[]);
    // The drops pass and the struct tail read the moves `check_borrows` sees in the desugared
    // body, as when compiling.
    if let Some(out) = &infer {
        crate::borrowck::publish_moved_locals(&desugared, out);
    }
    lower_program_with_callables_env(&desugared, callable_fns, strings, &[])
}

/// Sets the glue facts the move desugaring and the drops pass read (`GLUE_STRUCTS` and
/// `DROP_STRUCTS`): the desugaring runs before `check_borrows`, so it needs them early.
pub fn set_struct_drops(strings: &StringEnv) {
    crate::drops::set_glue_structs(
        strings.structs.keys().filter(|n| struct_glue_has(n, strings)).cloned().collect(),
    );
    crate::drops::set_drop_structs(
        strings.structs.values().filter(|d| d.has_drop()).map(|d| d.name.clone()).collect(),
        strings.structs.keys().filter(|n| struct_holds_drop(n, strings)).cloned().collect(),
    );
}

/// `x = x + ...` where the chain is a string concatenation starting at `x` and `x` owns its
/// `String` (not a reference): the assignment moves `x`, so its block may be reused.
fn assign_accumulates_string(target: &str, value: &Expr, strings: &StringEnv) -> bool {
    strings.add_is_string_concat(value)
        && crate::string_expr::accumulates_into(target, value, |leaf| strings.expr_is_ref(leaf))
}

/// A string `+` chain (SPEC «Expresiones»): its leaves are lowered left to right, then one
/// call builds the result: `sal_str_concat` (two leaves) or `sal_str_concat_n` (more), each a
/// new `String` that leaves its operands unchanged. In the accumulator `x = x + …` (`acc` is
/// `x`, the leftmost leaf) the call is `sal_str_append` / `sal_str_append_n`, which consume
/// the moved `x` and may reuse its block. Owned temporaries among the leaves are released
/// after the call, with the same rules as before (`add_left_is_fresh_call`,
/// `add_right_is_fresh_temp`).
#[allow(clippy::too_many_arguments)]
fn lower_string_chain(
    e: &Expr,
    acc: Option<String>,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    tensors: &mut HashMap<String, TensorInfo>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let leaves = strings.string_chain_leaves(e);
    let into_acc = matches!(
        (leaves.first().map(|l| l.expr()), &acc),
        (Some(Expr::Ident { name, .. }), Some(a)) if name == a
    );
    let mut ssas = Vec::with_capacity(leaves.len());
    for leaf in &leaves {
        strings.accumulate = None;
        let v = lower_expr_simple(
            leaf.expr(),
            instructions,
            env,
            counter,
            tensors,
            fn_names,
            host_literals,
            strings,
        );
        ssas.push(read_operand(leaf.expr(), v, counter, instructions));
    }
    if ssas.len() == 1 {
        // Every leaf was a literal: the chain folded into one.
        return ssas.pop().unwrap_or_default();
    }
    let func = match (into_acc, ssas.len()) {
        (true, 2) => "sal_str_append",
        (true, _) => "sal_str_append_n",
        (false, 2) => "sal_str_concat",
        (false, _) => "sal_str_concat_n",
    };
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::Call {
        dest: Some(dest.clone()),
        func: func.into(),
        args: ssas.clone(),
    });
    for (i, leaf) in leaves.iter().enumerate() {
        let fresh = if i == 0 {
            !into_acc && add_left_is_fresh_call(leaf.expr())
        } else {
            add_right_is_fresh_temp(leaf.expr(), strings)
        };
        if fresh {
            instructions.push(IrInst::Call {
                dest: None,
                func: "sal_free".into(),
                args: vec![ssas[i].clone()],
            });
        }
    }
    dest
}

/// The per-type glue of each non-generic struct of this module that frees something
/// (SPEC «Liberación de locales»): `drop.<Struct>(v)` releases the value's heap fields, the
/// same releases a local of that struct gets when nothing moved or read it whole.
fn struct_glue_fns(strings: &StringEnv, own: &HashSet<&str>) -> Vec<IrFunction> {
    let mut names: Vec<&String> = strings.structs.keys().filter(|n| own.contains(n.as_str())).collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if let Some(body) = struct_glue_body(name, strings) {
            let boxed = struct_is_boxed(name, strings);
            out.push(IrFunction {
                name: format!("drop.{name}"),
                params: vec!["v".into()],
                instructions: body,
                regions: Vec::new(),
                dim_params: Vec::new(),
                host_literals: Vec::new(),
            });
            if boxed {
                out.push(struct_elem_glue_fn(name));
            }
            if struct_enum_glue(name, strings) {
                out.push(struct_clone_fn(name, strings));
            }
        }
    }
    out
}

/// Whether `clone.<name>` exists: the struct has glue. An enum box that holds one (`Ok(p)`)
/// releases and copies it with `drop.<name>` / `clone.<name>`, descriptor or not
/// (`enum_struct_glue_type`); `x.clone()` itself follows `struct_clone_glue`.
fn struct_enum_glue(name: &str, strings: &StringEnv) -> bool {
    struct_glue_has(name, strings)
}

/// Whether `x.clone()` of struct `name` goes through `clone.<name>`: the struct has glue (it
/// owns heap fields) and no descriptor (`sal_desc_copy` cannot follow a `List`/`Dict` field).
fn struct_clone_glue(name: &str, strings: &StringEnv) -> bool {
    struct_glue_has(name, strings) && struct_desc(name, &strings.structs, &strings.enums).is_none()
}

/// `clone.<name>(v)`: a copy of the value that owns a copy of everything `drop.<name>`
/// releases (SPEC «Memoria»: `x.clone()` is a deep copy). What the glue does not release is
/// not owned by the value, and the copy shares it.
fn struct_clone_fn(name: &str, strings: &StringEnv) -> IrFunction {
    let mut ins = Vec::new();
    let mut counter = 0u32;
    let mut fields = Vec::new();
    let glue = Glue {
        nested: true,
        containers: true,
    };
    let sd = strings.structs.get(name);
    let transparent = sd.is_some_and(is_transparent_struct);
    for (i, field) in sd.map(|d| d.fields.as_slice()).unwrap_or(&[]).iter().enumerate() {
        let raw = if transparent {
            "v".to_string()
        } else {
            counter += 1;
            let d = format!("t{counter}");
            ins.push(IrInst::Extract {
                dest: d.clone(),
                base: "v".into(),
                struct_name: name.to_string(),
                field_index: i as u32,
            });
            d
        };
        let copy = match field_drop(&field.ty, strings, glue, 0) {
            None => copy_flat_block(raw, &field.ty, transparent, strings, &mut counter, &mut ins),
            Some(FieldDrop::Call(release)) => {
                let func = match release {
                    "sal_free" => "sal_strdup",
                    "sal_bytes_free" => "sal_bytes_clone_val",
                    "sal_enum_free" => "sal_enum_copy",
                    "sal_list_free" => "sal_list_clone_val",
                    "sal_dict_free" => "sal_dict_clone_val",
                    "sal_tensor_free" => "sal_tensor_clone_val",
                    _ => "",
                };
                if func.is_empty() {
                    raw
                } else {
                    counter += 1;
                    let d = format!("t{counter}");
                    ins.push(IrInst::Call {
                        dest: Some(d.clone()),
                        func: func.into(),
                        args: vec![raw],
                    });
                    d
                }
            }
            // A struct that owns nothing and has no block (one scalar field) is copied as it is.
            Some(FieldDrop::Struct(inner))
                if !struct_glue_has(&inner.name, strings)
                    && struct_desc(&inner.name, &strings.structs, &strings.enums).is_none() => raw,
            Some(FieldDrop::Struct(inner)) => {
                counter += 1;
                let d = format!("t{counter}");
                match struct_desc(&inner.name, &strings.structs, &strings.enums) {
                    Some(desc) => {
                        counter += 1;
                        let ds = format!("t{counter}");
                        ins.push(IrInst::ConstString { dest: ds.clone(), value: desc });
                        ins.push(IrInst::Call {
                            dest: Some(d.clone()),
                            func: "sal_desc_copy".into(),
                            args: vec![ds, raw],
                        });
                    }
                    None => ins.push(IrInst::Call {
                        dest: Some(d.clone()),
                        func: format!("clone.{}", inner.name),
                        args: vec![raw],
                    }),
                }
                d
            }
        };
        fields.push(copy);
    }
    if transparent {
        ins.push(IrInst::Return { value: fields.into_iter().next().unwrap_or_else(|| "v".into()) });
    } else {
        ins.push(IrInst::Aggregate {
            dest: "r".into(),
            struct_name: name.to_string(),
            fields,
        });
        ins.push(IrInst::Return { value: "r".into() });
    }
    IrFunction {
        name: format!("clone.{name}"),
        params: vec!["v".into()],
        instructions: ins,
        regions: Vec::new(),
        dim_params: Vec::new(),
        host_literals: Vec::new(),
    }
}

/// Whether struct `name` has `Drop` or holds one in a field (subplan 20).
fn struct_holds_drop(name: &str, strings: &StringEnv) -> bool {
    strings.structs.get(name).is_some_and(|d| {
        d.has_drop()
            || struct_has_heap(d, strings, Glue { nested: true, containers: true }, 0)
    })
}

/// A struct of two or more fields is a block on the heap (a list element is that block). A
/// one-field struct is its field's value, with no block.
fn struct_is_boxed(name: &str, strings: &StringEnv) -> bool {
    strings.structs.get(name).is_some_and(|sd| !is_transparent_struct(sd))
}

/// The glue a list calls for each element of struct `name`. Multi-field structs use
/// `drop.elem.<name>` (a thin wrapper over `drop.<name>`, which already frees the block).
fn struct_elem_glue_name(name: &str, strings: &StringEnv) -> String {
    if struct_is_boxed(name, strings) {
        format!("drop.elem.{name}")
    } else {
        format!("drop.{name}")
    }
}

/// `drop.elem.<name>`: same as `drop.<name>` (fields + block). Kept as a distinct symbol so
/// lists can hold an element glue without special-casing transparent structs.
fn struct_elem_glue_fn(name: &str) -> IrFunction {
    IrFunction {
        name: format!("drop.elem.{name}"),
        params: vec!["v".into()],
        instructions: vec![
            IrInst::Call {
                dest: None,
                func: format!("drop.{name}"),
                args: vec!["v".into()],
            },
            IrInst::ConstInt {
                dest: "r".into(),
                value: 0,
            },
            IrInst::Return { value: "r".into() },
        ],
        regions: Vec::new(),
        dim_params: Vec::new(),
        host_literals: Vec::new(),
    }
}

/// The glue of the structs that another module defines (`drop.<Struct>`, arity 1): a call to
/// it is linked to that module's definition. The module's own structs are defined here instead.
pub fn struct_glue_externs(strings: &StringEnv, program: &Program) -> HashMap<String, usize> {
    let own: HashSet<&str> = program
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Struct(sd) => Some(sd.name.as_str()),
            Item::Frame(fr) => Some(fr.name.as_str()),
            _ => None,
        })
        .collect();
    strings
        .structs
        .keys()
        .filter(|n| !own.contains(n.as_str()) && struct_glue_body(n, strings).is_some())
        .flat_map(|n| {
            let mut names = vec![(format!("drop.{n}"), 1usize)];
            if struct_is_boxed(n, strings) {
                names.push((format!("drop.elem.{n}"), 1usize));
            }
            if struct_enum_glue(n, strings) {
                names.push((format!("clone.{n}"), 1usize));
            }
            names
        })
        .collect()
}

thread_local! {
    /// The uses that move a field of a struct local (`p.src` handed out): span -> `p.src`.
    /// The field's drop flag (`__fmv:p.src` in the lowering env) goes to 0 there.
    static FIELD_MOVES: std::cell::RefCell<HashMap<(u32, u32), String>> = std::cell::RefCell::new(HashMap::new());
    /// The flag values that are the constant 0: the field is moved on every path to here.
    static FIELD_FLAG_ZERO: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// The drop flag of each moved field (`p.src` -> SSA name) where the scope tail runs.
    static FIELD_FLAGS_AT: std::cell::RefCell<HashMap<String, String>> = std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    /// Per lowering: whether each struct has glue. `None` while the struct is being decided, so
    /// a struct that holds a list of itself (a tree) does not recurse forever.
    static GLUE_HAS: std::cell::RefCell<HashMap<String, Option<bool>>> = std::cell::RefCell::new(HashMap::new());
}

/// Forgets the glue decisions of the previous lowering (called once per program).
fn glue_memo_reset() {
    GLUE_HAS.with(|m| m.borrow_mut().clear());
}

/// Whether the struct `name` has glue (`struct_glue_body` is `Some`), memoized.
fn struct_glue_has(name: &str, strings: &StringEnv) -> bool {
    match GLUE_HAS.with(|m| m.borrow().get(name).copied()) {
        Some(Some(has)) => return has,
        Some(None) => return true,
        None => {}
    }
    GLUE_HAS.with(|m| m.borrow_mut().insert(name.to_string(), None));
    let has = struct_glue_body(name, strings).is_some();
    GLUE_HAS.with(|m| m.borrow_mut().insert(name.to_string(), Some(has)));
    has
}

/// The body of `drop.<name>`, or `None` when that struct frees nothing. The same function
/// as the inline releases of a clean local (`free_struct_strings`), so both release alike.
/// A multi-field value is a heap block (`sal_struct_new`): after its fields, the block goes
/// too — same as Rust dropping a value that owns its allocation.
fn struct_glue_body(name: &str, strings: &StringEnv) -> Option<Vec<IrInst>> {
    let sd = strings.structs.get(name)?;
    if !sd.type_params.is_empty() {
        return None;
    }
    let mut ins = Vec::new();
    let mut counter = 0u32;
    let glue = Glue {
        nested: true,
        containers: true,
    };
    let base = emit_user_drop("v", sd, &mut counter, &mut ins);
    free_struct_strings(
        &base,
        sd,
        strings,
        glue,
        0,
        &mut counter,
        &mut ins,
        None,
        "",
        None,
        name,
    );
    if ins.is_empty() {
        return None;
    }
    if struct_is_boxed(name, strings) {
        ins.push(IrInst::Call {
            dest: None,
            func: "sal_struct_free_box".into(),
            args: vec![base],
        });
    }
    ins.push(IrInst::ConstInt {
        dest: "r".into(),
        value: 0,
    });
    ins.push(IrInst::Return { value: "r".into() });
    Some(ins)
}

pub fn lower_program_with_callables_env(
    prog: &Program,
    callable_fns: &HashMap<String, ()>,
    mut strings: StringEnv,
    callees: &[&FnDef],
) -> IrModule {
    glue_memo_reset();
    let fn_names = callable_fns;
    let moded = crate::ownership::infer_param_modes(prog);
    set_struct_drops(&strings);
    let dropped = crate::drops::elaborate_drops(
        &moded,
        &strings.types,
        &strings.structs,
        &strings.enums,
        callees,
    );
    // The field-read temporaries the drops pass made have struct types the lowering needs.
    strings.struct_types.extend(crate::drops::tmp_struct_types());
    let prog = &dropped;
    let mut param_modes: HashMap<String, Vec<ParamMode>> = HashMap::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            if f.is_extern() {
                // SPEC «Enlace con Rust»: the type says it; there is no body to look at.
                param_modes.insert(
                    f.name.clone(),
                    f.params
                        .iter()
                        .map(|p| if matches!(p.ty, Type::Ref { .. }) { ParamMode::Borrow } else { ParamMode::Take })
                        .collect(),
                );
                continue;
            }
            // A function that releases the fields of a struct parameter owns them from
            // then on: for the callers' struct glue it takes the argument, even though
            // the parameter is only borrowed (the callee's own glue stays as it is).
            let releasing = releases_param_fields(f);
            let handed = params_string_field_hand_out(f, &strings.structs);
            param_modes.insert(
                f.name.clone(),
                f.params
                    .iter()
                    .map(|p| {
                        if releasing.contains(&p.name) || handed.contains(&p.name) {
                            ParamMode::Take
                        } else {
                            p.mode
                        }
                    })
                    .collect(),
            );
        }
    }
    // Functions of other modules: a reference parameter is only borrowed, whatever the callee
    // does; any other parameter is taken (the Rust model). Without this, `table.free()` on an
    // imported method looks like an unknown callee that keeps its arguments.
    for f in callees {
        param_modes.entry(f.name.clone()).or_insert_with(|| {
            f.params
                .iter()
                .map(|p| {
                    if matches!(p.ty, Type::Ref { .. }) {
                        ParamMode::Borrow
                    } else {
                        ParamMode::Take
                    }
                })
                .collect()
        });
    }
    let param_modes = Rc::new(param_modes);
    let mut functions = Vec::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            if f.is_extern() {
                continue;
            }
            // Generic definitions are compile-time templates. The module graph retains them
            // for downstream instantiation, but only concrete monomorphized copies are emitted.
            // Emitting an unused generic original would lower its abstract protocol calls to
            // sal_unknown even when every reachable concrete call has been specialized.
            if !crate::specialize::type_params_of(f).is_empty() {
                continue;
            }
            functions.push(lower_fn(f, &fn_names, &strings, &param_modes));
        }
    }
    // Only the module's own structs: another module defines (and links) the glue of its own.
    let own: HashSet<&str> = prog
        .items
        .iter()
        .filter_map(|it| match it {
            Item::Struct(sd) => Some(sd.name.as_str()),
            Item::Frame(fr) => Some(fr.name.as_str()),
            _ => None,
        })
        .collect();
    functions.extend(struct_glue_fns(&strings, &own));
    let mut any_vtables = collect_any_vtables(prog, &strings);
    functions.extend(any_glue_fns(prog, &mut any_vtables, &strings));
    IrModule {
        functions,
        any_vtables,
        extern_fns: collect_extern_fns(prog, callees),
    }
}

/// The functions an `any[P]` vtable points at besides the methods (SPEC «Protocolos»):
///
/// - `sal_any_drop_<T>(v)`: releases the boxed value with the glue of `T`;
/// - for a struct passed in registers (two or more fields, see `scalarize`), `<T>__<m>__any`:
///   the box holds the struct in heap form, and the thunk hands it to `T__m`, which takes
///   its fields. The vtable entry is the thunk.
fn any_glue_fns(prog: &Program, vtables: &mut [AnyVtableDef], strings: &StringEnv) -> Vec<IrFunction> {
    let mut protocols: HashMap<String, crate::ast::ProtocolDef> = (*strings.protocols).clone();
    for item in &prog.items {
        if let Item::Protocol(p) = item {
            protocols.insert(p.name.clone(), p.clone());
        }
    }
    let mut out = Vec::new();
    let mut made: HashSet<String> = HashSet::new();
    for vt in vtables.iter_mut() {
        let tname = vt.type_name.clone();
        let named = Type::Named { name: tname.clone(), args: vec![], span: crate::span::Span::default() };
        let agg = crate::scalarize::agg_struct(&named, &strings.structs).is_some();
        if agg {
            if let Some(pdef) = protocols.get(&vt.protocol) {
                let arity: HashMap<String, usize> = pdef
                    .methods
                    .iter()
                    .map(|m| (format!("{tname}__{}", m.name), m.params.len() + 1))
                    .collect();
                for entry in vt.entries.iter_mut() {
                    let Some(&n) = arity.get(entry.as_str()) else { continue };
                    let thunk = format!("{entry}__any");
                    if made.insert(thunk.clone()) {
                        let params: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
                        out.push(IrFunction {
                            name: thunk.clone(),
                            params: params.clone(),
                            instructions: vec![
                                IrInst::Call { dest: Some("r".into()), func: entry.clone(), args: params },
                                IrInst::Return { value: "r".into() },
                            ],
                            regions: Vec::new(),
                            dim_params: Vec::new(),
                            host_literals: Vec::new(),
                        });
                    }
                    *entry = thunk;
                }
            }
        }
        let drop = format!("sal_any_drop_{tname}");
        if made.insert(drop.clone()) {
            let mut ins = Vec::new();
            let release = if let Some(sd) = strings.structs.get(&tname) {
                if struct_glue_has(&tname, strings) {
                    Some(format!("drop.{tname}"))
                } else if is_transparent_struct(sd) {
                    None
                } else {
                    Some("sal_struct_free_box".to_string())
                }
            } else if strings.enums.contains_key(&tname) {
                Some("sal_enum_free".to_string())
            } else {
                None
            };
            if let Some(func) = release {
                ins.push(IrInst::Call { dest: None, func, args: vec!["v".into()] });
            }
            ins.push(IrInst::ConstInt { dest: "r".into(), value: 0 });
            ins.push(IrInst::Return { value: "r".into() });
            out.push(IrFunction {
                name: drop,
                params: vec!["v".into()],
                instructions: ins,
                regions: Vec::new(),
                dim_params: Vec::new(),
                host_literals: Vec::new(),
            });
        }
    }
    out
}

/// The body ends in an `if`/`match` whose value is the parameter (ownership does not consume
/// the branch tail; drops marks escape).
fn branch_tail_value_is_param(body: &Block, param: &str) -> bool {
    body.tail.as_ref().is_some_and(|t| expr_value_is_param_tail(t, param))
}

fn expr_value_is_param_tail(e: &Expr, param: &str) -> bool {
    match e {
        Expr::Ident { name, .. } => name == param,
        Expr::Block(b) => branch_tail_value_is_param(b, param),
        Expr::If {
            then_block,
            elsifs,
            else_block,
            ..
        } => {
            branch_tail_value_is_param(then_block, param)
                || elsifs.iter().any(|a| branch_tail_value_is_param(&a.body, param))
                || else_block
                    .as_ref()
                    .is_some_and(|b| branch_tail_value_is_param(b, param))
        }
        Expr::Match { arms, .. } => arms.iter().any(|a| expr_value_is_param_tail(&a.body, param)),
        _ => false,
    }
}

/// A protocol whose dynamic methods all lower to one fn each: none takes a function, which is
/// specialized per lambda at each call (`each` of `Collection`) and so has no single entry.
fn dispatchable_protocol(p: &crate::ast::ProtocolDef) -> bool {
    p.methods.iter().filter(|m| crate::protocols::dynamic(m)).all(|m| {
        !m.params.iter().any(|q| matches!(q.ty, Type::Fn { .. }))
    })
}

fn collect_any_vtables(prog: &Program, strings: &StringEnv) -> Vec<AnyVtableDef> {
    // The module's protocols, and the imported ones (`impl Reflect` of `std/reflect/reflect.sal`).
    let mut protocols: HashMap<String, crate::ast::ProtocolDef> = (*strings.protocols).clone();
    for item in &prog.items {
        if let Item::Protocol(p) = item {
            protocols.insert(p.name.clone(), p.clone());
        }
    }
    protocols.retain(|_, p| dispatchable_protocol(p));
    let mut out = Vec::new();
    for item in &prog.items {
        let (type_name, claims) = match item {
            Item::Struct(s) if s.type_params.is_empty() => (s.name.as_str(), &s.protocols),
            Item::Enum(e) if e.type_params.is_empty() => (e.name.as_str(), &e.protocols),
            _ => continue,
        };
        for claim in claims {
            let Some(pdef) = protocols.get(&claim.name) else {
                continue;
            };
            out.push(AnyVtableDef {
                type_name: type_name.to_string(),
                protocol: claim.name.clone(),
                global: crate::protocols::vtable_global(type_name, &claim.name),
                entries: crate::protocols::vtable_entries(type_name, pdef),
            });
        }
    }
    // The module defining an impl of an imported type owns its vtable.
    for item in &prog.items {
        let Item::Impl(imp) = item else { continue };
        let Type::Named { name, args, .. } = &imp.target else { continue };
        if !args.is_empty() || prog.items.iter().any(|item| match item {
            Item::Struct(s) => s.name == *name,
            Item::Enum(e) => e.name == *name,
            _ => false,
        }) { continue; }
        for claim in &imp.protocols {
            let Some(pdef) = protocols.get(&claim.name) else { continue };
            out.push(AnyVtableDef {
                type_name: name.clone(),
                protocol: claim.name.clone(),
                global: crate::protocols::vtable_global(name, &claim.name),
                entries: crate::protocols::vtable_entries(name, pdef),
            });
        }
    }
    out
}

/// The parameters of `f` whose fields it passes to a releasing builtin
/// (`list_free(p.xs)`, `free(p.name)`, ...).
fn releases_param_fields(f: &FnDef) -> HashSet<String> {
    fn root(e: &Expr) -> Option<&str> {
        let Expr::Field { base, .. } = e else { return None };
        match base.as_ref() {
            Expr::Ident { name, .. } => Some(name),
            other => root(other),
        }
    }
    fn blk(b: &Block, out: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
                Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
                Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
                Stmt::Break { .. } => {}
                Stmt::Let { init, .. } => ex(init, out),
                Stmt::Assign { target, value, .. } => {
                    ex(target, out);
                    ex(value, out);
                }
                Stmt::Return { value, .. } => {
                    if let Some(v) = value {
                        ex(v, out);
                    }
                }
                Stmt::Expr(e) => ex(e, out),
                Stmt::While { cond, body, .. } => {
                    ex(cond, out);
                    blk(body, out);
                }
            }
        }
        if let Some(t) = &b.tail {
            ex(t, out);
        }
    }
    fn ex(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::Call { func, args, .. } => {
                if let Expr::Ident { name, .. } = func.as_ref() {
                    if matches!(
                        name.as_str(),
                        "free" | "list_free" | "dict_free" | "bytes_free" | "enum_free" | "struct_free" | "struct_free_box" | "tensor_free" | "any_free"
                            | "thread_free" | "sem_free" | "mutex_free" | "chan_free"
                    ) {
                        for a in args {
                            if let Some(r) = root(a) {
                                out.insert(r.to_string());
                            }
                            if let Expr::Ident { name, .. } = a {
                                out.insert(name.to_string());
                            }
                        }
                    }
                }
                ex(func, out);
                for a in args {
                    ex(a, out);
                }
            }
            Expr::Binary { left, right, .. } => {
                ex(left, out);
                ex(right, out);
            }
            Expr::Unary { expr, .. }
            | Expr::To { expr, .. }
            | Expr::Try { expr, .. }
            | Expr::Field { base: expr, .. } => ex(expr, out),
            Expr::Block(b) | Expr::On { body: b, .. } => blk(b, out),
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                ex(cond, out);
                blk(then_block, out);
                for a in elsifs {
                    ex(&a.cond, out);
                    blk(&a.body, out);
                }
                if let Some(b) = else_block {
                    blk(b, out);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                ex(scrutinee, out);
                for a in arms {
                    ex(&a.body, out);
                }
            }
            Expr::Lambda { body, .. } => ex(body, out),
            _ => {}
        }
    }
    let params: HashSet<&str> = f.params.iter().map(|p| p.name.as_str()).collect();
    let mut all = HashSet::new();
    blk(&f.body, &mut all);
    all.retain(|n| params.contains(n.as_str()));
    all
}

/// Parameters whose `String` field is returned by value (`return p.name`).
fn params_string_field_hand_out(
    f: &FnDef,
    structs: &HashMap<String, crate::ast::StructDef>,
) -> HashSet<String> {
    let param_names: HashSet<String> = f.params.iter().map(|p| p.name.clone()).collect();
    let mut out = HashSet::new();
    let mut note = |e: &Expr| {
        let mut fields = Vec::new();
        let Some(root) = field_chain_root(e, &mut fields) else {
            return;
        };
        if !param_names.contains(root) {
            return;
        }
        let Some(mut ty) = f.params.iter().find(|p| p.name == root).map(|p| p.ty.clone()) else {
            return;
        };
        for fname in &fields {
            ty = match struct_field_type(&ty, fname, structs) {
                Some(t) => t,
                None => return,
            };
        }
        if matches!(
            ty,
            crate::ast::Type::Named { name, args, .. }
                if name == "String" && args.is_empty()
        ) {
            out.insert(root.to_string());
        }
    };
    for st in &f.body.stmts {
        if let Stmt::Return { value: Some(v), .. } = st {
            note(v);
        }
    }
    if let Some(t) = &f.body.tail {
        note(t);
    }
    out
}

fn struct_field_type(
    ty: &crate::ast::Type,
    field: &str,
    structs: &HashMap<String, crate::ast::StructDef>,
) -> Option<crate::ast::Type> {
    let crate::ast::Type::Named { name, args, .. } = ty else {
        return None;
    };
    let sdef = structs.get(name)?;
    if !args.is_empty() {
        return None;
    }
    sdef.fields.iter().find(|f| f.name == field).map(|f| f.ty.clone())
}

fn field_chain_root<'a>(e: &'a Expr, fields: &mut Vec<&'a str>) -> Option<&'a str> {
    match e {
        Expr::Field { base, field, .. } => {
            let root = field_chain_root(base, fields)?;
            fields.push(field);
            Some(root)
        }
        Expr::Ident { name, .. } => Some(name),
        _ => None,
    }
}

thread_local! {
    /// Locals that are the pointer of a `list_get` element. `p.x = v` writes that block.
    static BOX_PLACE: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Parameters typed `&mut Struct`: field assigns write through the shared box.
    static MUT_REF_PLACE: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Parameters `p: &mut T` of a value without a box: `p` names the cell; the value lives
    /// in `env` and every rebinding is written back (`sal_cell_set`).
    static CELL_PARAMS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Per callee: which parameters take a cell (`scalarize::FnSig::cell`).
    static CELL_SIGS: RefCell<HashMap<String, Vec<bool>>> = RefCell::new(HashMap::new());
    /// Locals of a type without a box whose `&mut` is kept (`r = &mut x`, `H(&mut x)`): each
    /// lives in a cell for the whole call (local name -> cell ssa). Reads are `sal_cell_get`,
    /// writes `sal_cell_set`, and `&mut x` is the cell.
    static CELL_LOCALS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    /// Locals that hold such a cell (`r = &mut x`): `*r` and `r.f` go through it.
    static REF_CELLS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// Per callee: which parameters are `&mut` (`scalarize::FnSig::mut_ref`).
    static MUT_SIGS: RefCell<HashMap<String, Vec<bool>>> = RefCell::new(HashMap::new());
}

fn string_type(span: crate::span::Span) -> Type {
    Type::Named { name: "String".into(), args: Vec::new(), span }
}

/// `*r = v` with `r: &mut String`: the target is a `String` in a cell.
fn deref_pointee_string(target: &Expr, strings: &StringEnv) -> bool {
    let Expr::Unary { op: UnOp::Deref, expr, .. } = target else { return false };
    let sp = expr.span();
    matches!(strings.types.get(&(sp.start, sp.end)), Some(Type::Ref { inner, .. })
        if matches!(inner.as_ref(), Type::Named { name, args, .. } if name == "String" && args.is_empty()))
}

/// The enum that the reference `r` points at.
fn pointee_enum(r: &Expr, strings: &StringEnv) -> Option<Type> {
    match strings.expr_type(r)? {
        Type::Ref { inner, .. } if matches!(inner.as_ref(), Type::Named { name, .. } if strings.enums.contains_key(name)) => {
            Some(inner.as_ref().clone())
        }
        _ => None,
    }
}

/// SPEC «Memoria»: `*r = v` releases the value that `r` pointed at before writing `v`: a `String`,
/// an enum, or a one-field struct around one.
fn drop_cell_string(target: &Expr, cell: &str, strings: &StringEnv, counter: &mut u32, instructions: &mut Vec<IrInst>) {
    if deref_pointee_string(target, strings) {
        let old = cell_get(cell, counter, instructions);
        emit_owned_value_drop(&old, &string_type(target.span()), strings, counter, instructions);
        return;
    }
    let Expr::Unary { op: UnOp::Deref, expr, .. } = target else { return };
    if let Some(ty) = pointee_enum(expr, strings) {
        let old = cell_get(cell, counter, instructions);
        emit_owned_value_drop(&old, &ty, strings, counter, instructions);
        return;
    }
    // A one-field struct is its field.
    let field = strings
        .expr_type(expr)
        .and_then(|t| strings.struct_name_for_type(t))
        .and_then(|sn| strings.structs.get(&sn))
        .filter(|sd| is_transparent_struct(sd))
        .map(|sd| sd.fields[0].ty.clone());
    if let Some(ty) = field {
        let old = cell_get(cell, counter, instructions);
        emit_owned_value_drop(&old, &ty, strings, counter, instructions);
    }
}

/// `*p` with `p` a cell parameter, as an assignment target.
fn deref_cell_target(target: &Expr) -> Option<String> {
    let Expr::Unary { op: UnOp::Deref, expr, .. } = target else { return None };
    let Expr::Ident { name, .. } = expr.as_ref() else { return None };
    (CELL_PARAMS.with(|c| c.borrow().contains(name)) || is_ref_cell(name)).then(|| name.clone())
}

fn deref_field_cell<'a>(target: &'a Expr, strings: &StringEnv) -> Option<&'a Expr> {
    let Expr::Unary { op: UnOp::Deref, expr, .. } = target else { return None };
    (!matches!(expr.as_ref(), Expr::Ident { .. }) && is_cell_handle(expr, strings))
        .then_some(expr.as_ref())
}

/// `*r = v` with `r` the address of a block: `r` and the type of the value in it.
fn deref_block_target<'a>(target: &'a Expr, strings: &StringEnv) -> Option<(&'a Expr, Type)> {
    let Expr::Unary { op: UnOp::Deref, expr, .. } = target else { return None };
    let ty = peel_ref_ty(strings.expr_type(expr)?).clone();
    block_words(&ty, strings).is_some().then_some((expr.as_ref(), ty))
}

/// The size of the block of a `ty`, as `sal_block_swap` takes it: the fields of a struct, or the
/// code of a container.
fn block_words(ty: &Type, strings: &StringEnv) -> Option<i64> {
    if let Type::Named { name, args, .. } | Type::Qualified { name, args, .. } = ty {
        match (name.as_str(), args.len()) {
            ("List", 1) => return Some(0),
            ("Dict", 2) => return Some(-1),
            ("Bytes", 0) => return Some(-2),
            ("any", 1) => return Some(-3),
            _ => {}
        }
    }
    if strings.enum_name_for_type(ty).is_some() {
        return None;
    }
    let sd = strings.structs.get(&strings.struct_name_for_type(ty)?)?;
    (sd.fields.len() > 1).then_some(sd.fields.len() as i64)
}

/// A call that returns a block its caller owns: the element `pop` takes out of a list, or the
/// payload taken out of an enum (the ones `scalarize` keeps in `copies`).
fn hands_block_over(e: &Expr) -> bool {
    let Expr::Call { func, .. } = e else { return false };
    matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "list_pop" | "enum_take"))
}

/// The fields of the struct value `v`, which is moved: `v` may be a block of its own (`xs.pop()`),
/// so its box goes, and those of the structs in its fields. `scalarize` drops the releases of a
/// value in slots.
fn take_fields(v: &str, sn: &str, strings: &StringEnv, counter: &mut u32, instructions: &mut Vec<IrInst>) -> Vec<String> {
    let types: Vec<Type> = strings.structs[sn].fields.iter().map(|f| f.ty.clone()).collect();
    let mut fields = extract_fields(v, sn, types.len(), counter, instructions);
    for (field, ty) in fields.iter_mut().zip(&types) {
        if let Some(inner) = crate::scalarize::agg_struct(ty, &strings.structs) {
            let parts = take_fields(field, &inner, strings, counter, instructions);
            *counter += 1;
            *field = format!("t{counter}");
            instructions.push(IrInst::Aggregate { dest: field.clone(), struct_name: inner, fields: parts });
        }
    }
    instructions.push(IrInst::Call { dest: None, func: "sal_struct_free_box".into(), args: vec![v.to_string()] });
    fields
}

/// Writes the whole value `v` in the block `place` and releases the value it replaces. A struct
/// that `scalarize` may keep in slots goes field by field, as `p.f = v`; the rest exchange their
/// blocks.
fn store_block(place: &str, v: &str, ty: &Type, strings: &StringEnv, counter: &mut u32, instructions: &mut Vec<IrInst>) {
    let konst = |value: i64, counter: &mut u32, instructions: &mut Vec<IrInst>| {
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::ConstInt { dest: dest.clone(), value });
        dest
    };
    if let Some(sn) = crate::scalarize::agg_struct(ty, &strings.structs) {
        let sd = strings.structs[&sn].clone();
        let fields = take_fields(v, &sn, strings, counter, instructions);
        emit_user_drop(place, &sd, counter, instructions);
        for (i, field) in fields.into_iter().enumerate() {
            *counter += 1;
            let old = format!("t{counter}");
            instructions.push(IrInst::Extract { dest: old.clone(), base: place.to_string(), struct_name: sn.clone(), field_index: i as u32 });
            emit_owned_value_drop(&old, &sd.fields[i].ty, strings, counter, instructions);
            emit_flat_block_drop(&old, &sd.fields[i].ty, false, strings, instructions);
            let index = konst(i as i64, counter, instructions);
            instructions.push(IrInst::Call { dest: None, func: "sal_struct_set".into(), args: vec![place.to_string(), index, field] });
        }
        return;
    }
    let words = konst(block_words(ty, strings).unwrap_or(0), counter, instructions);
    instructions.push(IrInst::Call { dest: None, func: "sal_block_swap".into(), args: vec![place.to_string(), v.to_string(), words] });
    emit_owned_value_drop(v, ty, strings, counter, instructions);
    emit_flat_block_drop(v, ty, false, strings, instructions);
}

/// `name` was rebound to `value`: a cell parameter writes it through to the caller.
fn cell_write_back(name: &str, value: &str, instructions: &mut Vec<IrInst>) {
    if CELL_PARAMS.with(|c| c.borrow().contains(name)) {
        instructions.push(IrInst::Call {
            dest: None,
            func: "sal_cell_set".into(),
            args: vec![name.to_string(), value.to_string()],
        });
    } else if let Some(cell) = cell_local(name) {
        instructions.push(IrInst::Call {
            dest: None,
            func: "sal_cell_set".into(),
            args: vec![cell, value.to_string()],
        });
    }
}

/// The cell of a local whose `&mut` is kept (`CELL_LOCALS`).
fn cell_local(name: &str) -> Option<String> {
    CELL_LOCALS.with(|c| c.borrow().get(name).cloned())
}

fn is_ref_cell(name: &str) -> bool {
    REF_CELLS.with(|r| r.borrow().contains(name))
}

fn cell_param_alias(e: &Expr) -> Option<String> {
    let Expr::Ident { name, .. } = e else { return None };
    CELL_PARAMS.with(|c| c.borrow().contains(name)).then(|| name.clone())
}

/// The expression is a cell handle: `&mut x` of a cell local, a local holding one (`r`), or a
/// struct field `&'a mut T` of a type without a box (`h.r`).
/// `list_get(&mut xs, i)` (what `xs.get_mut(i)` becomes) typed `&mut T` with `T` a cell type.
fn is_list_slot_call(e: &Expr, strings: &StringEnv) -> bool {
    let Expr::Call { func, args, span, .. } = e else { return false };
    matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_get")
        && matches!(args.first(), Some(Expr::Unary { op: UnOp::RefMut, .. }))
        && matches!(strings.types.get(&(span.start, span.end)), Some(Type::Ref { mutable: true, inner, .. })
            if crate::scalarize::is_cell_type(inner, &strings.structs))
}

// A transparent field shares the word of its enclosing value. Follow only
// transparent projections; a normal boxed field has a different location.
fn transparent_cell_source<'a>(e: &'a Expr, strings: &StringEnv) -> Option<&'a Expr> {
    let Expr::Field { base, .. } = e else { return None };
    let sn = struct_name_of_base(base, strings)?;
    let wrapper = strings.structs.get(&sn)?;
    // A boxed field already has an address. Only cell-backed fields share
    // the wrapper's storage when reborrowed.
    if !is_transparent_struct(wrapper)
        || !crate::scalarize::is_cell_type(&wrapper.fields[0].ty, &strings.structs)
    {
        return None;
    }
    if cell_param_alias(base).is_some()
        || matches!(base.as_ref(), Expr::Ident { name, .. } if cell_local(name).is_some())
        || is_cell_handle(base, strings)
    {
        Some(base)
    } else {
        transparent_cell_source(base, strings)
    }
}

/// The block and the slot of the field place `e` (`p.n`) when its `&mut` is the address of a word
/// of its own: a value without a box, in a struct that stays a heap block (`ref_choice`). A
/// transparent level shares the word of the place around it.
fn field_slot<'a>(e: &'a Expr, strings: &StringEnv) -> Option<(&'a Expr, usize)> {
    let (base, idx) = kept_field(e, strings)?;
    let sn = struct_name_of_base(base, strings)?;
    let named = Type::Named { name: sn, args: vec![], span: Default::default() };
    crate::scalarize::agg_struct(&named, &strings.structs).is_none().then_some((base, idx))
}

/// `field_slot`, whether or not the struct stays a block.
fn kept_field<'a>(e: &'a Expr, strings: &StringEnv) -> Option<(&'a Expr, usize)> {
    let Expr::Field { base, field, .. } = e else { return None };
    let sd = strings.structs.get(&struct_name_of_base(base, strings)?)?;
    let idx = struct_field_index(sd, field)?;
    let ty = &sd.fields[idx].ty;
    if matches!(ty, Type::Ref { .. }) || !crate::scalarize::is_cell_type(ty, &strings.structs) {
        return None;
    }
    if is_transparent_struct(sd) {
        return kept_field(base, strings);
    }
    Some((base, idx))
}

/// `r` in `&mut *r` when it holds a cell: the reborrow is the same address.
fn reborrowed_cell<'a>(e: &'a Expr, strings: &StringEnv) -> Option<&'a Expr> {
    let Expr::Unary { op: UnOp::Deref, expr, .. } = e else { return None };
    (cell_param_alias(expr).is_some() || is_cell_handle(expr, strings)).then_some(expr.as_ref())
}

/// The struct that keeps the word of the field place `e` (`kept_field`).
pub(crate) fn kept_field_owner(e: &Expr, strings: &StringEnv) -> Option<String> {
    let (base, _) = kept_field(e, strings)?;
    struct_name_of_base(base, strings)
}

/// Whether what `call` gives back may hold the `&mut` it was given: a reference, or a struct that
/// keeps one. The argument is then the place itself, not a cell for the time of the call.
pub(crate) fn call_keeps_refs(call: &Expr, strings: &StringEnv) -> bool {
    strings.expr_type(call).is_some_and(|t| holds_ref(t, &strings.structs, 0))
}

fn holds_ref(ty: &Type, structs: &HashMap<String, StructDef>, depth: u32) -> bool {
    match ty {
        Type::Ref { .. } => true,
        Type::Named { name, args, .. } => {
            depth < 8
                && (args.iter().any(|a| holds_ref(a, structs, depth + 1))
                    || structs.get(name).is_some_and(|d| d.fields.iter().any(|f| holds_ref(&f.ty, structs, depth + 1))))
        }
        _ => false,
    }
}

fn is_cell_handle(e: &Expr, strings: &StringEnv) -> bool {
    match e {
        Expr::Unary { op: UnOp::RefMut, expr, .. } => {
            matches!(expr.as_ref(), Expr::Ident { name, .. } if cell_local(name).is_some() || is_ref_cell(name))
                || cell_param_alias(expr).is_some()
                || transparent_cell_source(expr, strings).is_some()
                || field_slot(expr, strings).is_some()
                || reborrowed_cell(expr, strings).is_some()
        }
        Expr::Ident { name, .. } => is_ref_cell(name),
        // `xs.get_mut(i)` of a `T` without a block of its own: the element's word (SPEC «Memoria»).
        Expr::Call { .. } if is_list_slot_call(e, strings) => true,
        // Mutable slot-producing builtins return a cell handle for cell/enum payloads.
        Expr::Call { func, span, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. }
                if matches!(name.as_str(), "list_option_get_mut" | "dict_at_mut" | "dict_setdefault" | "$dict_scalar_slot" | "$dict_nested_slot" | "mutex_enter" | ARRAY_STRING_AT_MUT)
                    || strings.fn_cell_rets.contains(name)) =>
        {
            matches!(strings.types.get(&(span.start, span.end)), Some(Type::Ref { mutable: true, inner, .. })
                if crate::scalarize::is_cell_type(inner, &strings.structs)
                    || matches!(inner.as_ref(), Type::Named { name, .. } if strings.enums.contains_key(name)))
        }
        Expr::Field { base, field, .. } => struct_name_of_base(base, strings)
            .and_then(|sn| strings.structs.get(&sn).and_then(|d| d.fields.iter().find(|f| &f.name == field).cloned()))
            .is_some_and(|fd| {
                matches!(&fd.ty, Type::Ref { mutable: true, inner, .. }
                    if crate::scalarize::is_cell_type(inner, &strings.structs))
            }),
        // `r = if c { &mut a } else { &mut b }`: the cell of the one the branch chose.
        Expr::If { then_block, elsifs, else_block, .. } => {
            tail_is_cell_handle(then_block, strings)
                || elsifs.iter().any(|x| tail_is_cell_handle(&x.body, strings))
                || else_block.as_ref().is_some_and(|b| tail_is_cell_handle(b, strings))
        }
        Expr::Match { arms, .. } => arms.iter().any(|a| leaf_is_cell_handle(&a.body, strings)),
        Expr::Block(b) => tail_is_cell_handle(b, strings),
        _ => false,
    }
}

fn tail_is_cell_handle(b: &Block, strings: &StringEnv) -> bool {
    b.tail.as_ref().is_some_and(|t| leaf_is_cell_handle(t, strings))
}

/// What a branch is worth: a handle, or a `&mut` parameter that is a cell.
fn leaf_is_cell_handle(e: &Expr, strings: &StringEnv) -> bool {
    cell_param_alias(e).is_some() || is_cell_handle(e, strings)
}

/// `if c { a } else { &mut b }` with `a` a cell parameter: naming `a` would read its value, so
/// each branch lends it again (`&mut a` is its cell). None when no branch names one.
fn lend_cell_params(e: &Expr) -> Option<Expr> {
    fn tail(b: &mut Block) -> bool {
        b.tail.as_mut().is_some_and(|t| leaf(t))
    }
    fn leaf(e: &mut Expr) -> bool {
        if cell_param_alias(e).is_some() {
            let span = e.span();
            let name = std::mem::replace(e, Expr::Int { value: 0, span });
            *e = Expr::Unary { op: UnOp::RefMut, expr: Box::new(name), span };
            return true;
        }
        branches(e)
    }
    fn branches(e: &mut Expr) -> bool {
        match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                let mut hit = tail(then_block);
                for x in elsifs {
                    hit |= tail(&mut x.body);
                }
                hit | else_block.as_mut().is_some_and(tail)
            }
            Expr::Match { arms, .. } => arms.iter_mut().fold(false, |hit, a| leaf(&mut a.body) | hit),
            Expr::Block(b) => tail(b),
            _ => false,
        }
    }
    if !names_cell_param(e) {
        return None;
    }
    let mut out = e.clone();
    branches(&mut out).then_some(out)
}

/// Whether a branch of `e` is worth a cell parameter (`lend_cell_params`), without copying it.
fn names_cell_param(e: &Expr) -> bool {
    let tail = |b: &Block| b.tail.as_ref().is_some_and(|t| cell_param_alias(t).is_some() || names_cell_param(t));
    match e {
        Expr::If { then_block, elsifs, else_block, .. } => {
            tail(then_block) || elsifs.iter().any(|x| tail(&x.body)) || else_block.as_ref().is_some_and(tail)
        }
        Expr::Match { arms, .. } => {
            arms.iter().any(|a| cell_param_alias(&a.body).is_some() || names_cell_param(&a.body))
        }
        Expr::Block(b) => tail(b),
        _ => false,
    }
}

/// `v`, the lowering of an operand that is read: a local `&mut T` of a cell type is named by its
/// cell, and reading it loads the value, as naming a `&mut` parameter does.
fn read_operand(e: &Expr, v: String, counter: &mut u32, instructions: &mut Vec<IrInst>) -> String {
    match e {
        Expr::Ident { name, .. } if is_ref_cell(name) => cell_get(&v, counter, instructions),
        _ => v,
    }
}

fn cell_get(cell: &str, counter: &mut u32, instructions: &mut Vec<IrInst>) -> String {
    *counter += 1;
    let v = format!("t{counter}");
    instructions.push(IrInst::Call {
        dest: Some(v.clone()),
        func: "sal_cell_get".into(),
        args: vec![cell.to_string()],
    });
    v
}

/// The local whose word the place `e` is: itself, or the one a chain of one-field structs starts
/// from (`w.v` with `struct W { v: Int }`).
fn cell_root<'a>(e: &'a Expr, strings: &StringEnv) -> Option<&'a str> {
    match e {
        Expr::Ident { name, .. } => Some(name),
        Expr::Field { base, .. } => {
            let sd = strings.structs.get(&struct_name_of_base(base, strings)?)?;
            let word = is_transparent_struct(sd)
                && !matches!(sd.fields[0].ty, Type::Ref { .. })
                && crate::scalarize::is_cell_type(&sd.fields[0].ty, &strings.structs);
            let owned = !matches!(strings.expr_type(base), Some(Type::Ref { .. }));
            if word && owned { cell_root(base, strings) } else { None }
        }
        _ => None,
    }
}

/// Locals of `f` whose `&mut` is kept somewhere other than as a direct argument for a cell
/// parameter, and whose type has no box (SPEC «Liberación de locales»).
fn collect_cell_locals(f: &FnDef, strings: &StringEnv) -> Vec<String> {
    let params: HashSet<&str> = f.params.iter().map(|p| p.name.as_str()).collect();
    let mut kept: Vec<String> = Vec::new();
    let mut direct: HashMap<String, usize> = HashMap::new();
    let mut total: HashMap<String, usize> = HashMap::new();
    let mut body = f.body.clone();
    crate::specialize::walk_block(
        &mut body,
        &mut |e| {
            if let Expr::Call { func, args, .. } = &*e {
                if let Expr::Ident { name: fname, .. } = func.as_ref() {
                    let flags = CELL_SIGS.with(|c| c.borrow().get(fname).cloned()).unwrap_or_default();
                    let keeps = flags.contains(&true) && call_keeps_refs(e, strings);
                    for (i, a) in args.iter().enumerate() {
                        if !flags.get(i).copied().unwrap_or(false) {
                            continue;
                        }
                        let inner = match a {
                            Expr::Unary { op: UnOp::RefMut, expr, .. } => expr.as_ref(),
                            _ => a,
                        };
                        if let Some(name) = cell_root(inner, strings) {
                            if strings.fn_cell_rets.contains(fname) || (matches!(a, Expr::Unary { .. }) && keeps) {
                                // A returned cell can outlive the call. Its owned
                                // local argument must not use a temporary cell.
                                if !params.contains(name)
                                    && strings.expr_type(inner).is_some_and(|t|
                                        !matches!(t, Type::Ref { .. })
                                            && crate::scalarize::is_cell_type(t, &strings.structs))
                                    && !kept.iter().any(|k| k == name)
                                {
                                    kept.push(name.to_string());
                                }
                            } else if matches!(a, Expr::Unary { op: UnOp::RefMut, .. }) {
                                *direct.entry(name.to_string()).or_default() += 1;
                            }
                        }
                    }
                }
            }
            if let Expr::Unary { op: UnOp::RefMut, expr, .. } = e {
                if let Some(name) = cell_root(expr, strings) {
                    if params.contains(name) {
                        return;
                    }
                    let cell_ty = strings
                        .expr_type(expr)
                        .is_some_and(|ty| !matches!(ty, Type::Ref { mutable: true, .. })
                            && crate::scalarize::is_cell_type(ty, &strings.structs));
                    if cell_ty {
                        *total.entry(name.to_string()).or_default() += 1;
                    }
                }
            }
        },
        &mut |_| {},
    );
    for (name, n) in &total {
        if *n > direct.get(name).copied().unwrap_or(0) && !kept.contains(name) {
            kept.push(name.clone());
        }
    }
    kept.sort();
    kept
}

fn insert_cell_frees(insts: &mut Vec<IrInst>, cells: &[String]) {
    for inst in insts.iter_mut() {
        match inst {
            IrInst::If { then_body, else_body, .. } => {
                insert_cell_frees(then_body, cells);
                insert_cell_frees(else_body, cells);
            }
            IrInst::While { cond_insts, body, .. } => {
                insert_cell_frees(cond_insts, cells);
                insert_cell_frees(body, cells);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms.iter_mut() {
                    insert_cell_frees(&mut arm.body, cells);
                }
                insert_cell_frees(default_body, cells);
            }
            IrInst::KernelGrid { body, .. } => insert_cell_frees(body, cells),
            _ => {}
        }
    }
    let mut i = 0;
    while i < insts.len() {
        if matches!(insts[i], IrInst::Return { .. }) {
            for c in cells {
                insts.insert(
                    i,
                    IrInst::Call { dest: None, func: "sal_cell_free".into(), args: vec![c.clone()] },
                );
                i += 1;
            }
        }
        i += 1;
    }
}

/// The arguments of a call to `fname` that go in a cell: `&mut x` (or `x` itself, the receiver
/// of a `&mut self` method or a cell parameter passed on) for a parameter that takes a cell.
fn cell_call_args(fname: &str, args: &[Expr], env: &HashMap<String, String>) -> Vec<(usize, String)> {
    let Some(flags) = CELL_SIGS.with(|c| c.borrow().get(fname).cloned()) else {
        return Vec::new();
    };
    args.iter()
        .enumerate()
        .filter(|(i, _)| flags.get(*i).copied().unwrap_or(false))
        .filter_map(|(i, a)| {
            let inner = match a {
                Expr::Unary { op: UnOp::RefMut, expr, .. } => expr.as_ref(),
                other => other,
            };
            match inner {
                Expr::Ident { name, .. } if env.contains_key(name) && !is_ref_cell(name) && cell_local(name).is_none() => Some((i, name.clone())),
                _ => None,
            }
        })
        .collect()
}

/// The arguments of a call to `fname` that lend a field place `a.b…` (`&mut a.b`, or `a.b` as
/// the receiver of a `&mut self` method) and that the call has to write back: with `true`, the
/// field holds a value without a box and goes in a cell; with `false`, the field is a struct
/// inside an owned local, which the callee changes in its own copy (scalarize) and the caller
/// stores back (only for a struct field: a `List` or `Dict` handle does not move). A place
/// inside a block (a box or `&mut` root, or behind a reference field) is
/// written in place by the callee and needs neither.
fn place_call_args(
    fname: &str,
    args: &[Expr],
    env: &HashMap<String, String>,
    strings: &StringEnv,
) -> Vec<(usize, Expr, bool)> {
    let cells = CELL_SIGS.with(|c| c.borrow().get(fname).cloned()).unwrap_or_default();
    let muts = MUT_SIGS.with(|c| c.borrow().get(fname).cloned()).unwrap_or_default();
    args.iter()
        .enumerate()
        .filter_map(|(i, a)| {
            let cell = cells.get(i).copied().unwrap_or(false);
            if !cell && !muts.get(i).copied().unwrap_or(false) {
                return None;
            }
            let inner = match a {
                Expr::Unary { op: UnOp::RefMut, expr, .. } => expr.as_ref(),
                other => other,
            };
            if !matches!(inner, Expr::Field { .. }) {
                return None;
            }
            // A projection through transparent one-field wrappers may already be the
            // caller's cell (for example &mut self.db when self: &mut App and both
            // App and Db are transparent). Wrapping that pointer in another temporary
            // cell would make the callee mutate the pointer value instead of the field.
            if cell && transparent_cell_source(inner, strings).is_some() {
                return None;
            }
            // `&mut p.n` in a struct that stays a block is the address of the word itself.
            if cell && matches!(a, Expr::Unary { .. }) && field_slot(inner, strings).is_some() {
                return None;
            }
            let (root, steps) = field_path_steps(inner, env, strings)?;
            if !cell {
                let in_block = written_in_place(&root, strings)
                    || CELL_PARAMS.with(|c| c.borrow().contains(&root))
                    || steps.iter().any(|s| matches!(s.ty, Type::Ref { .. }));
                let leaf_struct = steps.last().and_then(|s| struct_of_type(&s.ty, strings)).and_then(|sn| {
                    strings.structs.get(&sn).map(|d| !is_transparent_struct(d))
                });
                if in_block || leaf_struct != Some(true) {
                    return None;
                }
            }
            Some((i, inner.clone(), cell))
        })
        .collect()
}

fn arena_leave() -> IrInst {
    IrInst::Call {
        dest: None,
        func: "sal_arena_leave".into(),
        args: vec![],
    }
}

fn insert_arena_leaves(insts: &mut Vec<IrInst>) {
    for inst in insts.iter_mut() {
        match inst {
            IrInst::If { then_body, else_body, .. } => {
                insert_arena_leaves(then_body);
                insert_arena_leaves(else_body);
            }
            IrInst::While { cond_insts, body, .. } => {
                insert_arena_leaves(cond_insts);
                insert_arena_leaves(body);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms.iter_mut() {
                    insert_arena_leaves(&mut arm.body);
                }
                insert_arena_leaves(default_body);
            }
            IrInst::KernelGrid { body, .. } => insert_arena_leaves(body),
            _ => {}
        }
    }
    let mut i = 0;
    while i < insts.len() {
        if matches!(insts[i], IrInst::Return { .. }) {
            insts.insert(i, arena_leave());
            i += 2;
        } else {
            i += 1;
        }
    }
}

fn is_arena_leave(inst: &IrInst) -> bool {
    matches!(inst, IrInst::Call { func, dest: None, .. } if func == "sal_arena_leave")
}

fn sink_arena_leaves(insts: &mut Vec<IrInst>) {
    for inst in insts.iter_mut() {
        match inst {
            IrInst::If { then_body, else_body, .. } => {
                sink_arena_leaves(then_body);
                sink_arena_leaves(else_body);
            }
            IrInst::While { cond_insts, body, .. } => {
                sink_arena_leaves(cond_insts);
                sink_arena_leaves(body);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms.iter_mut() {
                    sink_arena_leaves(&mut arm.body);
                }
                sink_arena_leaves(default_body);
            }
            IrInst::KernelGrid { body, .. } => sink_arena_leaves(body),
            _ => {}
        }
    }
    let Some(ret) = insts.iter().rposition(|i| matches!(i, IrInst::Return { .. })) else {
        return;
    };
    let Some(leave) = insts[..ret].iter().rposition(is_arena_leave) else {
        return;
    };
    if leave + 1 == ret {
        return;
    }
    let inst = insts.remove(leave);
    insts.insert(ret - 1, inst);
}

pub fn sink_arena_leaves_module(m: &mut IrModule) {
    for f in &mut m.functions {
        sink_arena_leaves(&mut f.instructions);
    }
}

fn export_tag(e: &Expr, strings: &StringEnv) -> Option<(i64, String)> {
    let ty = strings.expr_type(e)?;
    let (name, args) = match ty {
        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } => (name.as_str(), args),
        Type::Array(_) | Type::Tensor { .. } | Type::Fn { .. } | Type::Ref { .. } => return None,
    };
    let _ = args;
    match name {
        "Int" | "Float" | "Bool" | "Unit" | "Symbol" => None,
        "String" => Some((1, String::new())),
        "List" => Some((2, String::new())),
        "Dict" => Some((3, String::new())),
        "Bytes" => Some((4, String::new())),
        "Tensor" | "any" => None,
        other if strings.enums.contains_key(other) => Some((5, String::new())),
        other => struct_desc(other, &strings.structs, &strings.enums).map(|d| (6, d)),
    }
}

fn export_keep_args(
    fname: &str,
    args: &[Expr],
    arg_names: &mut [String],
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
    strings: &StringEnv,
) {
    let idxs: &[usize] = match fname {
        "list_push" => &[1],
        "list_set" => &[2],
        // The key is copied by `sal_dict_put` itself, into the dict's allocator.
        "dict_put" => &[2],
        _ => return,
    };
    if !ARENA_EXPORT.with(|active| *active.borrow()) {
        return;
    }
    let Some(mut owner) = arg_names.first().cloned() else {
        return;
    };
    // Mutable container receivers can be represented by a reference cell. The
    // runtime export needs the container handle itself so it can find the
    // allocator that owns the container, not the address of the reference cell.
    // Dereference only actual cell handles. A &mut Dict parameter already
    // names the Dict container; treating every reference as a cell reads the
    // first word of the Dict header as though it were a SalCell.
    if args.first().is_some_and(|arg| is_cell_handle(arg, strings)) {
        owner = cell_get(&owner, counter, instructions);
    }
    for &i in idxs {
        if i >= args.len() || i >= arg_names.len() {
            continue;
        }
        let Some((tag, desc)) = export_tag(&args[i], strings) else {
            continue;
        };
        let mut raw = arg_names[i].clone();
        if is_cell_handle(&args[i], strings) {
            raw = cell_get(&raw, counter, instructions);
        }
        let desc_ssa = if desc.is_empty() {
            "0".to_string()
        } else {
            *counter += 1;
            let d = format!("t{counter}");
            instructions.push(IrInst::ConstString {
                dest: d.clone(),
                value: desc,
            });
            d
        };
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::Call {
            dest: Some(dest.clone()),
            func: "sal_arena_export".into(),
            args: vec![owner.clone(), raw, tag.to_string(), desc_ssa],
        });
        arg_names[i] = dest;
    }
}

/// The fn being lowered and its parameter modes. An `if` branch releases the struct
/// locals it declares when it ends (`block_struct_drops`); that needs the whole fn's moves.
/// The fn being lowered. The mode maps cover the module and its callees: shared, not copied
/// per fn or per block.
struct ScopeCtx {
    f: FnDef,
    param_modes: Rc<HashMap<String, Vec<ParamMode>>>,
}

thread_local! {
    static ARENA_EXPORT: RefCell<bool> = RefCell::new(false);
    static SCOPE_CTX: RefCell<Option<ScopeCtx>> = const { RefCell::new(None) };
    /// The `if` branches being lowered, outermost first, each with the names bound before it.
    /// A `return` releases their struct locals.
    static OPEN_BRANCHES: RefCell<Vec<(Block, HashSet<String>)>> = const { RefCell::new(Vec::new()) };
}

fn lower_fn(
    f: &FnDef,
    fn_names: &HashMap<String, ()>,
    base: &StringEnv,
    param_modes: &Rc<HashMap<String, Vec<ParamMode>>>,
) -> IrFunction {
    ARENA_EXPORT.with(|active| *active.borrow_mut() = f.arena);
    SCOPE_CTX.with(|c| {
        *c.borrow_mut() = Some(ScopeCtx {
            f: f.clone(),
            param_modes: param_modes.clone(),
        })
    });
    let mut instructions = Vec::new();
    let mut regions = Vec::new();
    let mut counter = 0u32;
    let mut env: HashMap<String, String> = HashMap::new();
    let mut tensors: HashMap<String, TensorInfo> = HashMap::new();
    let mut dim_params: Vec<String> = Vec::new();
    let mut host_literals: Vec<IrHostLiteral> = Vec::new();
    let mut strings = base.clone();
    strings.seed_params(&f.params);
    BOX_PLACE.with(|b| *b.borrow_mut() = box_places(f, &strings));
    MUT_REF_PLACE.with(|m| {
        *m.borrow_mut() = f
            .params
            .iter()
            .filter_map(|p| match &p.ty {
                Type::Ref { mutable: true, inner, .. } => strings
                    .struct_name_for_type(inner)
                    .and_then(|sn| strings.structs.get(&sn))
                    .filter(|sd| !is_transparent_struct(sd))
                    .map(|_| p.name.clone()),
                _ => None,
            })
            .collect();
    });

    let cell_flags = strings.fn_sigs.get(&f.name).map(|s| s.cell.clone()).unwrap_or_default();
    CELL_SIGS.with(|c| {
        *c.borrow_mut() = strings
            .fn_sigs
            .iter()
            .filter(|(_, s)| s.cell.iter().any(|b| *b))
            .map(|(k, s)| (k.clone(), s.cell.clone()))
            .collect();
    });
    MUT_SIGS.with(|c| {
        *c.borrow_mut() = strings
            .fn_sigs
            .iter()
            .filter(|(_, s)| s.mut_ref.iter().any(|b| *b))
            .map(|(k, s)| (k.clone(), s.mut_ref.clone()))
            .collect();
    });
    CELL_PARAMS.with(|c| c.borrow_mut().clear());
    REF_CELLS.with(|r| r.borrow_mut().clear());
    CELL_LOCALS.with(|c| c.borrow_mut().clear());
    for name in collect_cell_locals(f, &strings) {
        counter += 1;
        let zero = format!("t{counter}");
        instructions.push(IrInst::ConstInt { dest: zero.clone(), value: 0 });
        counter += 1;
        let cell = format!("t{counter}");
        instructions.push(IrInst::Call {
            dest: Some(cell.clone()),
            func: "sal_cell_new".into(),
            args: vec![zero],
        });
        CELL_LOCALS.with(|c| c.borrow_mut().insert(name, cell));
    }
    for (i, p) in f.params.iter().enumerate() {
        env.insert(p.name.clone(), p.name.clone());
        if cell_flags.get(i).copied().unwrap_or(false) {
            // The value of `*p` is read once; writes go back through the cell.
            counter += 1;
            let v = format!("t{counter}");
            instructions.push(IrInst::Call {
                dest: Some(v.clone()),
                func: "sal_cell_get".into(),
                args: vec![p.name.clone()],
            });
            env.insert(p.name.clone(), v);
            CELL_PARAMS.with(|c| c.borrow_mut().insert(p.name.clone()));
        }
        if let Type::Tensor {
            elem, dims, place, ..
        } = peel_ref_ty(&p.ty)
        {
            let concrete = dims.iter().map(|_| None).collect();
            for (i, d) in dims.iter().enumerate() {
                if matches!(d, Dim::Dynamic) {
                    let name = format!("{}_d{i}", p.name);
                    if !dim_params.contains(&name) {
                        dim_params.push(name.clone());
                    }
                    if !env.contains_key(&name) {
                        // The axis is a dim_param, not a constant. Selfhost names it as-is.
                        env.insert(name.clone(), name);
                    }
                }
            }
            tensors.insert(
                p.name.clone(),
                TensorInfo {
                    elem: *elem,
                    dims: dims.clone(),
                    place: place.clone(),
                    concrete,
                },
            );
        }
    }

    // Rust's drop flags for a partial move: a field of a struct local moved on some path is
    // released at the scope end only where it was not moved (`__fmv:p.f`, 1 until a move).
    FIELD_FLAG_ZERO.with(|z| z.borrow_mut().clear());
    FIELD_MOVES.with(|m| {
        let mut m = m.borrow_mut();
        m.clear();
        let locals = field_flag_locals(f, &strings);
        let moves = crate::borrowck::published_moves(&f.name);
        // A local moved whole on some path is not released by the tail: its fields need no flag.
        let whole: HashSet<&str> = moves.iter().filter(|m| !m.place.contains('.')).map(|m| m.place.as_str()).collect();
        // Only a field moved inside a branch or a loop body is moved on some paths only.
        // With a `return` in a branch, any field move is: that `return` may come before it.
        let nested = nested_field_spans(&f.body);
        let early = has_nested_return(&f.body);
        let flagged: HashSet<&str> = moves
            .iter()
            .filter(|m| early || nested.contains(&(m.start, m.end)))
            .map(|m| m.place.as_str())
            .collect();
        for mv in &moves {
            let Some((root, _)) = mv.place.split_once('.') else { continue };
            if !locals.contains_key(root) || whole.contains(root) || !flagged.contains(mv.place.as_str()) {
                continue;
            }
            let key = format!("__fmv:{}", mv.place);
            if !env.contains_key(&key) {
                counter += 1;
                let one = format!("t{counter}");
                instructions.push(IrInst::ConstInt { dest: one.clone(), value: 1 });
                env.insert(key, one);
            }
            m.insert((mv.start, mv.end), mv.place.clone());
        }
    });
    let mut fn_diverged = false;
    for st in &f.body.stmts {
        if lower_stmt(
            st,
            &mut instructions,
            &mut env,
            &mut counter,
            &mut regions,
            &mut tensors,
            &mut dim_params,
            fn_names,
            &mut host_literals,
            &mut strings,
        ) {
            fn_diverged = true;
            break;
        }
    }
    if !fn_diverged {
        if let Some(t) = &f.body.tail {
            let v = lower_expr(
                t,
                &mut instructions,
                &mut env,
                &mut counter,
                &mut regions,
                &mut tensors,
                &mut dim_params,
                fn_names,
                &mut host_literals,
                &mut strings,
            );
            instructions.push(IrInst::Return { value: v });
        }
    }
    let ret = match instructions.last() {
        Some(IrInst::Return { .. }) => instructions.pop(),
        _ => None,
    };
    emit_struct_string_drops(
        f,
        &mut instructions,
        &env,
        &mut counter,
        &strings,
        param_modes,
        &HashSet::new(),
        &HashSet::new(),
        None,
    );
    if let Some(r) = ret {
        instructions.push(r);
    }
    if f.arena {
        insert_arena_leaves(&mut instructions);
        instructions.insert(
            0,
            IrInst::Call {
                dest: None,
                func: "sal_arena_enter".into(),
                args: vec![],
            },
        );
    }
    let cells = CELL_LOCALS.with(|c| {
        let c = c.borrow();
        let mut names = c.keys().collect::<Vec<_>>();
        names.sort();
        names.into_iter().map(|name| c[name].clone()).collect::<Vec<_>>()
    });
    insert_cell_frees(&mut instructions, &cells);
    if !matches!(instructions.last(), Some(IrInst::Return { .. })) {
        for c in cells {
            instructions.push(IrInst::Call { dest: None, func: "sal_cell_free".into(), args: vec![c] });
        }
        // Unit functions can fall through to the backend's implicit return.
        // insert_arena_leaves only visits explicit IR Return instructions;
        // the implicit exit must release its frame after all drops as well.
        if f.arena && !fn_diverged {
            instructions.push(arena_leave());
        }
    }

    let unresolved: Vec<String> = instructions.iter().filter_map(|inst| {
        if let IrInst::Call { func, .. } = inst {
            if func == "sal_unknown" || func == "unknown" { return Some(func.clone()); }
        }
        None
    }).collect();
    if !unresolved.is_empty() {
        eprintln!("IR lowered unresolved callee in function {}", f.name);
    }
    let lowered = IrFunction {
        name: f.name.clone(),
        params: f.params.iter().map(|p| p.name.clone()).collect(),
        instructions,
        regions,
        dim_params,
        host_literals,
    };
    ARENA_EXPORT.with(|active| *active.borrow_mut() = false);
    lowered
}

/// Parameter indices a function returns as the value of some branch tail (`return p` in a
/// branch, or a tail that is `p`). The caller must not release that result: it is the
/// argument it already owns.
pub(crate) fn returns_param_map(prog: &Program) -> HashMap<String, Vec<usize>> {
    let fns: Vec<&FnDef> = prog.items.iter().filter_map(|i| if let Item::Fn(f) = i { Some(f) } else { None }).collect();
    returns_param_map_fns(&fns)
}

/// `returns_param_map` over a list of fns (a module's, or the callees it imports).
pub(crate) fn returns_param_map_fns(fns: &[&FnDef]) -> HashMap<String, Vec<usize>> {
    let mut m = HashMap::new();
    for f in fns {
        let idx: Vec<usize> = f
            .params
            .iter()
            .enumerate()
            .filter(|(_, p)| f.body.tail.as_ref().is_some_and(|t| expr_value_is_param_tail(t, &p.name)))
            .map(|(i, _)| i)
            .collect();
        if !idx.is_empty() {
            m.insert(f.name.clone(), idx);
        }
    }
    // A tail that hands the parameter to a fn that returns it (`id(id(x))`) returns it too.
    loop {
        let mut grew = false;
        for f in fns {
            let Some(tail) = f.body.tail.as_deref() else { continue };
            for (i, p) in f.params.iter().enumerate() {
                if m.get(&f.name).is_some_and(|idx: &Vec<usize>| idx.contains(&i)) {
                    continue;
                }
                if call_passes_param(tail, &p.name, &m) {
                    m.entry(f.name.clone()).or_default().push(i);
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    m
}

/// `g(…, p, …)` or `g(…, h(p), …)` where `g` (and `h`) return the argument at that index.
fn call_passes_param(e: &Expr, param: &str, m: &HashMap<String, Vec<usize>>) -> bool {
    let Expr::Call { func, args, .. } = e else {
        return false;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return false;
    };
    m.get(name).is_some_and(|idx| {
        idx.iter().any(|&i| match args.get(i) {
            Some(Expr::Ident { name: a, .. }) => a == param,
            Some(inner) => call_passes_param(inner, param, m),
            None => false,
        })
    })
}

/// The result aliases an argument the caller does not own: a borrowed parameter, or a field
/// read off one, at an index the callee returns by value.
fn call_aliases_borrowed_arg(f: &FnDef, init: &Expr, strings: &StringEnv) -> bool {
    let Expr::Call { func, args, .. } = init else {
        return false;
    };
    let Expr::Ident { name: callee, .. } = func.as_ref() else {
        return false;
    };
    let Some(idx) = strings.returns_param.get(callee).cloned() else {
        return false;
    };
    idx.iter().any(|&i| match args.get(i) {
        Some(Expr::Ident { name, .. }) => {
            f.params.iter().any(|p| &p.name == name && p.mode != ParamMode::Take)
        }
        Some(Expr::Field { .. }) => true,
        _ => false,
    })
}

/// Struct locals the glue must not release: the result of `list_get(xs, i)` (a borrow of the
/// element), a constructor built only from those fields, a call that recomposes them without
/// taking the struct, and a call that returns one of the caller's borrowed parameters.

fn alias_root(e: &Expr, alias: &HashSet<String>) -> bool {
    match e {
        Expr::Ident { name, .. } => alias.contains(name),
        Expr::Field { base, .. } => alias_root(base, alias),
        _ => false,
    }
}

fn piece_of_alias(e: &Expr, alias: &HashSet<String>) -> bool {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } => true,
        Expr::Ident { name, .. } => alias.contains(name),
        Expr::Field { base, .. } => alias_root(base, alias),
        _ => false,
    }
}

/// `P(o.name, o.n)` where every argument is a borrowed field or a Copy literal.
fn ctor_of_borrowed_fields(init: &Expr, strings: &StringEnv, alias: &HashSet<String>) -> bool {
    let Expr::Call { func, args, .. } = init else {
        return false;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return false;
    };
    strings.structs.contains_key(name)
        && args.iter().all(|a| piece_of_alias(a, alias))
        && args.iter().any(|a| alias_root(a, alias))
}

/// A call that passes an alias and does not store or return that parameter.
fn call_shares_alias(init: &Expr, strings: &StringEnv, alias: &HashSet<String>) -> bool {
    let Expr::Call { func, args, .. } = init else {
        return false;
    };
    let Expr::Ident { name: callee, .. } = func.as_ref() else {
        return false;
    };
    if !strings.fn_struct_rets.contains_key(callee) {
        return false;
    }
    args.iter().enumerate().any(|(i, a)| {
        alias_root(a, alias) && !crate::drops::user_param_owns(callee, i)
    })
}

/// Locals bound to `list_get` or to a `&mut` of a struct (`r = &mut p`, `r = f(&mut p)`): field
/// stores write that block, the referent's, as in Rust.
fn box_places(f: &FnDef, strings: &StringEnv) -> HashSet<String> {
    fn expr(e: &Expr, strings: &StringEnv, out: &mut HashSet<String>) {
        match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                block(then_block, strings, out);
                for a in elsifs {
                    block(&a.body, strings, out);
                }
                if let Some(b) = else_block {
                    block(b, strings, out);
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms {
                    expr(&a.body, strings, out);
                }
            }
            Expr::Block(b) | Expr::On { body: b, .. } => block(b, strings, out),
            _ => {}
        }
    }
    fn is_get(e: &Expr, strings: &StringEnv) -> bool {
        let span = e.span();
        if let Some(Type::Ref { mutable: true, inner, .. }) = strings.types.get(&(span.start, span.end)) {
            let lends_block = strings
                .struct_name_for_type(inner)
                .and_then(|sn| strings.structs.get(&sn))
                .is_some_and(|sd| !is_transparent_struct(sd));
            if lends_block {
                return true;
            }
        }
        matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "list_get" | "list_option_get_ref" | "list_option_get_mut")))
    }
    fn block(b: &Block, strings: &StringEnv, out: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, init, .. } => {
                    if is_get(init, strings) {
                        out.insert(name.clone());
                    }
                    expr(init, strings, out);
                }
                Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } => {
                    if is_get(value, strings) {
                        out.insert(name.clone());
                    } else {
                        out.remove(name);
                    }
                    expr(value, strings, out);
                }
                Stmt::While { body, .. } => block(body, strings, out),
                Stmt::Expr(e) => expr(e, strings, out),
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            expr(t, strings, out);
        }
    }
    let mut out = HashSet::new();
    block(&f.body, strings, &mut out);
    out
}
fn list_alias_locals(f: &FnDef, strings: &StringEnv) -> HashSet<String> {
    fn note(f: &FnDef, name: &str, init: &Expr, strings: &StringEnv, out: &mut HashSet<String>) {
        if !strings.struct_types.contains_key(name) {
            return;
        }
        if call_aliases_borrowed_arg(f, init, strings)
            || ctor_of_borrowed_fields(init, strings, out)
            || call_shares_alias(init, strings, out)
        {
            out.insert(name.to_string());
            return;
        }
        let Expr::Call { func, .. } = init else {
            return;
        };
        // `p = d.a` lends the struct the `Dict` owns, as `xs.get(i)` does the list's.
        if matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "list_get" | "list_option_get_ref" | "list_option_get_mut" | "dict_at" | "$dict_nested_at" | "$dict_iter_value")) {
            out.insert(name.to_string());
        }
    }
    fn expr(f: &FnDef, e: &Expr, strings: &StringEnv, out: &mut HashSet<String>) {
        match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                block(f, then_block, strings, out);
                for a in elsifs {
                    block(f, &a.body, strings, out);
                }
                if let Some(b) = else_block {
                    block(f, b, strings, out);
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms {
                    expr(f, &a.body, strings, out);
                }
            }
            Expr::Block(b) => block(f, b, strings, out),
            _ => {}
        }
    }
    fn block(f: &FnDef, b: &Block, strings: &StringEnv, out: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, init, .. } => note(f, name, init, strings, out),
                Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } => note(f, name, value, strings, out),
                Stmt::While { body, .. } => block(f, body, strings, out),
                Stmt::Expr(e) => expr(f, e, strings, out),
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            expr(f, t, strings, out);
        }
    }
    let mut out = HashSet::new();
    block(f, &f.body, strings, &mut out);
    out
}

/// The struct type of each binding of `f`: its parameters and the `let`/assignment locals
/// (also inside `while` bodies and `if` branches) whose type is a struct.
fn fn_struct_bindings(f: &FnDef, strings: &StringEnv) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for p in &f.params {
        if !matches!(&p.ty, Type::Ref { .. }) {
            if let Some(sn) = struct_of_type(&p.ty, strings) {
                out.insert(p.name.clone(), sn);
            }
        }
    }
    // `anys`: locals declared `any[P]`. A struct assigned to one goes into a box the local owns
    // (`sal_any_free` releases it), so it is not a struct local.
    fn walk(b: &Block, strings: &StringEnv, out: &mut HashMap<String, String>, anys: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, ty, init, .. } => {
                    if matches!(ty, Some(Type::Named { name: t, .. }) if t == "any") {
                        anys.insert(name.clone());
                    }
                    let sn = match ty {
                        Some(t) if matches!(t, Type::Ref { .. }) => None,
                        Some(t) => struct_of_type(t, strings),
                        None => value_struct(init, strings, out),
                    };
                    match sn {
                        Some(sn) => {
                            out.insert(name.clone(), sn);
                        }
                        None => {
                            out.remove(name);
                        }
                    }
                }
                // `x = value` binds `x` too (the language's first binding is an assignment).
                Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } if !anys.contains(name) => {
                    if let Some(sn) = value_struct(value, strings, out) {
                        out.insert(name.clone(), sn);
                    }
                }
                Stmt::While { body, .. } => walk(body, strings, out, anys),
                // Locals of an `if` branch are released when the branch ends (`block_struct_drops`).
                _ => {}
            }
        }
    }
    walk(&f.body, strings, &mut out, &mut HashSet::new());
    out
}

/// The names a block binds with `let` at its top level (and in its `while` bodies, as
/// `fn_struct_bindings` walks them).
fn let_bound_names(b: &Block) -> HashSet<String> {
    fn walk(b: &Block, out: &mut HashSet<String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, .. } => {
                    out.insert(name.clone());
                }
                Stmt::While { body, .. } => walk(body, out),
                _ => {}
            }
        }
    }
    let mut out = HashSet::new();
    walk(b, &mut out);
    out
}

/// The struct a bound value has: its initializer's struct, a bound struct local it copies, or the
/// field of a bound struct local it reads (`q = w.p`). Expression types are not used: their spans
/// are only unique within one file, and the graph has many.
fn value_struct(value: &Expr, strings: &StringEnv, out: &HashMap<String, String>) -> Option<String> {
    if matches!(value, Expr::Unary { op: UnOp::Ref | UnOp::RefMut, .. }) {
        return None;
    }
    // A call whose result is a reference borrows from an argument: nothing to release.
    if let Expr::Call { func, .. } = value {
        if matches!(func.as_ref(), Expr::Ident { name, .. } if strings.fn_ref_rets.contains(name) || name == "mutex_enter") {
            return None;
        }
    }
    // `q = r` with `r: &P` copies the reference: `q` lends what `r` lends.
    if matches!(strings.expr_type(value), Some(crate::ast::Type::Ref { .. })) {
        return None;
    }
    if let Some(sn) = crate::string_expr::struct_name_from_init(value, strings) {
        return Some(sn);
    }
    match value {
        Expr::Ident { name: src, .. } => out.get(src).cloned(),
        // `xs.pop()` hands the element over, and `enum_take(t, i)` the payload: the local owns it
        // (SPEC «Memoria»). Its type is the one the call was given, as `struct_clone` below reads
        // its receiver's.
        Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop" || name == "enum_take") => strings
            .expr_type(value)
            .and_then(|ty| struct_of_type(&ty, strings))
            .filter(|sn| strings.structs.contains_key(sn)),
        // `x.clone()` of a struct whose copy is made by its glue (`clone.<S>`): a fresh value the
        // local owns (SPEC «Memoria»). The clone of a describable struct is a `struct:<desc>`
        // box the drops pass releases (`struct_copy_kind`).
        Expr::Call { func, args, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "struct_clone") && args.len() == 1 =>
        {
            let mut src = &args[0];
            while let Expr::Unary { expr, .. } = src {
                src = expr;
            }
            // A receiver that is not a bound local (`xs.get(i).clone()`) has the type the
            // lowering reads to pick `clone.<S>`.
            let sn = value_struct(src, strings, out).or_else(|| strings.expr_type(src).and_then(|ty| struct_of_type(&ty, strings)))?;
            struct_clone_glue(&sn, strings).then_some(sn)
        }
        Expr::Field { base, field, .. } => {
            let Expr::Ident { name: b, .. } = base.as_ref() else {
                return None;
            };
            let sd = strings.structs.get(out.get(b)?)?;
            let fd = sd.fields.iter().find(|f| &f.name == field)?;
            let sn = struct_of_type(&fd.ty, strings)?;
            strings.structs.contains_key(&sn).then_some(sn)
        }
        // `p = if c { f() } else { g() }`: every branch ends in a struct value of the same type,
        // and the local owns the one its path made.
        Expr::If { then_block, elsifs, else_block: Some(else_block), .. } => {
            let mut blocks = vec![then_block];
            blocks.extend(elsifs.iter().map(|e| &e.body));
            blocks.push(else_block);
            let mut sn: Option<String> = None;
            for b in blocks {
                let s = value_struct(b.tail.as_deref()?, strings, out)?;
                if sn.as_ref().is_some_and(|x| *x != s) {
                    return None;
                }
                sn = Some(s);
            }
            sn
        }
        _ => None,
    }
}

/// The concrete struct layout a type names (through references), if available.
fn struct_of_type(t: &Type, strings: &StringEnv) -> Option<String> {
    strings.struct_name_for_type(t)
}
/// A `return` inside an `if` branch leaves every open scope: the struct locals of the open
/// branches (innermost first) and of the fn body are released before the value goes out. The return itself is part
/// of each scope, so a local it moves is not released. The parameters taken by value go with the
/// body. `anywhere`: also outside every branch (the
/// failing path of a `try`, which is not the end of the fn).
fn return_struct_drops(
    anywhere: bool,
    ret: &Stmt,
    instructions: &mut Vec<IrInst>,
    env: &HashMap<String, String>,
    counter: &mut u32,
    strings: &StringEnv,
) {
    #[allow(clippy::type_complexity)]
    let scopes: Vec<(FnDef, HashSet<String>, Rc<HashMap<String, Vec<ParamMode>>>)> =
        SCOPE_CTX.with(|c| {
            let c = c.borrow();
            let Some(ctx) = c.as_ref() else {
                return Vec::new();
            };
            let mut out = Vec::new();
            OPEN_BRANCHES.with(|b| {
                for scope in b.borrow().iter().rev() {
                    out.push(scope.clone());
                }
            });
            // A `return` outside every branch is the last statement of the fn body: the glue
            // at the end of the fn (before that return) releases the fn's locals.
            if out.is_empty() && !anywhere {
                return Vec::new();
            }
            out.push((ctx.f.body.clone(), HashSet::new()));
            let body = out.len() - 1;
            out.into_iter()
                .enumerate()
                .map(|(i, (mut block, outer))| {
                    block.stmts.push(ret.clone());
                    let mut synth = ctx.f.signature();
                    // The fn owns the structs it takes by value: they go with its body.
                    if i != body {
                        synth.params = Vec::new();
                    }
                    synth.body = block;
                    (synth, outer, ctx.param_modes.clone())
                })
                .collect()
        });
    // De dentro hacia fuera: un `while` anidado libera sus locales al volver, así que el ámbito
    // exterior no los vuelve a soltar (sería un doble free). Se saltan, aunque eso deje una fuga
    // rara, en vez de liberar dos veces (SPEC «Memoria»).
    let mut released: HashSet<String> = HashSet::new();
    for (synth, outer, param_modes) in scopes {
        emit_struct_string_drops(&synth, instructions, env, counter, strings, &param_modes, &outer, &released, Some(ret));
        for name in fn_struct_bindings(&synth, strings).into_keys() {
            released.insert(name);
        }
    }
}

/// `name = value` over a struct local that still owns its previous value: that value is released
/// with the same rules as at scope end (`emit_struct_string_drops`), over the innermost open
/// branch that binds the local, or the fn body. A local moved anywhere is left alone (a leak,
/// never a double free).
fn reassign_struct_drop(
    name: &str,
    old: &str,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
    strings: &StringEnv,
) {
    let scoped = SCOPE_CTX.with(|c| {
        c.borrow().as_ref().map(|ctx| {
            let mut synth = ctx.f.clone();
            let branch = OPEN_BRANCHES.with(|b| {
                b.borrow().iter().rev().find_map(|(block, _)| {
                    let mut probe = ctx.f.signature();
                    probe.params = Vec::new();
                    probe.body = block.clone();
                    fn_struct_bindings(&probe, strings).contains_key(name).then_some(probe)
                })
            });
            if let Some(b) = branch {
                synth = b;
            }
            (synth, ctx.param_modes.clone())
        })
    });
    let Some((synth, param_modes)) = scoped else {
        return;
    };
    let env: HashMap<String, String> = [(name.to_string(), old.to_string())].into_iter().collect();
    emit_struct_string_drops(&synth, instructions, &env, counter, strings, &param_modes, &HashSet::new(), &HashSet::new(), None);
}

/// `name = value` over a struct local that is moved somewhere in the fn (so
/// `reassign_struct_drop` leaves it alone), where the old value was assigned by an earlier
/// statement of the same block and `check_borrows` publishes no move of `name` (or a place in
/// it) from the end of that statement through this one, its own value included: on every path
/// the old value is still owned, as Rust's drop flag would say, and its glue releases it
/// (`cur = f(cur); cur = g(&cur)` in a loop). Any other case keeps the old rule.
fn overwrite_reinit_struct(
    name: &str,
    old: &str,
    at: Span,
    end: u32,
    instructions: &mut Vec<IrInst>,
    strings: &StringEnv,
) -> bool {
    let Some(f) = SCOPE_CTX.with(|c| c.borrow().as_ref().map(|ctx| ctx.f.clone())) else {
        return false;
    };
    if !moved_in_scope(&f).contains(name)
        || crate::drops::released_locals(&f.name).contains(name)
        || list_alias_locals(&f, strings).contains(name)
        || cell_local(name).is_some()
        || f.params.iter().any(|p| p.name == name)
    {
        return false;
    }
    let reads = field_reads(&f, strings);
    if reads.struct_valued.contains(name) || reads.strings_moved.get(name).is_some_and(|s| !s.is_empty()) {
        return false;
    }
    let Some(sn) = fn_struct_bindings(&f, strings).get(name).cloned() else {
        return false;
    };
    if !struct_glue_has(&sn, strings) {
        return false;
    }
    let Some(prev) = prev_sibling_assign(&f.body, name, at) else {
        return false;
    };
    let dotted = format!("{name}.");
    // An assignment's span is its target's: each statement reaches to the end of its value.
    let moved = crate::borrowck::published_moves_within(&f.name, prev, end);
    if moved.iter().any(|p| p == name || p.starts_with(&dotted)) {
        return false;
    }
    instructions.push(IrInst::Call {
        dest: None,
        func: format!("drop.{sn}"),
        args: vec![old.to_string()],
    });
    true
}

/// Where the last statement before the assignment at `at` (its target's span), in the same
/// block, that binds or assigns `name` itself ends: the end of its value.
fn prev_sibling_assign(body: &Block, name: &str, at: Span) -> Option<u32> {
    fn in_block(b: &Block, name: &str, at: Span) -> Option<Option<u32>> {
        let i = b.stmts.iter().position(|st| matches!(st, Stmt::Assign { span, .. } if *span == at))?;
        Some(b.stmts[..i].iter().rev().find_map(|st| match st {
            Stmt::Assign { target: Expr::Ident { name: n, .. }, value, .. } if n == name => Some(value.span().end),
            Stmt::Let { name: n, init, .. } if n == name => Some(init.span().end),
            _ => None,
        }))
    }
    if let Some(found) = in_block(body, name, at) {
        return found;
    }
    let found: RefCell<Option<Option<u32>>> = RefCell::new(None);
    let mut b = body.clone();
    crate::specialize::walk_block(
        &mut b,
        &mut |e| {
            if found.borrow().is_some() {
                return;
            }
            let hit = match e {
                Expr::Block(inner) => in_block(inner, name, at),
                Expr::If { then_block, elsifs, else_block, .. } => in_block(then_block, name, at)
                    .or_else(|| elsifs.iter().find_map(|x| in_block(&x.body, name, at)))
                    .or_else(|| else_block.as_ref().and_then(|x| in_block(x, name, at))),
                _ => None,
            };
            if hit.is_some() {
                *found.borrow_mut() = hit;
            }
        },
        &mut |st| {
            if found.borrow().is_none() {
                if let Stmt::While { body, .. } = st {
                    let hit = in_block(body, name, at);
                    if hit.is_some() {
                        *found.borrow_mut() = hit;
                    }
                }
            }
        },
    );
    found.into_inner().flatten()
}

/// Releases the struct locals declared in `block` when the block ends. Its moves are those of
/// the whole fn, read from the block alone: a local bound elsewhere is not in `env`. `outer` are
/// the names bound before the block: one the block only reassigns is not its own (Rust: the
/// outer local keeps the new value past the branch).
fn block_struct_drops(
    block: &Block,
    instructions: &mut Vec<IrInst>,
    env: &HashMap<String, String>,
    counter: &mut u32,
    strings: &StringEnv,
    outer: &HashSet<String>,
) {
    let scoped = SCOPE_CTX.with(|c| {
        c.borrow().as_ref().map(|ctx| {
            let mut synth = ctx.f.signature();
            synth.params = Vec::new();
            synth.body = block.clone();
            (synth, ctx.param_modes.clone())
        })
    });
    let Some((synth, param_modes)) = scoped else {
        return;
    };
    emit_struct_string_drops(&synth, instructions, env, counter, strings, &param_modes, outer, &HashSet::new(), None);
}

/// `outer`: names bound before the scope `f.body` (empty for a fn body). A struct local of the
/// scope that is one of them and is only reassigned there (no `let`) belongs to the outer scope.
#[allow(clippy::too_many_arguments)]
fn emit_struct_string_drops(
    f: &FnDef,
    instructions: &mut Vec<IrInst>,
    env: &HashMap<String, String>,
    counter: &mut u32,
    strings: &StringEnv,
    param_modes: &HashMap<String, Vec<ParamMode>>,
    outer: &HashSet<String>,
    released: &HashSet<String>,
    exit: Option<&Stmt>,
) {
    let moved = match exit {
        Some(ret) => moved_at_exit(f, ret),
        None => moved_in_scope(f),
    };
    let alias = list_alias_locals(f, strings);
    let reads = field_reads(f, strings);
    FIELD_FLAGS_AT.with(|fl| {
        *fl.borrow_mut() = env
            .iter()
            .filter_map(|(k, v)| k.strip_prefix("__fmv:").map(|p| (p.to_string(), v.clone())))
            .collect();
    });
    let effective_modes = param_modes
        .get(&f.name)
        .cloned()
        .unwrap_or_else(|| f.params.iter().map(|p| p.mode).collect());
    let own_mode: HashMap<&str, ParamMode> = f
        .params
        .iter()
        .zip(effective_modes.iter())
        .map(|(p, m)| (p.name.as_str(), *m))
        .collect();
    // The struct bindings of this fn only: `struct_types` is keyed by name across the program,
    // so a local named like another fn's struct binding is not a struct here.
    let fn_structs = fn_struct_bindings(f, strings);
    let lets = let_bound_names(&f.body);
    let mut names: Vec<String> = fn_structs.keys().cloned().collect();
    names.sort();
    for name in names {
        if moved.contains(&name) || alias.contains(&name) || released.contains(&name) {
            continue;
        }
        if outer.contains(&name) && !lets.contains(&name) {
            continue;
        }
        if let Some(mode) = own_mode.get(name.as_str()) {
            if *mode != ParamMode::Take {
                continue;
            }
        }
        let Some(sn) = fn_structs.get(&name).cloned() else {
            continue;
        };
        let Some(sdef) = strings.structs.get(&sn) else {
            continue;
        };
        let Some(mut base) = env.get(&name).cloned() else {
            continue;
        };
        if let Some(cell) = cell_local(&name) {
            base = cell_get(&cell, counter, instructions);
        }
        // A clean local (nothing moved out of it, not read whole) is released by the glue of its
        // struct: the same releases, one call. Any other local keeps the inline releases below.
        let clean = !reads.struct_valued.contains(&name)
            && reads.strings_moved.get(&name).map_or(true, |s| s.is_empty());
        if clean && struct_glue_has(&sn, strings) {
            instructions.push(IrInst::Call {
                dest: None,
                func: format!("drop.{sn}"),
                args: vec![base],
            });
            continue;
        }
        // A struct-valued field read by value (`q = w.p`) hands those strings to
        // someone else: leave that local's nested structs alone (a leak, never a
        // double free).
        let glue = Glue {
            nested: !reads.struct_valued.contains(&name),
            containers: true,
        };
        let skip = reads.strings_moved.get(&name);
        let base = emit_user_drop(&base, sdef, counter, instructions);
        free_struct_strings(
            &base,
            sdef,
            strings,
            glue,
            0,
            counter,
            instructions,
            skip,
            "",
            Some(&reads),
            &name,
        );
        if struct_is_boxed(&sn, strings) {
            instructions.push(IrInst::Call {
                dest: None,
                func: "sal_struct_free_box".into(),
                args: vec![base],
            });
        }
    }
}

/// Which fields of a struct local the glue may release.
#[derive(Clone, Copy)]
struct Glue {
    /// Descend into struct-typed fields.
    nested: bool,
    /// Release `List` / `Dict` / `Bytes` fields.
    containers: bool,
}

/// How a field of a struct is released when the struct goes out of scope.
enum FieldDrop<'a> {
    /// `sal_free`, `sal_list_free`, `sal_dict_free` or `sal_bytes_free` on the field.
    Call(&'static str),
    /// A nested struct: its own fields, recursively.
    Struct(&'a crate::ast::StructDef),
}

/// The glue of one field type. A struct owns what was moved into it, so its
/// `String`, `Bytes`, `List` and `Dict` fields are released with it, and each container releases
/// its elements.
fn field_drop<'a>(
    ty: &crate::ast::Type,
    strings: &'a StringEnv,
    glue: Glue,
    depth: u32,
) -> Option<FieldDrop<'a>> {
    let (name, args) = match ty {
        crate::ast::Type::Named { name, args, .. } | crate::ast::Type::Qualified { name, args, .. } =>
            (name.as_str(), args.as_slice()),
        crate::ast::Type::Tensor { .. } => return Some(FieldDrop::Call("sal_tensor_free")),
        _ => return None,
    };
    match name {
        "String" if args.is_empty() => return Some(FieldDrop::Call("sal_free")),
        "any" if args.len() == 1 => return Some(FieldDrop::Call("sal_any_free")),
        "Bytes" if args.is_empty() && glue.containers => return Some(FieldDrop::Call("sal_bytes_free")),
        "List" if args.len() == 1 && glue.containers => return Some(FieldDrop::Call("sal_list_free")),
        "Dict" if args.len() == 2 && glue.containers => return Some(FieldDrop::Call("sal_dict_free")),
        _ => {}
    }
    if strings.enum_name_for_type(ty).is_some() {
        return Some(FieldDrop::Call("sal_enum_free"));
    }
    let name = strings.struct_name_for_type(ty)?;
    let sd = strings.structs.get(&name)?;
    if sd.has_drop() {
        return Some(FieldDrop::Call(Box::leak(format!("drop.{name}").into_boxed_str())));
    }
    if glue.nested
        && depth < 8
        && (struct_has_heap(sd, strings, glue, depth + 1)
            || crate::scalarize::stays_block(&name, &strings.structs))
    {
        return Some(FieldDrop::Struct(sd));
    }
    None
}
/// Drop an owned SSA value of type `ty` that a field overwrite replaces (Rust: the
/// previous value is dropped before the store).
fn emit_owned_value_drop(
    ssa: &str,
    ty: &crate::ast::Type,
    strings: &StringEnv,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
) {
    let glue = Glue {
        nested: true,
        containers: true,
    };
    match field_drop(ty, strings, glue, 0) {
        Some(FieldDrop::Call(func)) => {
            instructions.push(IrInst::Call {
                dest: None,
                func: func.into(),
                args: vec![ssa.to_string()],
            });
        }
        Some(FieldDrop::Struct(sdef)) => {
            if struct_glue_has(&sdef.name, strings) {
                instructions.push(IrInst::Call {
                    dest: None,
                    func: format!("drop.{}", sdef.name),
                    args: vec![ssa.to_string()],
                });
            } else {
                free_struct_strings(
                    ssa,
                    sdef,
                    strings,
                    glue,
                    0,
                    counter,
                    instructions,
                    None,
                    "",
                    None,
                    "",
                );
            }
        }
        None => {}
    }
}

/// The block of a nested multi-field struct without heap fields that a field overwrite
/// replaces: `emit_owned_value_drop` has no glue for it, and the owner's glue would only
/// release the new one (`nested_flat_block`, as `free_struct_strings` does at scope end).
fn emit_flat_block_drop(ssa: &str, ty: &Type, owner_transparent: bool, strings: &StringEnv, instructions: &mut Vec<IrInst>) {
    let glue = Glue { nested: true, containers: true };
    let no_glue = match field_drop(ty, strings, glue, 0) {
        None => true,
        // A struct that stays a block (`stays_block`) with nothing inside to release.
        Some(FieldDrop::Struct(sd)) => !struct_glue_has(&sd.name, strings),
        Some(FieldDrop::Call(_)) => false,
    };
    if no_glue && nested_flat_block(ty, owner_transparent, glue, 0, strings) {
        instructions.push(IrInst::Call {
            dest: None,
            func: "sal_struct_free_box".into(),
            args: vec![ssa.to_string()],
        });
    }
}

/// `T__drop(&mut self)` of a struct with `Drop`, before its fields are released (subplan 20,
/// D3). A multi-field value is its block, which the method receives; a one-field value goes
/// through a cell, and what the method leaves there is what the field releases see. Returns the
/// value to release the fields of (`base` itself without `Drop`).
fn emit_user_drop(base: &str, sdef: &crate::ast::StructDef, counter: &mut u32, instructions: &mut Vec<IrInst>) -> String {
    if !sdef.has_drop() {
        return base.to_string();
    }
    let func = format!("{}__drop", sdef.name);
    if !is_transparent_struct(sdef) {
        *counter += 1;
        instructions.push(IrInst::Call { dest: Some(format!("t{counter}")), func, args: vec![base.to_string()] });
        return base.to_string();
    }
    *counter += 1;
    let cell = format!("t{counter}");
    instructions.push(IrInst::Call { dest: Some(cell.clone()), func: "sal_cell_new".into(), args: vec![base.to_string()] });
    *counter += 1;
    instructions.push(IrInst::Call { dest: Some(format!("t{counter}")), func, args: vec![cell.clone()] });
    *counter += 1;
    let after = format!("t{counter}");
    instructions.push(IrInst::Call { dest: Some(after.clone()), func: "sal_cell_get".into(), args: vec![cell.clone()] });
    instructions.push(IrInst::Call { dest: None, func: "sal_cell_free".into(), args: vec![cell] });
    after
}

/// Frees the heap fields of the struct value `base` (of type `sdef`) and, when
/// `glue.nested`, those of the structs held in its fields, recursively. A field of a
/// transparent (single-field) struct is the value itself; otherwise it is read
/// with `Extract`.
fn free_struct_strings(
    base: &str,
    sdef: &crate::ast::StructDef,
    strings: &StringEnv,
    glue: Glue,
    depth: u32,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
    strings_moved: Option<&HashSet<String>>,
    path_prefix: &str,
    reads: Option<&FieldReads>,
    root: &str,
) {
    let transparent = is_transparent_struct(sdef);
    for (i, field) in sdef.fields.iter().enumerate() {
        let path = if path_prefix.is_empty() {
            field.name.clone()
        } else {
            format!("{path_prefix}.{}", field.name)
        };
        let Some(action) = field_drop(&field.ty, strings, glue, depth) else {
            // A nested struct of two or more fields with nothing else to release is still a
            // block of its own inside a block (`pos: Punto` of a `Persona`): free it.
            if nested_flat_block(&field.ty, transparent, glue, depth, strings) {
                *counter += 1;
                let d = format!("t{counter}");
                instructions.push(IrInst::Extract {
                    dest: d.clone(),
                    base: base.to_string(),
                    struct_name: sdef.name.clone(),
                    field_index: i as u32,
                });
                instructions.push(IrInst::Call { dest: None, func: "sal_struct_free_box".into(), args: vec![d] });
            }
            continue;
        };
        if matches!(action, FieldDrop::Call(_)) && strings_moved.is_some_and(|s| s.contains(&path)) {
            // Moved on some path: released here when its drop flag says it was not moved.
            let flag = FIELD_FLAGS_AT.with(|fl| fl.borrow().get(&format!("{root}.{path}")).cloned());
            if let (Some(flag), FieldDrop::Call(func)) = (flag, &action) {
                if !FIELD_FLAG_ZERO.with(|z| z.borrow().contains(&flag)) && !transparent {
                    release_if_flag(&flag, base, sdef, i, func, counter, instructions);
                }
            }
            continue;
        }
        let ssa = if transparent {
            base.to_string()
        } else {
            *counter += 1;
            let d = format!("t{counter}");
            instructions.push(IrInst::Extract {
                dest: d.clone(),
                base: base.to_string(),
                struct_name: sdef.name.clone(),
                field_index: i as u32,
            });
            d
        };
        match action {
            FieldDrop::Call(func) => instructions.push(IrInst::Call {
                dest: None,
                func: func.into(),
                args: vec![ssa],
            }),
            FieldDrop::Struct(inner) => {
                // Inline nested fields (same as before) and free the nested block when
                // multi-field — so `drop.<Outer>` stays a flat body `ir_expanded` can splice.
                free_struct_strings(
                    &ssa,
                    inner,
                    strings,
                    glue,
                    depth + 1,
                    counter,
                    instructions,
                    strings_moved,
                    &path,
                    reads,
                    root,
                );
                if !is_transparent_struct(inner) {
                    instructions.push(IrInst::Call {
                        dest: None,
                        func: "sal_struct_free_box".into(),
                        args: vec![ssa],
                    });
                }
            }
        }
    }
}

/// `q = p` with `p` a `Copy` struct in a box of its own (no heap fields): `q` gets a copy, as
/// Rust copies it, so each name owns (and releases) its own box, and a field store writes
/// that box in place (`BOX_PLACE`).
fn copy_flat_struct_ident(
    name: &str,
    value: &Expr,
    v: String,
    strings: &StringEnv,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
) -> String {
    let Expr::Ident { span, .. } = value else { return v };
    let Some(ty) = strings.types.get(&(span.start, span.end)) else { return v };
    if enum_struct_flat_fields(ty, strings).is_none() {
        return v;
    }
    let Type::Named { name: sn, .. } = ty else { return v };
    // A `Copy` struct in slots: the copy is its fields read into a new value, no box.
    if let Some((sn, n)) = copy_value_struct(ty, strings) {
        return copy_struct_fields(&v, &sn, n, counter, instructions);
    }
    let Some(desc) = struct_desc(sn, &strings.structs, &strings.enums) else { return v };
    *counter += 1;
    let ds = format!("t{counter}");
    instructions.push(IrInst::ConstString { dest: ds.clone(), value: desc });
    *counter += 1;
    let copy = format!("t{counter}");
    instructions.push(IrInst::Call { dest: Some(copy.clone()), func: "sal_desc_copy".into(), args: vec![ds, v] });
    BOX_PLACE.with(|b| b.borrow_mut().insert(name.to_string()));
    copy
}

/// The locals bound to a fresh struct box (`struct_clone`): the local owns the box,
/// so a payload takes it as it is.
fn owned_copy_locals(b: &Block) -> HashSet<String> {
    let out = std::cell::RefCell::new(HashSet::new());
    let mut body = b.clone();
    let is_copy = |e: &Expr| {
        matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "struct_clone"))
    };
    crate::specialize::walk_block(&mut body, &mut |_| {}, &mut |st| match st {
        Stmt::Let { name, init, .. } if is_copy(init) => {
            out.borrow_mut().insert(name.clone());
        }
        Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } if is_copy(value) => {
            out.borrow_mut().insert(name.clone());
        }
        _ => {}
    });
    out.into_inner()
}

/// The struct locals whose fields may carry a drop flag: those of the fn body (and its loop
/// bodies, `fn_struct_bindings`) and those bound in a branch (`if`, `match` arm), which the
/// branch releases at its end (`block_struct_drops`). A local bound inside a loop body at any
/// depth below the top level is left out: its flag would have to start again on each turn.
fn field_flag_locals(f: &FnDef, strings: &StringEnv) -> HashMap<String, String> {
    let mut out = fn_struct_bindings(f, strings);
    let blocks = std::cell::RefCell::new(Vec::<Block>::new());
    let in_loops = std::cell::RefCell::new(HashSet::<String>::new());
    let mut body = f.body.clone();
    crate::specialize::walk_block(
        &mut body,
        &mut |e| match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                let mut b = blocks.borrow_mut();
                b.push(then_block.clone());
                for el in elsifs.iter() {
                    b.push(el.body.clone());
                }
                if let Some(eb) = else_block {
                    b.push(eb.clone());
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms.iter() {
                    if let Expr::Block(b) = &a.body {
                        blocks.borrow_mut().push(b.clone());
                    }
                }
            }
            _ => {}
        },
        &mut |st| {
            if let Stmt::While { body, .. } = st {
                let mut inner = body.clone();
                crate::specialize::walk_block(&mut inner, &mut |_| {}, &mut |s| match s {
                    Stmt::Let { name, .. } | Stmt::Assign { target: Expr::Ident { name, .. }, .. } => {
                        in_loops.borrow_mut().insert(name.clone());
                    }
                    _ => {}
                });
            }
        },
    );
    let in_loops = in_loops.into_inner();
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    for b in blocks.into_inner() {
        let mut synth = f.signature();
        synth.params = Vec::new();
        synth.body = b;
        for (name, sn) in fn_struct_bindings(&synth, strings) {
            if out.contains_key(&name) || in_loops.contains(&name) {
                continue;
            }
            // A name bound to structs of two types in two branches gets no flag.
            let e = seen.entry(name).or_insert_with(|| Some(sn.clone()));
            if e.as_deref() != Some(sn.as_str()) {
                *e = None;
            }
        }
    }
    for (name, sn) in seen {
        if let Some(sn) = sn {
            out.insert(name, sn);
        }
    }
    out
}

/// A `return` inside a branch, an arm or a loop body of `b`.
fn has_nested_return(b: &Block) -> bool {
    let mut all = 0;
    let mut body = b.clone();
    crate::specialize::walk_block(&mut body, &mut |_| {}, &mut |st| all += usize::from(matches!(st, Stmt::Return { .. })));
    all > b.stmts.iter().filter(|st| matches!(st, Stmt::Return { .. })).count()
}

/// The spans of the field uses inside a branch (`if`, `match` arm) or a loop body of `b`.
fn nested_field_spans(b: &Block) -> HashSet<(u32, u32)> {
    fn spans_in(e: &mut Expr, out: &mut HashSet<(u32, u32)>) {
        let cell = std::cell::RefCell::new(std::mem::take(out));
        crate::specialize::walk_expr(
            e,
            &mut |x| {
                if let Expr::Field { span, .. } = x {
                    cell.borrow_mut().insert((span.start, span.end));
                }
            },
            &mut |_| {},
        );
        *out = cell.into_inner();
    }
    let out = std::cell::RefCell::new(HashSet::new());
    let mut body = b.clone();
    crate::specialize::walk_block(
        &mut body,
        &mut |e| match e {
            Expr::If { then_block, elsifs, else_block, .. } => {
                let mut o = out.borrow_mut();
                spans_in(&mut Expr::Block(then_block.clone()), &mut o);
                for el in elsifs.iter() {
                    spans_in(&mut Expr::Block(el.body.clone()), &mut o);
                }
                if let Some(eb) = else_block {
                    spans_in(&mut Expr::Block(eb.clone()), &mut o);
                }
            }
            Expr::Match { arms, .. } => {
                let mut o = out.borrow_mut();
                for a in arms.iter() {
                    spans_in(&mut a.body.clone(), &mut o);
                }
            }
            _ => {}
        },
        &mut |st| {
            if let Stmt::While { body, .. } = st {
                spans_in(&mut Expr::Block(body.clone()), &mut out.borrow_mut());
            }
        },
    );
    out.into_inner()
}

/// `if flag == 1 { func(base.i) }`: the release of a field behind its drop flag.
fn release_if_flag(
    flag: &str,
    base: &str,
    sdef: &crate::ast::StructDef,
    i: usize,
    func: &str,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
) {
    let mut t = || {
        *counter += 1;
        format!("t{counter}")
    };
    let one = t();
    let cond = t();
    let field = t();
    let then_val = t();
    let else_val = t();
    let dest = t();
    instructions.push(IrInst::ConstInt { dest: one.clone(), value: 1 });
    instructions.push(IrInst::Binary { dest: cond.clone(), op: "eq".into(), left: flag.to_string(), right: one });
    instructions.push(IrInst::If {
        cond,
        then_body: vec![
            IrInst::Extract { dest: field.clone(), base: base.to_string(), struct_name: sdef.name.clone(), field_index: i as u32 },
            IrInst::Call { dest: None, func: func.to_string(), args: vec![field] },
            IrInst::ConstInt { dest: then_val.clone(), value: 0 },
        ],
        else_body: vec![IrInst::ConstInt { dest: else_val.clone(), value: 0 }],
        then_val,
        else_val,
        dest,
        carried: Vec::new(),
    });
}

/// A field of a multi-field owner whose type is a multi-field struct without heap fields.
fn nested_flat_block(ty: &Type, owner_transparent: bool, glue: Glue, depth: u32, strings: &StringEnv) -> bool {
    if owner_transparent || !glue.nested || depth >= 8 {
        return false;
    }
    let Type::Named { name, args, .. } = ty else { return false };
    args.is_empty()
        && strings.structs.get(name).is_some_and(|d| d.type_params.is_empty() && !is_transparent_struct(d))
}

/// The copy of a field that owns nothing: a struct in a block of its own gets a new block with its
/// fields, since `drop.<S>` of each holder releases one.
fn copy_flat_block(raw: String, ty: &Type, owner_transparent: bool, strings: &StringEnv, counter: &mut u32, ins: &mut Vec<IrInst>) -> String {
    let glue = Glue { nested: true, containers: true };
    let Type::Named { name, .. } = ty else { return raw };
    if !nested_flat_block(ty, owner_transparent, glue, 0, strings) {
        return raw;
    }
    let types: Vec<Type> = strings.structs[name].fields.iter().map(|f| f.ty.clone()).collect();
    let mut fields = extract_fields(&raw, name, types.len(), counter, ins);
    for (field, ty) in fields.iter_mut().zip(&types) {
        *field = copy_flat_block(std::mem::take(field), ty, false, strings, counter, ins);
    }
    *counter += 1;
    let dest = format!("t{counter}");
    ins.push(IrInst::Aggregate { dest: dest.clone(), struct_name: name.clone(), fields });
    dest
}

/// Does a struct hold anything its glue releases, directly or in a nested struct?
fn struct_has_heap(def: &crate::ast::StructDef, strings: &StringEnv, glue: Glue, depth: u32) -> bool {
    depth < 8
        && def
            .fields
            .iter()
            .any(|f| field_drop(&f.ty, strings, glue, depth).is_some())
}

/// What a function does with the fields of its struct locals, for the glue.
#[derive(Default)]
struct FieldReads {
    /// Locals read as a whole nested struct: `q = w.p`, `f(w.p)`, `return w.p`…
    /// (a field chain that ends in a struct-typed field and is not itself the
    /// base of another field access).
    struct_valued: HashSet<String>,
    /// Root local -> dot-paths of `String`, enum, `List`, `Dict`, `Bytes` and tensor fields handed out
    /// by value (`return n.name`, `xs = b.xs`): the new owner releases them.
    strings_moved: HashMap<String, HashSet<String>>,
}

/// The fields of `f`'s struct locals that the scope `f.body` hands out by value, as
/// `check_borrows` published the moved places for a use inside the block (SPEC «Memoria»: a
/// partial move).
fn field_reads(f: &FnDef, strings: &StringEnv) -> FieldReads {
    let mut out = FieldReads::default();
    let span = f.body.span;
    let mut moved: Vec<String> = crate::borrowck::published_moves_within(&f.name, span.start, span.end)
        .into_iter()
        .filter(|p| p.contains('.'))
        .collect();
    moved.sort();
    for place in moved {
        let mut parts = place.split('.');
        let root = parts.next().unwrap_or("");
        let fields: Vec<&str> = parts.collect();
        let Some(mut cur) = strings.struct_types.get(root).and_then(|n| strings.structs.get(n)) else {
            continue;
        };
        for (k, fname) in fields.iter().enumerate() {
            let Some(fd) = cur.fields.iter().find(|x| x.name == *fname) else {
                break;
            };
            let last = k + 1 == fields.len();
            if last && matches!(fd.ty, Type::Tensor { .. }) {
                out.strings_moved.entry(root.to_string()).or_default().insert(fields.join("."));
            }
            let crate::ast::Type::Named { name, args, .. } = &fd.ty else {
                break;
            };
            if last {
                // A `String`, enum or container handed on is the new owner's; the other fields of
                // the local are still its own.
                let owned_leaf = matches!(name.as_str(), "List" | "Dict" | "Bytes")
                    || (args.is_empty() && (name == "String" || strings.enums.contains_key(name)));
                if owned_leaf {
                    out.strings_moved.entry(root.to_string()).or_default().insert(fields.join("."));
                }
            }
            let Some(next) = strings.structs.get(name).filter(|_| args.is_empty()) else {
                break;
            };
            // A nested struct handed over by value leaves its fields to someone else.
            if last {
                out.struct_valued.insert(root.to_string());
            }
            cur = next;
        }
    }
    out
}

/// The locals of the scope `f.body` that it moves whole, as `check_borrows` published them for a
/// use inside the block (SPEC «Memoria»), those `elaborate_drops` releases itself, and those the
/// scope hands out as its value: the struct tail leaves them all alone.
fn moved_in_scope(f: &FnDef) -> HashSet<String> {
    let span = f.body.span;
    let mut moved: HashSet<String> = crate::borrowck::published_moves_within(&f.name, span.start, span.end)
        .into_iter()
        .filter(|p| !p.contains('.'))
        .collect();
    moved.extend(crate::drops::released_locals(&f.name));
    moved.extend(scope_value_locals(&f.body));
    moved
}

/// Those of the scope `f.body` where the `return` `ret` leaves it (a failing `try` counts as one
/// with no value): a local that no path to it has moved is still owned there, whatever moves it or
/// hands it out elsewhere (`published_owned_at`).
fn moved_at_exit(f: &FnDef, ret: &Stmt) -> HashSet<String> {
    let mut moved = moved_in_scope(f);
    let Stmt::Return { value, span } = ret else { return moved };
    if let Some(owned) = crate::borrowck::published_owned_at(&f.name, *span) {
        let released = crate::drops::released_locals(&f.name);
        let handed = match value {
            Some(Expr::Ident { name, .. }) => Some(name),
            _ => None,
        };
        moved.retain(|n| !owned.contains(n) || released.contains(n) || Some(n) == handed);
    }
    moved
}

/// The locals a scope hands out as its value: its tail, or a `return`, naming one. A `Copy`
/// struct publishes no move, but its box leaves the scope with the value: releasing it there
/// would hand out a freed box.
fn scope_value_locals(b: &Block) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(Expr::Ident { name, .. }) = b.tail.as_deref() {
        out.insert(name.clone());
    }
    let mut body = b.clone();
    crate::specialize::walk_block(&mut body, &mut |_| {}, &mut |st| {
        if let Stmt::Return { value: Some(Expr::Ident { name, .. }), .. } = st {
            out.insert(name.clone());
        }
    });
    out
}

fn merge_if_carries(
    parent: &HashMap<String, String>,
    then_env: &HashMap<String, String>,
    else_env: &HashMap<String, String>,
    counter: &mut u32,
    env: &mut HashMap<String, String>,
    tensors: &mut HashMap<String, TensorInfo>,
) -> Vec<IfCarry> {
    let mut names: Vec<String> = parent.keys().cloned().collect();
    names.sort();
    let mut carried = Vec::new();
    for name in names {
        let base = &parent[&name];
        let t = then_env.get(&name).unwrap_or(base);
        let e = else_env.get(&name).unwrap_or(base);
        if t == base && e == base {
            continue;
        }
        if t == e {
            env.insert(name, t.clone());
            continue;
        }
        *counter += 1;
        let dest = format!("t{counter}");
        if let Some(info) = tensors
            .get(t)
            .cloned()
            .or_else(|| tensors.get(e).cloned())
        {
            tensors.insert(dest.clone(), info);
        }
        env.insert(name, dest.clone());
        carried.push(IfCarry {
            dest,
            then_val: t.clone(),
            else_val: e.clone(),
        });
    }
    carried
}

/// The outer locals `body` assigns. A name that a `let` of `body` has already bound is that
/// binding, not the outer local: assigning it afterwards (in `body` or in a block nested in it)
/// does not carry it out (SPEC «Bloque»: `let` shadows until the end of its block).
fn collect_assigned_block(body: &Block, strings: &StringEnv, names: &mut HashSet<String>) {
    let mut shadowed: HashSet<String> = HashSet::new();
    let add = |local: HashSet<String>, shadowed: &HashSet<String>, names: &mut HashSet<String>| {
        names.extend(local.into_iter().filter(|n| !shadowed.contains(n)));
    };
    for st in &body.stmts {
        let mut local = HashSet::new();
        collect_assigned_stmt(st, strings, &mut local);
        add(local, &shadowed, names);
        if let Stmt::Let { name, .. } = st {
            shadowed.insert(name.clone());
        }
    }
    if let Some(tail) = &body.tail {
        let mut local = HashSet::new();
        collect_assigned_expr(tail, strings, &mut local);
        add(local, &shadowed, names);
    }
}

fn collect_assigned_stmt(st: &Stmt, strings: &StringEnv, names: &mut HashSet<String>) {
    match st {
        Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
        Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
        Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
        Stmt::Break { .. } => {}
        Stmt::Assign { target, value, .. } => {
            match target {
                Expr::Ident { name, .. } => {
                    names.insert(name.clone());
                }
                // `*r = v` of a block writes the block: `r` keeps its name.
                Expr::Unary { op: UnOp::Deref, .. } if deref_block_target(target, strings).is_some() => {}
                Expr::Unary { op: UnOp::Deref, expr, .. } => {
                    if let Expr::Ident { name, .. } = expr.as_ref() {
                        names.insert(name.clone());
                    }
                }
                Expr::Field { .. } => {
                    // `p.x = v` / `p.a.b = v` rebinds the root local to the rebuilt struct (a
                    // cell parameter writes it through). A block root keeps its name.
                    if let Some(root) = rebound_field_root(target, strings) {
                        names.insert(root.to_string());
                    }
                }
                _ => {}
            }
            collect_assigned_expr(value, strings, names);
        }
        Stmt::Let { init, .. } => collect_assigned_expr(init, strings, names),
        Stmt::Expr(e) => collect_assigned_expr(e, strings, names),
        Stmt::Return { value: Some(e), .. } => collect_assigned_expr(e, strings, names),
        Stmt::Return { value: None, .. } => {}
        Stmt::While { cond, body, .. } => {
            collect_assigned_expr(cond, strings, names);
            collect_assigned_block(body, strings, names);
        }
    }
}

fn collect_assigned_expr(e: &Expr, strings: &StringEnv, names: &mut HashSet<String>) {
    match e {
        Expr::If {
            cond,
            then_block,
            elsifs,
            else_block,
            ..
        } => {
            collect_assigned_expr(cond, strings, names);
            collect_assigned_block(then_block, strings, names);
            for arm in elsifs {
                collect_assigned_expr(&arm.cond, strings, names);
                collect_assigned_block(&arm.body, strings, names);
            }
            if let Some(b) = else_block {
                collect_assigned_block(b, strings, names);
            }
        }
        Expr::On { body, .. } | Expr::Block(body) => collect_assigned_block(body, strings, names),
        Expr::Match { scrutinee, arms, .. } => {
            collect_assigned_expr(scrutinee, strings, names);
            for a in arms {
                collect_assigned_expr(&a.body, strings, names);
            }
        }
        Expr::Call { func, args, .. } => {
            collect_assigned_expr(func, strings, names);
            for a in args {
                collect_assigned_expr(a, strings, names);
            }
            // A cell argument comes back rebound.
            if let Expr::Ident { name: fname, .. } = func.as_ref() {
                if let Some(flags) = CELL_SIGS.with(|c| c.borrow().get(fname).cloned()) {
                    for (i, a) in args.iter().enumerate() {
                        if !flags.get(i).copied().unwrap_or(false) {
                            continue;
                        }
                        let inner = match a {
                            Expr::Unary { op: UnOp::RefMut, expr, .. } => expr.as_ref(),
                            other => other,
                        };
                        if let Expr::Ident { name, .. } = inner {
                            names.insert(name.clone());
                        }
                    }
                }
                // `&mut a.b` (or the receiver `a.b`) to a `&mut` parameter: the call stores the
                // field back into `a` (`place_call_args`).
                let muts = MUT_SIGS.with(|c| c.borrow().get(fname).cloned()).unwrap_or_default();
                let cells = CELL_SIGS.with(|c| c.borrow().get(fname).cloned()).unwrap_or_default();
                for (i, a) in args.iter().enumerate() {
                    if !muts.get(i).copied().unwrap_or(false) && !cells.get(i).copied().unwrap_or(false) {
                        continue;
                    }
                    let inner = match a {
                        Expr::Unary { op: UnOp::RefMut, expr, .. } => expr.as_ref(),
                        other => other,
                    };
                    if matches!(inner, Expr::Field { .. }) {
                        if let Some(root) = rebound_field_root(inner, strings) {
                            names.insert(root.to_string());
                        }
                    }
                }
            }
        }
        Expr::Binary { left, right, .. } => {
            collect_assigned_expr(left, strings, names);
            collect_assigned_expr(right, strings, names);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => {
            collect_assigned_expr(expr, strings, names);
        }
        _ => {}
    }
}

fn lower_stmt(
    st: &Stmt,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> bool {
    // `f = x => body` / `let f = x => body`: calls of `f` inline the body.
    match st {
        Stmt::Let { name, init, .. }
        | Stmt::Assign { target: Expr::Ident { name, .. }, value: init, .. } => {
            if let Expr::Lambda { params, body, .. } = init {
                if let Some(p) = params.first() {
                    strings.lambdas.insert(name.clone(), (p.clone(), (**body).clone()));
                }
            }
        }
        _ => {}
    }
    match st {
        Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
        Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
        Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
        Stmt::Break { .. } => return false,
        Stmt::Let { name, ty, init, .. } => {
            let param_cell = cell_param_alias(init);
            let ref_cell = param_cell.is_some() || is_cell_handle(init, strings);
            let v = if let Some(cell) = param_cell { cell } else { lower_expr(
                init,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            ) };
            let v = if ref_cell { v } else { copy_flat_struct_ident(name, init, v, strings, counter, instructions) };
            register_let_tensor(name, ty.as_ref(), init, &v, strings, tensors);
            cell_write_back(name, &v, instructions);
            env.insert(name.clone(), v);
            if ref_cell {
                REF_CELLS.with(|r| r.borrow_mut().insert(name.clone()));
            }
            if let Some(Type::Tensor { dims, .. }) = ty.as_ref().map(peel_ref_ty) {
                for (i, d) in dims.iter().enumerate() {
                    if matches!(d, Dim::Dynamic) {
                        let dname = format!("{name}_d{i}");
                        if !dim_params.contains(&dname) {
                            dim_params.push(dname.clone());
                        }
                        if !env.contains_key(&dname) {
                            let n = tensors
                                .get(name)
                                .and_then(|t| t.concrete.get(i).copied().flatten())
                                .or_else(|| {
                                    let (rows, cols) = tensor_lit_shape(init)?;
                                    if dims.len() >= 2 {
                                        let r_i = dims.len() - 2;
                                        let c_i = dims.len() - 1;
                                        match i {
                                            x if x == r_i => Some(rows),
                                            x if x == c_i => Some(cols),
                                            _ => None,
                                        }
                                    } else {
                                        None
                                    }
                                });
                            let dssa = if let Some(n) = n {
                                push_const_dim(n, instructions, counter)
                            } else {
                                *counter += 1;
                                let dssa = format!("t{counter}");
                                instructions.push(IrInst::ConstInt {
                                    dest: dssa.clone(),
                                    value: 0,
                                });
                                dssa
                            };
                            env.insert(dname, dssa);
                        }
                    }
                }
            }
            strings.note_init(name, ty.as_ref(), init);
        }
        Stmt::Assign { target, value, span: assign_span } => {
            // A `List.new[String]()` stored straight into a field is owned by the struct, whose
            // glue releases its strings: built owned (`+s`), as inline in a constructor.
            let owned_value = match target {
                Expr::Field { .. } => crate::drops::own_inline_string_list(value),
                _ => None,
            };
            let value = owned_value.as_ref().unwrap_or(value);
            if lower_nested_field_assign(
                target,
                value,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            ) {
                return false;
            }
            if lower_borrowed_field_assign(
                target,
                value,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            ) {
                return false;
            }
            if let Expr::Field { base, field, .. } = target {
                if let Expr::Ident { name, .. } = base.as_ref() {
                    if let Some(sn) = strings.struct_types.get(name).cloned() {
                        if let Some(sdef) = strings.structs.get(&sn).cloned() {
                            if is_transparent_struct(&sdef) {
                                if is_ref_cell(name) {
                                    let cell = env.get(name).cloned().unwrap_or_else(|| "0".into());
                                    let v = lower_expr(value, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
                                    if let Some(fd) = sdef.fields.first() {
                                        let old = cell_get(&cell, counter, instructions);
                                        emit_owned_value_drop(&old, &fd.ty, strings, counter, instructions);
                                    }
                                    instructions.push(IrInst::Call { dest: None, func: "sal_cell_set".into(), args: vec![cell, v] });
                                    return false;
                                }
                                // As in Rust, the new value is computed first, then the old
                                // one is released (SPEC «Memoria»).
                                let old = env.get(name).cloned();
                                let v = lower_expr(
                                    value,
                                    instructions,
                                    env,
                                    counter,
                                    regions,
                                    tensors,
                                    dim_params,
                                    fn_names,
                                    host_literals,
                                    strings,
                                );
                                if let (Some(old), Some(fd)) = (old, sdef.fields.first()) {
                                    emit_owned_value_drop(&old, &fd.ty, strings, counter, instructions);
                                }
                                cell_write_back(name, &v, instructions);
                                env.insert(name.clone(), v);
                                return false;
                            }
                            if let Some(idx) = struct_field_index(&sdef, field) {
                                let writes_box = written_in_place(name, strings);
                                let mut new_val = lower_expr(
                                    value,
                                    instructions,
                                    env,
                                    counter,
                                    regions,
                                    tensors,
                                    dim_params,
                                    fn_names,
                                    host_literals,
                                    strings,
                                );
                                if matches!(&sdef.fields[idx].ty, Type::Ref { mutable: false, .. })
                                    && is_cell_handle(value, strings)
                                {
                                    new_val = cell_get(&new_val, counter, instructions);
                                }
                                let base_ssa = env.get(name).cloned().unwrap_or_else(|| "0".into());
                                // Drop the previous field (Rust overwrite) before storing.
                                *counter += 1;
                                let old = format!("t{counter}");
                                instructions.push(IrInst::Extract {
                                    dest: old.clone(),
                                    base: base_ssa.clone(),
                                    struct_name: sn.clone(),
                                    field_index: idx as u32,
                                });
                                if let Some(fd) = sdef.fields.get(idx) {
                                    emit_owned_value_drop(
                                        &old,
                                        &fd.ty,
                                        strings,
                                        counter,
                                        instructions,
                                    );
                                    emit_flat_block_drop(&old, &fd.ty, false, strings, instructions);
                                }
                                // `list_get` aliases and `&mut` params share a heap box: write
                                // in place. Owned locals are rebuilt so scalarize keeps slots.
                                if writes_box {
                                    *counter += 1;
                                    let idx_ssa = format!("t{counter}");
                                    instructions.push(IrInst::ConstInt {
                                        dest: idx_ssa.clone(),
                                        value: idx as i64,
                                    });
                                    instructions.push(IrInst::Call {
                                        dest: None,
                                        func: "sal_struct_set".into(),
                                        args: vec![base_ssa, idx_ssa, new_val],
                                    });
                                    return false;
                                }
                                let mut field_ssas = Vec::new();
                                for i in 0..sdef.fields.len() {
                                    if i == idx {
                                        field_ssas.push(new_val.clone());
                                    } else {
                                        *counter += 1;
                                        let d = format!("t{counter}");
                                        instructions.push(IrInst::Extract {
                                            dest: d.clone(),
                                            base: base_ssa.clone(),
                                            struct_name: sn.clone(),
                                            field_index: i as u32,
                                        });
                                        field_ssas.push(d);
                                    }
                                }
                                *counter += 1;
                                let dest = format!("t{counter}");
                                instructions.push(IrInst::Aggregate {
                                    dest: dest.clone(),
                                    struct_name: sn,
                                    fields: field_ssas,
                                });
                                env.insert(name.clone(), dest);
                                return false;
                            }
                        }
                    }
                }
            }
            if let Expr::Ident { name, .. } = target {
                let param_cell = cell_param_alias(value);
                let ref_cell = param_cell.is_some() || is_cell_handle(value, strings);
                strings.accumulate = if assign_accumulates_string(name, value, strings) {
                    Some(name.clone())
                } else {
                    None
                };
                let v = if let Some(cell) = param_cell { cell } else { lower_expr(
                    value,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                ) };
                strings.accumulate = None;
                let v = if ref_cell { v } else { copy_flat_struct_ident(name, value, v, strings, counter, instructions) };
                // Rebinding a struct local releases its previous value first (SPEC «Memoria»:
                // the new value is computed first, then the old one is released).
                if let Some(old) = env.get(name).cloned() {
                    if old != v && !overwrite_reinit_struct(name, &old, *assign_span, value.span().end, instructions, strings) {
                        reassign_struct_drop(name, &old, instructions, counter, strings);
                    }
                }
                register_let_tensor(name, None, value, &v, strings, tensors);
                cell_write_back(name, &v, instructions);
                env.insert(name.clone(), v);
                REF_CELLS.with(|r| {
                    if ref_cell { r.borrow_mut().insert(name.clone()); }
                    else { r.borrow_mut().remove(name); }
                });
                strings.note_init(name, None, value);
            } else if let Some(expr) = deref_field_cell(target, strings) {
                let v = lower_expr(value, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
                let cell = lower_expr(expr, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
                drop_cell_string(target, &cell, strings, counter, instructions);
                instructions.push(IrInst::Call { dest: None, func: "sal_cell_set".into(), args: vec![cell, v] });
            } else if let Some(name) = deref_cell_target(target) {
                // `*p = v` with `p` a cell parameter: the old value is released, the new one
                // is written back.
                let v = lower_expr(
                    value,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                );
                if is_ref_cell(&name) {
                    let cell = env.get(&name).cloned().unwrap_or_else(|| "0".into());
                    if let Some(sn) = strings.struct_types.get(&name).cloned() {
                        if let Some(fd) = strings.structs.get(&sn).and_then(|sd| sd.fields.first()).cloned() {
                            let old = cell_get(&cell, counter, instructions);
                            emit_owned_value_drop(&old, &fd.ty, strings, counter, instructions);
                        }
                    } else {
                        drop_cell_string(target, &cell, strings, counter, instructions);
                    }
                    instructions.push(IrInst::Call { dest: None, func: "sal_cell_set".into(), args: vec![cell, v] });
                    return false;
                }
                if let Some(old) = env.get(&name).cloned() {
                    if let Some(sn) = strings.struct_types.get(&name).cloned() {
                        if let Some(fd) = strings.structs.get(&sn).and_then(|sd| sd.fields.first()).cloned() {
                            emit_owned_value_drop(&old, &fd.ty, strings, counter, instructions);
                        }
                    } else if deref_pointee_string(target, strings) {
                        emit_owned_value_drop(&old, &string_type(target.span()), strings, counter, instructions);
                    } else if let Some(ty) = match target {
                        Expr::Unary { expr, .. } => pointee_enum(expr, strings),
                        _ => None,
                    } {
                        emit_owned_value_drop(&old, &ty, strings, counter, instructions);
                    }
                }
                cell_write_back(&name, &v, instructions);
                env.insert(name, v);
            } else if let Some((expr, ty)) = deref_block_target(target, strings) {
                let v = lower_expr(value, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
                let v = match copy_value_struct(&ty, strings) {
                    // `*r = xs.get(0)`: the block is still the list's, and a `Copy` struct is
                    // read out of it. `xs.pop()` hands its block over.
                    Some((sn, n)) if !hands_block_over(value) => copy_struct_fields(&v, &sn, n, counter, instructions),
                    _ => copy_flat_struct_ident("", value, v, strings, counter, instructions),
                };
                let place = lower_expr(expr, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
                store_block(&place, &v, &ty, strings, counter, instructions);
            } else {
                lower_expr(
                    value,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                );
            }
        }
        Stmt::Expr(e) => {
            lower_expr(
                e,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            );
        }
        Stmt::Return { value, .. } => {
            let val = if let Some(v) = value {
                lower_expr(
                    v,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                )
            } else {
                *counter += 1;
                let z = format!("t{counter}");
                instructions.push(IrInst::ConstInt {
                    dest: z.clone(),
                    value: 0,
                });
                z
            };
            return_struct_drops(false, st, instructions, env, counter, strings);
            instructions.push(IrInst::Return { value: val });
            return true;
        }
        Stmt::While { cond, body, .. } => {
            let mut assigned = HashSet::new();
            collect_assigned_block(body, strings, &mut assigned);
            let mut names: Vec<String> = assigned
                .into_iter()
                .filter(|n| env.contains_key(n))
                .collect();
            names.sort();

            let mut loop_env = env.clone();
            let mut specs = Vec::new();
            for name in names {
                let incoming = env[&name].clone();
                *counter += 1;
                let dest = format!("t{counter}");
                loop_env.insert(name.clone(), dest.clone());
                specs.push((name, incoming, dest));
            }

            let mut cond_insts = Vec::new();
            let mut cond_env = loop_env.clone();
            let c = lower_expr(
                cond,
                &mut cond_insts,
                &mut cond_env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            );
            let mut body_insts = Vec::new();
            let mut body_env = loop_env;
            let mut body_diverged = false;
            // The body is a scope of its own, as an `if` branch: the struct locals it binds are
            // released at the end of each pass (Rust drops them per iteration), and a `return`
            // inside it releases them first.
            let outer: HashSet<String> = env.keys().cloned().collect();
            OPEN_BRANCHES.with(|b| b.borrow_mut().push((body.clone(), outer.clone())));
            for st in &body.stmts {
                if lower_stmt(
                    st,
                    &mut body_insts,
                    &mut body_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                ) {
                    body_diverged = true;
                    break;
                }
            }
            if !body_diverged {
                if let Some(t) = &body.tail {
                    lower_expr(
                        t,
                        &mut body_insts,
                        &mut body_env,
                        counter,
                        regions,
                        tensors,
                        dim_params,
                        fn_names,
                        host_literals,
                        strings,
                    );
                }
            }
            OPEN_BRANCHES.with(|b| b.borrow_mut().pop());
            if !body_diverged {
                block_struct_drops(body, &mut body_insts, &body_env, counter, strings, &outer);
            }
            let mut carried = Vec::new();
            for (name, incoming, dest) in specs {
                let updated = body_env.get(&name).cloned().unwrap_or_else(|| incoming.clone());
                let updated = if updated == dest {
                    incoming.clone()
                } else {
                    updated
                };
                if let Some(info) = tensors
                    .get(&updated)
                    .cloned()
                    .or_else(|| tensors.get(&incoming).cloned())
                {
                    tensors.insert(dest.clone(), info);
                }
                env.insert(name, dest.clone());
                carried.push(WhileCarry {
                    dest,
                    incoming,
                    updated,
                });
            }
            instructions.push(IrInst::While {
                cond_insts,
                cond: c,
                body: body_insts,
                carried,
            });
        }
    }
    false
}

fn call_fn_tensor_ret<'a>(
    init: &Expr,
    strings: &'a StringEnv,
) -> Option<&'a Type> {
    let Expr::Call { func, .. } = init else {
        return None;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return None;
    };
    strings.fn_tensor_rets.get(name)
}

fn tensor_info_from_type(ty: &Type) -> Option<TensorInfo> {
    let Type::Tensor {
        elem, dims, place, ..
    } = peel_ref_ty(ty)
    else {
        return None;
    };
    let concrete = dims
        .iter()
        .map(|d| match d {
            Dim::Static(n) => Some(*n),
            Dim::Dynamic => None,
        })
        .collect();
    Some(TensorInfo {
        elem: *elem,
        dims: dims.clone(),
        place: place.clone(),
        concrete,
    })
}

fn register_ssa_tensor(ty: &Type, ir_ssa: &str, tensors: &mut HashMap<String, TensorInfo>) {
    if let Some(info) = tensor_info_from_type(ty) {
        tensors.insert(ir_ssa.to_string(), info);
    }
}

fn register_let_tensor(
    name: &str,
    ty: Option<&Type>,
    init: &Expr,
    ir_name: &str,
    strings: &StringEnv,
    tensors: &mut HashMap<String, TensorInfo>,
) {
    let lit = tensor_lit_shape(init);
    let load_ty = load_type_arg(init);
    let call_ret = call_fn_tensor_ret(init, strings);
    let annotated = ty.or(load_ty.as_ref()).or(call_ret);
    let info = if let Some(Type::Tensor { elem, dims, .. }) = annotated {
        let mut concrete: Vec<Option<u64>> = dims
            .iter()
            .map(|d| match d {
                Dim::Static(n) => Some(*n),
                Dim::Dynamic => None,
            })
            .collect();
        if let Some((rows, cols)) = lit {
            // Literal resolves `?` (and fills static axes) with real extents.
            if dims.len() >= 2 {
                let r_i = dims.len() - 2;
                let c_i = dims.len() - 1;
                concrete[r_i] = Some(rows);
                concrete[c_i] = Some(cols);
            }
        }
        Some(TensorInfo {
            elem: *elem,
            dims: dims.clone(),
            place: annotated
                .and_then(|t| match t {
                    Type::Tensor { place, .. } => Some(place.clone()),
                    _ => None,
                })
                .unwrap_or(Place::Cpu),
            concrete,
        })
    } else if let Some((rows, cols)) = lit {
        Some(TensorInfo {
            elem: TensorElem::F32,
            dims: vec![Dim::Static(rows), Dim::Static(cols)],
            place: Place::Cpu,
            concrete: vec![Some(rows), Some(cols)],
        })
    } else {
        None
    };
    if let Some(info) = info {
        tensors.insert(ir_name.to_string(), info.clone());
        tensors.insert(name.to_string(), info);
    }
}

/// `load[F32, 4, 4](…)` o `load[Tensor[F32, m, n] on …](…)`.
fn load_type_arg(e: &Expr) -> Option<Type> {
    let Expr::Call {
        func, type_args, span, ..
    } = e
    else {
        return None;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return None;
    };
    if name != "load" || type_args.is_empty() {
        return None;
    }
    match type_args.first() {
        Some(TypeArg::Type(Type::Tensor { .. })) => match &type_args[0] {
            TypeArg::Type(ty) => Some(ty.clone()),
            TypeArg::Dim(_) => None,
        },
        Some(TypeArg::Type(Type::Named { name, .. })) => {
            let elem = match name.as_str() {
                "F32" => TensorElem::F32,
                "F16" => TensorElem::F16,
                "BF16" => TensorElem::BF16,
                "I8" => TensorElem::I8,
                _ => return None,
            };
            let mut dims = Vec::new();
            for a in type_args.iter().skip(1) {
                match a {
                    TypeArg::Dim(d) => dims.push(d.clone()),
                    _ => return None,
                }
            }
            Some(Type::Tensor {
                elem,
                dims,
                place: Place::Cpu,
                span: *span,
            })
        }
        _ => None,
    }
}

fn tensor_lit_shape(e: &Expr) -> Option<(u64, u64)> {
    let Expr::TensorLit { rows, .. } = e else {
        return None;
    };
    let nrows = rows.len() as u64;
    let ncols = rows.first().map(|r| r.len() as u64).unwrap_or(0);
    Some((nrows, ncols))
}

/// The rows, columns and cells of a literal; a cell that is no constant is 0 (`sal_tensor_set`
/// stores it).
fn tensor_lit_data(rows: &[Vec<Expr>]) -> (u64, u64, Vec<f32>) {
    let nrows = rows.len() as u64;
    let ncols = rows.first().map(|r| r.len() as u64).unwrap_or(0);
    let mut data = Vec::with_capacity((nrows * ncols) as usize);
    for row in rows {
        for cell in row {
            data.push(expr_as_f32(cell).unwrap_or(0.0));
        }
    }
    (nrows, ncols, data)
}

/// The scalar `v` of `e` as the bits of an f64: an `Int` that is no constant is converted.
fn scalar_as_float(
    v: String,
    e: &Expr,
    strings: &StringEnv,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> String {
    if !matches!(strings.expr_type(e).map(peel_ref_ty), Some(Type::Named { name, .. }) if name == "Int")
        || expr_as_f32(e).is_some()
    {
        return v;
    }
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::Call { dest: Some(dest.clone()), func: "sal_int_to_float".into(), args: vec![v] });
    dest
}

fn expr_as_f32(e: &Expr) -> Option<f32> {
    match e {
        Expr::Float { value, .. } => Some(*value as f32),
        Expr::Int { value, .. } => Some(*value as f32),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } => expr_as_f32(expr).map(|v| -v),
        _ => None,
    }
}

/// Cada `elsif` baja como un `if` anidado en la rama else, en el mismo orden.
fn else_block_for_elsifs(else_block: Option<Block>, elsifs: &[Elsif]) -> Option<Block> {
    if elsifs.is_empty() {
        return else_block;
    }
    let mut else_b = else_block;
    for arm in elsifs.iter().rev() {
        let nested = Expr::If {
            cond: Box::new(arm.cond.clone()),
            then_block: arm.body.clone(),
            elsifs: Vec::new(),
            else_block: else_b,
            span: arm.span,
        };
        else_b = Some(Block {
            stmts: Vec::new(),
            tail: Some(Box::new(nested)),
            span: arm.span,
        });
    }
    else_b
}

fn maybe_box_for_any(
    e: &Expr,
    payload: String,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
    strings: &mut StringEnv,
) -> String {
    let Some((tname, protocol)) = strings.any_coercion(e.span()) else {
        return payload;
    };
    let borrowed = strings.expr_is_ref(e);
    let vtable = crate::protocols::vtable_global(&tname, &protocol);
    let drop_slot = strings
        .protocols
        .get(&protocol)
        .map(|p| crate::protocols::drop_slot(p) as u32)
        .unwrap_or(0);
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::AnyBox {
        dest: dest.clone(),
        vtable,
        payload,
        drop_slot,
    });
    if borrowed {
        strings.any_shells.push(dest.clone());
    }
    dest
}

/// Frees the shells of the borrowed `any` boxes made since `mark` (the arguments of the call
/// just emitted): the value inside still belongs to the caller.
fn free_any_shells(mark: usize, instructions: &mut Vec<IrInst>, strings: &mut StringEnv) {
    for shell in strings.any_shells.split_off(mark) {
        instructions.push(IrInst::Call {
            dest: None,
            func: "sal_any_free_shell".into(),
            args: vec![shell],
        });
    }
}

fn lower_expr_simple(
    e: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    tensors: &mut HashMap<String, TensorInfo>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let mut empty_dims = Vec::new();
    lower_expr(
        e,
        instructions,
        env,
        counter,
        &mut Vec::new(),
        tensors,
        &mut empty_dims,
        fn_names,
        host_literals,
        strings,
    )
}

/// Runtime container kind: Int 0, Float 1, Bool 2, String 3.
fn scalar_kind(ty: &crate::ast::Type) -> i64 {
    match ty {
        crate::ast::Type::Named { name, .. } => match name.as_str() {
            "Float" => 1,
            "Bool" => 2,
            "String" => 3,
            _ => 0,
        },
        _ => 0,
    }
}

fn struct_layout_name_in_map(
    ty: &crate::ast::Type,
    structs: &HashMap<String, crate::ast::StructDef>,
) -> Option<String> {
    let (name, args, qual) = match ty {
        crate::ast::Type::Named { name, args, .. } => (name.as_str(), args.as_slice(), None),
        crate::ast::Type::Qualified { qual, name, args, .. } => (name.as_str(), args.as_slice(), Some(qual.as_str())),
        _ => return None,
    };
    if !args.is_empty() {
        let instance = crate::specialize::mangled_name(name, args);
        if structs.contains_key(&instance) {
            return Some(instance);
        }
        if let Some(qual) = qual {
            let qualified = format!("{qual}_{name}");
            let instance = crate::specialize::mangled_name(&qualified, args);
            if structs.contains_key(&instance) {
                return Some(instance);
            }
        }
    }
    structs.contains_key(name).then(|| name.to_string())
}

fn enum_layout_name_in_map(
    ty: &crate::ast::Type,
    enums: &HashMap<String, crate::ast::EnumDef>,
) -> Option<String> {
    let (name, args, qual) = match ty {
        crate::ast::Type::Named { name, args, .. } => (name.as_str(), args.as_slice(), None),
        crate::ast::Type::Qualified { qual, name, args, .. } => (name.as_str(), args.as_slice(), Some(qual.as_str())),
        _ => return None,
    };
    // Option and Result are compiler-provided generic enums; their definitions are
    // not necessarily present in the module layout map, but their runtime boxes
    // still require enum destruction when stored in owned containers.
    if !args.is_empty() && matches!(name, "Option" | "Result") {
        return Some(name.to_string());
    }
    if !args.is_empty() {
        let instance = crate::specialize::mangled_name(name, args);
        if enums.get(&instance).is_some_and(|e| e.type_params.is_empty()) {
            return Some(instance);
        }
        if let Some(qual) = qual {
            let qualified = format!("{qual}_{name}");
            let instance = crate::specialize::mangled_name(&qualified, args);
            if enums.get(&instance).is_some_and(|e| e.type_params.is_empty()) {
                return Some(instance);
            }
        }
    }
    if enums.contains_key(name) {
        return Some(name.to_string());
    }
    enums.iter()
        .find(|(candidate, e)| !e.type_params.is_empty() && name.starts_with(&format!("{candidate}__")))
        .map(|(candidate, _)| candidate.clone())
}

/// Element descriptor of `list_new[T]()` (read by `sal_list_new_desc`): `i` a Copy
/// scalar, `s` a String, `E` an enum, `S(d..)` a flat struct whose field k is described by d_k.
/// Any other element type is a Copy scalar here, as before the descriptors.
pub(crate) fn list_desc(
    type_args: &[crate::ast::TypeArg],
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
    owned: bool,
) -> String {
    let base = match type_args.first() {
        Some(crate::ast::TypeArg::Type(t)) => type_desc(t, structs, enums, owned),
        _ => "i".into(),
    };
    if owned { format!("+{base}") } else { base }
}

/// Descriptor of a concrete struct value (`S(d..)`), after generic specialization.
pub(crate) fn struct_desc(
    name: &str,
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
) -> Option<String> {
    struct_desc_at(name, structs, enums, 0)
}

fn struct_desc_at(
    name: &str,
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
    depth: u32,
) -> Option<String> {
    if depth > 16 { return None; }
    let sd = structs.get(name)?;
    if !sd.type_params.is_empty() || sd.fields.len() < 2 || sd.has_drop() {
        return None;
    }
    let mut out = String::from("S(");
    for f in &sd.fields {
        out.push_str(&field_desc(&f.ty, structs, enums, depth + 1)?);
    }
    out.push(')');
    Some(out)
}

fn field_desc(
    t: &crate::ast::Type,
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
    depth: u32,
) -> Option<String> {
    if let crate::ast::Type::Named { name, args, .. } | crate::ast::Type::Qualified { name, args, .. } = t {
        if args.is_empty() {
            match name.as_str() {
                "Int" | "Float" | "Bool" | "Symbol" => return Some("i".into()),
                "String" => return Some("s".into()),
                _ => {}
            }
        }
    }
    if enum_layout_name_in_map(t, enums).is_some() {
        return Some("E".into());
    }
    let name = struct_layout_name_in_map(t, structs)?;
    struct_desc_at(&name, structs, enums, depth)
}

/// Descriptor of `T` in `list_new[T]()`; generic enum instances use `E` when owned.
fn type_desc(
    t: &crate::ast::Type,
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
    owned: bool,
) -> String {
    if let crate::ast::Type::Named { name, args, .. } | crate::ast::Type::Qualified { name, args, .. } = t {
        if args.is_empty() {
            if name == "String" { return "s".into(); }
            if name == "Bool" { return "b".into(); }
        }
    }
    if owned && enum_layout_name_in_map(t, enums).is_some() {
        return "E".into();
    }
    struct_layout_name_in_map(t, structs)
        .and_then(|name| struct_desc(&name, structs, enums))
        .unwrap_or_else(|| "i".into())
}


fn struct_val_kind(
    name: &str,
    structs: &HashMap<String, crate::ast::StructDef>,
    _enums: &HashMap<String, crate::ast::EnumDef>,
) -> Option<i64> {
    let sd = structs.get(name)?;
    if !sd.type_params.is_empty() || sd.fields.len() < 2 {
        return None;
    }
    let mut kind = 4i64 | ((sd.fields.len() as i64) << 4);
    for (i, f) in sd.fields.iter().enumerate() {
        if matches!(&f.ty, crate::ast::Type::Named { name, args, .. } if args.is_empty() && name == "String") {
            kind |= 1 << (12 + i);
        }
    }
    Some(kind)
}

fn dict_val_kind(
    ty: &crate::ast::Type,
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
) -> i64 {
    if let crate::ast::Type::Named { name, args, .. } | crate::ast::Type::Qualified { name, args, .. } = ty {
        if args.is_empty() && name == "String" { return 3; }
    }
    if enum_layout_name_in_map(ty, enums).is_some() { return 5; }
    struct_layout_name_in_map(ty, structs)
        .and_then(|name| struct_val_kind(&name, structs, enums))
        .unwrap_or(0)
}

/// Runtime kinds of `dict_new[K, V]()`: the key and the value.
fn dict_kinds(
    type_args: &[crate::ast::TypeArg],
    structs: &HashMap<String, crate::ast::StructDef>,
    enums: &HashMap<String, crate::ast::EnumDef>,
) -> Vec<i64> {
    let mut out = vec![0i64, 0];
    for (i, a) in type_args.iter()
        .filter_map(|a| match a {
            crate::ast::TypeArg::Type(t) => Some(t),
            crate::ast::TypeArg::Dim(_) => None,
        })
        .take(2)
        .enumerate()
    {
        out[i] = if i == 0 { scalar_kind(a) } else { dict_val_kind(a, structs, enums) };
    }
    out
}

fn matmul_runtime_name(tensors: &HashMap<String, TensorInfo>, lhs: &str) -> String {
    match tensors.get(lhs).map(|t| t.elem) {
        Some(TensorElem::F16) => "sal_matmul_f16".into(),
        Some(TensorElem::BF16) => "sal_matmul_bf16".into(),
        _ => "sal_matmul_f32".into(),
    }
}

fn runtime_call_name(fname: &str, fn_names: &HashMap<String, ()>) -> String {
    if matches!(fname, "$dict_nested_at" | "$dict_nested_index" | "$dict_nested_put" | "$dict_nested_put_owned" | "$dict_nested_has" | "$dict_nested_remove" | "$dict_nested_slot") {
        return format!("sal_{}", &fname[1..]);
    }
    if matches!(fname, "dict_at" | "dict_index") {
        return "sal_dict_borrow_raw".into();
    }
    if matches!(fname, "$dict_iter_end" | "$dict_iter_next" | "$dict_iter_key" | "$dict_iter_value") {
        return format!("sal_{}", &fname[1..]);
    }
    if fname == "dict_at_mut" {
        return "sal_dict_borrow_slot".into();
    }
    if fname == "dict_clear" {
        return "sal_dict_clear_entries".into();
    }
    // Drop glue (`drop.<S>`) is an IR function: the drops pass calls it by that name.
    if fname.starts_with("drop.") {
        return fname.to_string();
    }
    // List ops and the prelude's builtin wrappers always hit the runtime: those prelude bodies
    // are signatures only (`fn str_as_int(s) str_as_int(s)` would call itself once the prelude
    // is an imported module).
    if fname == "list_clone" {
        return "sal_list_clone_val".into();
    }
    if fname == "dict_clone" {
        return "sal_dict_clone_val".into();
    }
    if fname == "bytes_clone" {
        return "sal_bytes_clone_val".into();
    }
    if fname == "enum_copy" {
        return "sal_enum_copy".into();
    }
    // `s.to_str()` on a `Symbol` is the symbol itself read as a `String` (subplan 19).
    if fname == "symbol_name" {
        return "sal_str_from_int".into();
    }
    // `s.into_raw()` hands the String over as its address: same bytes, no free (SPEC
    // «Frontera de asas»). Only the ownership differs from `s.to_int()`.
    if fname == "str_into_raw" {
        return "sal_str_as_int".into();
    }
    if matches!(
        fname,
        "list_new" | "list_push" | "list_len" | "list_get" | "list_option_get_ref" | "list_option_get_mut" | "list_set" | "list_pop" | "list_pop_drop" | "list_reverse" | "dict_new"
            | "dict_put" | "dict_get" | "dict_has" | "dict_contains_key" | "dict_len" | "dict_remove" | "dict_keys" | "dict_values"
            | "dict_get_or" | "dict_pop" | "dict_pop_or" | "dict_last_key" | "dict_setdefault" | "dict_update" | "list_free" | "dict_free" | "enum_free" | "struct_free" | "struct_free_box" | "tensor_free" | "any_free"
            | "str_from_int" | "str_as_int" | "str_into_raw" | "str_to_f64_bits" | "f64_bits_to_str" | "now_ns" | "str_bytes"
    ) {
        return format!("sal_{fname}");
    }
    if fn_names.contains_key(fname) {
        return fname.to_string();
    }
    if fname == "matmul" {
        return "sal_matmul_f32".into();
    }
    if is_runtime_builtin(fname) {
        format!("sal_{fname}")
    } else {
        format!("sal_{fname}")
    }
}

fn is_runtime_builtin(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "load"
            | "matmul"
            | "qmatmul"
            | "attention"
            | "softmax"
            | "relu"
            | "silu"
            | "rms_norm"
            | "rope"
            | "map"
            | "reduce"
            | "tensor_append"
            | "argmax"
            | "where"
            | "index"
            | "read_file"
            | "write_file"
            | "path_readable"
            | "regex_valid"
            | "write_png"
            | "image_new"
            | "print_str"
            | "eprint_str"
            | "getenv"
            | "mkdir_p"
            | "argc"
            | "argv"
            | "str_eq"
            | "str_contains"
            | "str_index_of"
            | "str_index_from"
            | "str_concat"
            | "str_len"
            | "str_bytes"
            | "str_char"
            | "str_skip"
            | "str_hash"
            | "map_new"
            | "map_get"
            | "map_put"
            | "map_free"
            | "map_free_owned"
            | "ir_text"
            | "lex_src"
            | "str_slice"
            | "int_to_str"
            | "char_to_str"
            | "str_from_int"
            | "str_as_int"
            | "str_into_raw"
            | "str_to_f64_bits"
            | "f64_bits_to_str"
            | "now_ns"
            | "strdup"
            | "free"
            | "select_str"
            | "copy_file"
            | "copy_self"
            | "not"
            | "gated_print_str"
            | "gated_copy_self"
            | "vec_new"
            | "vec_push"
            | "vec_get"
            | "vec_set"
            | "vec_len"
            | "vec_free"
            | "list_option_get_ref"
            | "list_option_get_mut"
            | "list_free"
            | "dict_free"
            | "enum_free"
            | "any_free"
            | "struct_free"
            | "struct_free_box"
            | "enum_owns"
            | "enum_take"
            | "enum_box_id"
            | "bytes_free"
            | "thread_free"
            | "sem_free"
            | "mutex_free"
            | "chan_free"
            | "thread_join"
            | "sem_new"
            | "sem_acquire"
            | "sem_try_acquire"
            | "sem_release"
            | "chan_send"
            | "chan_recv"
            | "chan_close"
            | "mutex_enter"
            | "mutex_leave"
            | "bytes_new"
            | "bytes_len"
            | "bytes_get_u8"
            | "bytes_get_u16"
            | "bytes_get_u32"
            | "bytes_get_i64"
            | "bytes_set_u8"
            | "bytes_set_u16"
            | "bytes_set_u32"
            | "bytes_set_i64"
            | "bytes_fill"
            | "bytes_fill_u32"
            | "bytes_copy"
            | "str_bytes_copy"
            | "bytes_to_str"
            | "bytes_view"
            | "bytes_view_mem"
            | "bytes_ptr"
            | "bytes_leak"
            | "syscall"
            | "list_new"
            | "list_new_owned"
            | "list_push"
            | "list_len"
            | "list_box_id"
            | "list_get"
            | "dict_new"
            | "dict_put"
            | "dict_get"
            | "dict_has"
            | "dict_contains_key"
            | "dict_len"
            | "dict_remove"
            | "dict_clear"
            | "dict_at"
            | "dict_index"
            | "$dict_nested_at"
            | "$dict_nested_index"
            | "$dict_nested_put"
            | "$dict_nested_put_owned"
            | "$dict_nested_has"
            | "$dict_nested_remove"
            | "$dict_nested_slot"
            | "$dict_iter_end"
            | "$dict_iter_next"
            | "$dict_iter_key"
            | "$dict_iter_value"
            | "dict_at_mut"
            | "dict_keys"
            | "dict_values"
            | "dict_get_or"
            | "dict_pop"
            | "dict_pop_or"
            | "dict_last_key"
            | "dict_setdefault"
            | "dict_update"
            | "list_set"
            | "list_pop"
            | "list_pop_drop"
            | "list_reverse"
            | "clang"
            | "clang_obj"
            | "link_objs"
            | "realpath"
            | "tmp_path"
            | "exec_capture"
            | "exec_compile"
            | "gated_exec_compile"
            | "place_launches"
            | "panic"
    )
}

/// Lowers `e`. A call frees, once it is emitted, the shells of the borrowed `any` boxes its
/// arguments made (a temporary that lives for the call, as in Rust).
fn lower_expr(
    e: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let shells = strings.any_shells.len();
    if let Expr::Field { span, .. } = e {
        if let Some(place) = FIELD_MOVES.with(|m| m.borrow().get(&(span.start, span.end)).cloned()) {
            let key = format!("__fmv:{place}");
            if env.contains_key(&key) {
                *counter += 1;
                let zero = format!("t{counter}");
                instructions.push(IrInst::ConstInt { dest: zero.clone(), value: 0 });
                FIELD_FLAG_ZERO.with(|z| z.borrow_mut().insert(zero.clone()));
                env.insert(key, zero);
            }
        }
    }
    let lent = lend_cell_params(e);
    let v = lower_expr_inner(
        lent.as_ref().unwrap_or(e),
        instructions,
        env,
        counter,
        regions,
        tensors,
        dim_params,
        fn_names,
        host_literals,
        strings,
    );
    if strings.any_shells.len() > shells && matches!(e, Expr::Call { .. }) {
        free_any_shells(shells, instructions, strings);
    }
    // Where `e` goes into an `any[P]` (an argument, a `let`, a returned value, a field or a
    // payload), its value is boxed here: infer registered the coercion on `e`'s span.
    maybe_box_for_any(e, v, instructions, counter, strings)
}

fn lower_expr_inner(
    e: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    match e {
        Expr::Int { value, .. } => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstInt {
                dest: dest.clone(),
                value: *value,
            });
            dest
        }
        Expr::String { value, .. } => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstString {
                dest: dest.clone(),
                value: value.clone(),
            });
            dest
        }
        Expr::Bool { value, .. } => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstInt {
                dest: dest.clone(),
                value: if *value { 1 } else { 0 },
            });
            dest
        }
        // `()`: a `Unit` value is the word 0, as the value of a block without a tail.
        Expr::Unit { .. } => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstInt { dest: dest.clone(), value: 0 });
            dest
        }
        Expr::Float { value, .. } => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstFloat {
                dest: dest.clone(),
                value: *value,
            });
            dest
        }
        Expr::TensorLit { rows: cells, .. } => {
            // The cells that are no constant run first, in order; the literal holds 0 in their place.
            let mut computed: Vec<(usize, String)> = Vec::new();
            for (i, cell) in cells.iter().flatten().enumerate() {
                if expr_as_f32(cell).is_none() {
                    let v = lower_expr_simple(cell, instructions, env, counter, tensors, fn_names, host_literals, strings);
                    computed.push((i, scalar_as_float(v, cell, strings, instructions, counter)));
                }
            }
            *counter += 1;
            let dest = format!("t{counter}");
            // The literal is allocated here: one in a loop is a new tensor each turn.
            instructions.push(IrInst::Call {
                dest: Some(dest.clone()),
                func: "sal_tensor_lit".into(),
                args: vec![],
            });
            for (i, v) in computed {
                let at = push_const_dim(i as u64, instructions, counter);
                instructions.push(IrInst::Call {
                    dest: None,
                    func: "sal_tensor_set".into(),
                    args: vec![dest.clone(), at, v],
                });
            }
            {
                let (rows, cols, data) = tensor_lit_data(cells);
                host_literals.push(IrHostLiteral {
                    ir_name: dest.clone(),
                    rows,
                    cols,
                    data,
                });
                tensors.insert(
                    dest.clone(),
                    TensorInfo {
                        elem: TensorElem::F32,
                        dims: vec![Dim::Static(rows), Dim::Static(cols)],
                        place: Place::Cpu,
                        concrete: vec![Some(rows), Some(cols)],
                    },
                );
            }
            dest
        }
        Expr::Ident { name, .. } => {
            if let Some(cell) = cell_local(name) {
                return cell_get(&cell, counter, instructions);
            }
            if let Some(v) = env.get(name) {
                return v.clone();
            }
            if let Some(cv) = strings.consts.get(name).cloned() {
                *counter += 1;
                let dest = format!("t{counter}");
                match cv {
                    crate::consteval::ConstValue::Int(value) => {
                        instructions.push(IrInst::ConstInt {
                            dest: dest.clone(),
                            value,
                        });
                    }
                    crate::consteval::ConstValue::Bool(value) => {
                        instructions.push(IrInst::ConstInt {
                            dest: dest.clone(),
                            value: if value { 1 } else { 0 },
                        });
                    }
                    crate::consteval::ConstValue::Float(value) => {
                        instructions.push(IrInst::ConstFloat {
                            dest: dest.clone(),
                            value,
                        });
                    }
                    crate::consteval::ConstValue::Str(value) => {
                        instructions.push(IrInst::ConstString {
                            dest: dest.clone(),
                            value,
                        });
                    }
                    crate::consteval::ConstValue::Symbol(name) => {
                        instructions.push(IrInst::ConstSymbol {
                            dest: dest.clone(),
                            name,
                        });
                    }
                }
                return dest;
            }
            if let Some((edef, vdef)) = find_variant_in_enums(name, &strings.enums) {
                if vdef.fields.is_empty() {
                    *counter += 1;
                    let dest = format!("t{counter}");
                    let vidx = enum_variant_index(edef, &vdef.name).unwrap_or(0) as u32;
                    instructions.push(IrInst::EnumMake {
                        dest: dest.clone(),
                        enum_name: edef.name.clone(),
                        variant_index: vidx,
                        payload: Vec::new(),
                        owned: 0,
                    });
                    return dest;
                }
            }
            name.clone()
        }
        // `a && b` is `if a then b else false`; `a || b` is `if a then true else b`. The
        // right operand runs only on the branch that needs it, so the short circuit is the
        // same control flow the `if` already lowers.
        Expr::Binary {
            op: op @ (BinOp::And | BinOp::Or),
            left,
            right,
            span,
        } => {
            let lit = |value: bool| Expr::Bool { value, span: *span };
            let tail = |e: Expr| Block {
                stmts: Vec::new(),
                tail: Some(Box::new(e)),
                span: *span,
            };
            // The result is a truth value: an `Int` right operand becomes `right != 0`
            // (a `Bool` is already 0 or 1, so the comparison leaves it unchanged).
            let truth = |e: &Expr| Expr::Binary {
                op: BinOp::Ne,
                left: Box::new(e.clone()),
                right: Box::new(Expr::Int { value: 0, span: *span }),
                span: *span,
            };
            // The temporaries of the operand (`crate::drops::desugar_moves` puts them in a block)
            // are locals of the branch, which releases its structs when it ends.
            let truth = match right.as_ref() {
                Expr::Block(Block { stmts, tail: Some(t), span }) => {
                    Block { stmts: stmts.clone(), tail: Some(Box::new(truth(t))), span: *span }
                }
                e => tail(truth(e)),
            };
            let (then_block, else_block) = if *op == BinOp::And {
                (truth, tail(lit(false)))
            } else {
                (tail(lit(true)), truth)
            };
            let short = Expr::If {
                cond: left.clone(),
                then_block,
                elsifs: Vec::new(),
                else_block: Some(else_block),
                span: *span,
            };
            lower_expr(
                &short,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            )
        }
        Expr::Binary {
            op,
            left,
            right,
            ..
        } => {
            // `x = x + ...`: only the leftmost leaf of the chain may be the accumulator.
            let acc = strings.accumulate.take();
            if *op == BinOp::Add && strings.add_is_string_concat(e) {
                return lower_string_chain(
                    e,
                    acc,
                    instructions,
                    env,
                    counter,
                    tensors,
                    fn_names,
                    host_literals,
                    strings,
                );
            }
            let l = lower_expr_simple(left, instructions, env, counter, tensors, fn_names, host_literals, strings);
            let l = read_operand(left, l, counter, instructions);
            let r = lower_expr_simple(right, instructions, env, counter, tensors, fn_names, host_literals, strings);
            let r = read_operand(right, r, counter, instructions);
            *counter += 1;
            let dest = format!("t{counter}");
            // `relu(a) * 2.0`: a call is a tensor by its type.
            for (e, ssa) in [(left, &l), (right, &r)] {
                if tensor_info_for_ssa(ssa, env, tensors).is_none() {
                    if let Some(info) = strings.expr_type(e).and_then(tensor_info_from_type) {
                        tensors.insert(ssa.clone(), info);
                    }
                }
            }
            if let Some(tb) = try_tensor_bin(
                op,
                &l,
                left,
                &r,
                right,
                strings,
                dest.clone(),
                tensors,
                env,
                dim_params,
                instructions,
                counter,
            ) {
                return tb;
            }
            let op_s = match op {
                BinOp::Add => "add",
                BinOp::Sub => "sub",
                BinOp::Mul => "mul",
                BinOp::Div => "div",
                BinOp::Mod => "mod",
                BinOp::Band => "band",
                BinOp::Bxor => "bxor",
                BinOp::Bor => "bor",
                BinOp::Shl => "shl",
                BinOp::Shr => "shr",
                BinOp::Eq => "eq",
                BinOp::Ne => "ne",
                BinOp::Lt => "lt",
                BinOp::Le => "le",
                BinOp::Gt => "gt",
                BinOp::Ge => "ge",
                BinOp::And | BinOp::Or => unreachable!("`&&` and `||` are lowered as `if`"),
            };
            let is_float = strings.expr_is_float(left) || strings.expr_is_float(right);
            let op_s = if is_float { format!("f{op_s}") } else { op_s.to_string() };
            instructions.push(IrInst::Binary {
                dest: dest.clone(),
                op: op_s,
                left: l,
                right: r,
            });
            dest
        }
        Expr::Unary { op, expr, .. } => {
            if matches!(op, UnOp::RefMut) {
                if let Expr::Ident { name, .. } = expr.as_ref() {
                    if let Some(cell) = cell_local(name) {
                        return cell;
                    }
                }
                if let Some(cell) = cell_param_alias(expr) {
                    return cell;
                }
                // Transparent wrappers (including a generic wrapper instantiated
                // over a scalar) share their underlying cell.
                if let Some(base) = transparent_cell_source(expr, strings) {
                    if let Some(cell) = cell_param_alias(base) {
                        return cell;
                    }
                    if let Expr::Ident { name, .. } = base {
                        if let Some(cell) = cell_local(name) {
                            return cell;
                        }
                    }
                    return lower_expr_simple(base, instructions, env, counter, tensors, fn_names, host_literals, strings);
                }
                if let Some(r) = reborrowed_cell(expr, strings) {
                    if let Some(cell) = cell_param_alias(r) {
                        return cell;
                    }
                    return lower_expr_simple(r, instructions, env, counter, tensors, fn_names, host_literals, strings);
                }
                if let Some((base, idx)) = field_slot(expr, strings) {
                    let block = lower_expr_simple(base, instructions, env, counter, tensors, fn_names, host_literals, strings);
                    *counter += 1;
                    let index = format!("t{counter}");
                    instructions.push(IrInst::ConstInt { dest: index.clone(), value: idx as i64 });
                    *counter += 1;
                    let slot = format!("t{counter}");
                    instructions.push(IrInst::Call {
                        dest: Some(slot.clone()),
                        func: "sal_struct_slot".into(),
                        args: vec![block, index],
                    });
                    return slot;
                }
            }
            // `&*r` / `&mut *r` of a `Copy` struct is the same pointer, not a copy (below).
            if let (UnOp::Ref | UnOp::RefMut, Expr::Unary { op: UnOp::Deref, expr: r, .. }) = (op, expr.as_ref()) {
                if strings.expr_type(r).is_some_and(|t| copy_value_struct(&t, strings).is_some()) {
                    return lower_expr_simple(r, instructions, env, counter, tensors, fn_names, host_literals, strings);
                }
            }
            let inner = lower_expr_simple(expr, instructions, env, counter, tensors, fn_names, host_literals, strings);
            if matches!(op, UnOp::Deref) && is_cell_handle(expr, strings) {
                return cell_get(&inner, counter, instructions);
            }
            // `&r` lends what `r` points at (SPEC «Memoria»).
            let inner = if matches!(op, UnOp::RefMut) { inner } else { read_operand(expr, inner, counter, instructions) };
            // `*r` of a `Copy` struct copies it (SPEC «Memoria»): its fields read into a new value,
            // which lives in slots. The referent's block stays its owner's.
            if matches!(op, UnOp::Deref) {
                if let Some((sn, n)) = strings.expr_type(expr).and_then(|t| copy_value_struct(&t, strings)) {
                    return copy_struct_fields(&inner, &sn, n, counter, instructions);
                }
            }
            if matches!(op, UnOp::Ref | UnOp::RefMut | UnOp::Deref) {
                // A reference to a heap value, including a tensor, is the same pointer.
                return inner;
            }
            *counter += 1;
            let dest = format!("t{counter}");
            if let Some(info) = tensor_info_for_ssa(&inner, env, tensors)
                .or_else(|| strings.expr_type(expr).and_then(tensor_info_from_type))
            {
                let len = tensor_len_operand(&info, &inner, dim_params, instructions, counter);
                let place = tensor_place_name(&info, env);
                let op_s = match op {
                    UnOp::Neg => "neg",
                    UnOp::Not => "not",
                    UnOp::Ref | UnOp::RefMut | UnOp::Deref => unreachable!("ref is not a tensor op"),
                };
                instructions.push(IrInst::TensorUnary {
                    dest: dest.clone(),
                    op: op_s.into(),
                    elem: info.elem,
                    place,
                    input: inner,
                    len,
                });
                let out_info = if op_s == "not" {
                    TensorInfo {
                        elem: TensorElem::I8,
                        dims: info.dims.clone(),
                        place: info.place.clone(),
                        concrete: info.concrete.clone(),
                    }
                } else {
                    info.clone()
                };
                tensors.insert(dest.clone(), out_info);
                return dest;
            }
            let op_s = match op {
                UnOp::Neg => "neg",
                UnOp::Not => "not",
                UnOp::Ref | UnOp::RefMut | UnOp::Deref => unreachable!("handled above"),
            };
            let op_s = if matches!(op, UnOp::Neg) && strings.expr_is_float(expr) {
                "fneg"
            } else {
                op_s
            };
            instructions.push(IrInst::Binary {
                dest: dest.clone(),
                op: op_s.into(),
                left: inner,
                right: "0".into(),
            });
            dest
        }
        // `:nombre` (subplan 19): the address of the symbol's global, an `i64` like an `Int`.
        Expr::Call { func, args, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")
                && matches!(args.as_slice(), [Expr::String { .. }]) =>
        {
            let Expr::String { value, .. } = &args[0] else { unreachable!() };
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstSymbol {
                dest: dest.clone(),
                name: value.clone(),
            });
            dest
        }
        Expr::Call {
            func,
            type_args,
            args,
            span,
            ..
        } => {
            if let Some((_protocol, _method, slot)) = strings.protocol_call(*span) {
                if let Expr::Field { base, .. } = func.as_ref() {
                    *counter += 1;
                    let dest = format!("t{counter}");
                    let receiver = lower_expr_simple(
                        base,
                        instructions,
                        env,
                        counter,
                        tensors,
                        fn_names,
                        host_literals,
                        strings,
                    );
                    let mut arg_names = Vec::new();
                    for a in args {
                        let n = lower_expr_simple(
                            a,
                            instructions,
                            env,
                            counter,
                            tensors,
                            fn_names,
                            host_literals,
                            strings,
                        );
                        arg_names.push(n);
                    }
                    instructions.push(IrInst::AnyCall {
                        dest: Some(dest.clone()),
                        receiver,
                        slot,
                        args: arg_names,
                    });
                    return dest;
                }
            }
            let fname = match func.as_ref() {
                Expr::Ident { name, .. } => name.clone(),
                _ => "unknown".into(),
            };
            if is_owned_array_op(&fname) {
                let reserve = fname == ARRAY_STRING_RESERVE;
                let len_at = if reserve { 0 } else { 1 };
                let Expr::Int { value: n, .. } = &args[len_at] else {
                    unreachable!("validated static owned Array capacity")
                };
                let mut operands = Vec::with_capacity(args.len());
                for (i, a) in args.iter().enumerate() {
                    if i == len_at {
                        operands.push(n.to_string());
                    } else {
                        operands.push(lower_expr(a, instructions, env, counter, regions,
                            tensors, dim_params, fn_names, host_literals, strings));
                    }
                }
                *counter += 1;
                let dest = format!("t{counter}");
                let returns_value = reserve || matches!(fname.as_str(), ARRAY_STRING_APPEND | ARRAY_STRING_TAKE | ARRAY_STRING_AT | ARRAY_STRING_AT_MUT);
                instructions.push(IrInst::Call { dest: returns_value.then(|| dest.clone()),
                    func: fname, args: operands });
                if !returns_value {
                    instructions.push(IrInst::ConstInt { dest: dest.clone(), value: 0 });
                }
                return dest;
            }
            if fname == crate::local_arrays::MIXED_INIT {
                let Expr::Int { value: n, .. } = &args[0] else { unreachable!("static aggregate size") };
                let mut values = Vec::new();
                for pair in args[1..].chunks_exact(2) {
                    // Scalar tags are compile-time metadata; the scalar
                    // ABI already transports Float as its unmodified bits.
                    values.push(lower_expr(&pair[1], instructions, env, counter, regions,
                        tensors, dim_params, fn_names, host_literals, strings));
                }
                *counter += 1;
                let dest = format!("t{counter}");
                let (_, inst) = FixedIntArrayLocal::init(dest.clone(), *n as u64, values, i64::MAX as u64)
                    .expect("validated local aggregate layout");
                instructions.push(inst);
                return dest;
            }
            if fname == crate::local_arrays::AXIS {
                let Expr::Int { value: n, .. } = &args[1] else { unreachable!("static axis length") };
                let index = lower_expr(&args[0], instructions, env, counter, regions,
                    tensors, dim_params, fn_names, host_literals, strings);
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::Call { dest: Some(dest.clone()), func: ARRAY_I64_AXIS.into(),
                    args: vec![index, n.to_string()] });
                return dest;
            }
            if let Some((op, _elem)) = crate::local_arrays::decode_op(&fname) {
                let len_at = match op {
                    crate::local_arrays::INIT => 0,
                    crate::local_arrays::GET => 1,
                    _ => 2,
                };
                let Expr::Int { value: n, .. } = &args[len_at] else {
                    unreachable!("validated static Array length")
                };
                let len = *n as u64;
                let mut values = Vec::new();
                // Source replacement order: RHS, storage identity, index.
                // The backend instruction reorders already evaluated operands.
                for (i, a) in args.iter().enumerate() {
                    if i == len_at { continue; }
                    values.push(lower_expr(a, instructions, env, counter, regions,
                        tensors, dim_params, fn_names, host_literals, strings));
                }
                *counter += 1;
                let dest = format!("t{counter}");
                match op {
                    crate::local_arrays::INIT => {
                        let (_, inst) = FixedIntArrayLocal::init(dest.clone(), len, values, i64::MAX as u64)
                            .expect("validated local Array layout");
                        instructions.push(inst);
                    }
                    crate::local_arrays::GET => {
                        let a = FixedIntArrayLocal { storage: values[0].clone(), len };
                        instructions.push(a.read(dest.clone(), values[1].clone()));
                    }
                    _ => {
                        let a = FixedIntArrayLocal { storage: values[1].clone(), len };
                        instructions.push(a.replace(values[2].clone(), values[0].clone()));
                        instructions.push(IrInst::ConstInt { dest: dest.clone(), value: 0 });
                    }
                }
                return dest;
            }
            // SPEC «Hilos»: `thread_spawn(f(a…))` does not run the call here. The arguments are
            // evaluated as for `f(a…)` and go with `f` to `sal_thread_spawn`, which runs `f` on a
            // new thread and keeps its result in a `List[R]` that owns it until `join`.
            if fname == "thread_spawn" {
                if let Some(Expr::Call { func: inner_f, args: inner_args, span: ispan, .. }) = args.first() {
                    if let Expr::Ident { name: target, .. } = inner_f.as_ref() {
                        let r_ty = strings.types.get(&(ispan.start, ispan.end)).cloned().unwrap_or(Type::Named {
                            name: "Int".into(),
                            args: vec![],
                            span: *span,
                        });
                        let list_call = Expr::Call {
                            func: Box::new(Expr::Ident { name: "list_new_owned".into(), span: *span }),
                            type_args: vec![TypeArg::Type(r_ty)],
                            args: vec![],
                            span: *span,
                        };
                        let list = lower_expr_simple(
                            &list_call,
                            instructions,
                            env,
                            counter,
                            tensors,
                            fn_names,
                            host_literals,
                            strings,
                        );
                        let mut call_args = vec![list, target.clone()];
                        *counter += 1;
                        let argc = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: argc.clone(), value: inner_args.len() as i64 });
                        call_args.push(argc);
                        for a in inner_args {
                            let n = lower_expr_simple(
                                a,
                                instructions,
                                env,
                                counter,
                                tensors,
                                fn_names,
                                host_literals,
                                strings,
                            );
                            call_args.push(n);
                        }
                        if inner_args.len() < 8 {
                            *counter += 1;
                            let zero = format!("t{counter}");
                            instructions.push(IrInst::ConstInt { dest: zero.clone(), value: 0 });
                            while call_args.len() < 11 {
                                call_args.push(zero.clone());
                            }
                        }
                        *counter += 1;
                        let dest = format!("t{counter}");
                        instructions.push(IrInst::Call {
                            dest: Some(dest.clone()),
                            func: "sal_thread_spawn".into(),
                            args: call_args,
                        });
                        return dest;
                    }
                }
            }
            // `Channel.new[T]()`: the queue is a `List[T]` that owns what is still in it.
            if fname == "chan_new" {
                let list_call = Expr::Call {
                    func: Box::new(Expr::Ident { name: "list_new_owned".into(), span: *span }),
                    type_args: type_args.clone(),
                    args: vec![],
                    span: *span,
                };
                let list = lower_expr_simple(
                    &list_call,
                    instructions,
                    env,
                    counter,
                    tensors,
                    fn_names,
                    host_literals,
                    strings,
                );
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::Call { dest: Some(dest.clone()), func: "sal_chan_new".into(), args: vec![list] });
                return dest;
            }
            // `Mutex.new(v)`: a T without a block of its own goes in a cell (what a `&mut T`
            // points at); any other T in a one-element `List[T]` whose glue releases it.
            if fname == "mutex_new" {
                if let Some(v) = args.first() {
                    let vsp = v.span();
                    let vt = strings.types.get(&(vsp.start, vsp.end)).cloned();
                    let val = lower_expr_simple(v, instructions, env, counter, tensors, fn_names, host_literals, strings);
                    *counter += 1;
                    let dest = format!("t{counter}");
                    let cell = vt.as_ref().is_none_or(|t| crate::scalarize::is_cell_type(t, &strings.structs));
                    let owned = vt.as_ref().is_some_and(|t| crate::scalarize::cell_needs_drop(t, &strings.structs));
                    if cell && !owned {
                        instructions.push(IrInst::Call {
                            dest: Some(dest.clone()),
                            func: "sal_mutex_new_cell".into(),
                            args: vec![val],
                        });
                        return dest;
                    }
                    let inner_list = matches!(&vt, Some(Type::Named { name, args, .. }) if name == "List" && !args.is_empty());
                    let list_call = Expr::Call {
                        func: Box::new(Expr::Ident { name: "list_new_owned".into(), span: *span }),
                        type_args: vec![TypeArg::Type(vt.unwrap())],
                        args: vec![],
                        span: *span,
                    };
                    let list = lower_expr_simple(&list_call, instructions, env, counter, tensors, fn_names, host_literals, strings);
                    if inner_list {
                        // The guarded `List` is the holder's element: `sal_mutex_free` releases it.
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_list_set_drop".into(),
                            args: vec![list.clone(), "sal_list_free_elem".into()],
                        });
                    }
                    *counter += 1;
                    instructions.push(IrInst::Call {
                        dest: Some(format!("t{counter}")),
                        func: "sal_list_push".into(),
                        args: vec![list.clone(), val],
                    });
                    let ctor = if cell { "sal_mutex_new_slot" } else { "sal_mutex_new" };
                    instructions.push(IrInst::Call { dest: Some(dest.clone()), func: ctor.into(), args: vec![list] });
                    return dest;
                }
            }
            let mut arg_names = Vec::new();
            let is_ctor = strings.structs.contains_key(&fname);
            for (i, a) in args.iter().enumerate() {
                let owned_list = if is_ctor { crate::drops::own_inline_string_list(a) } else { None };
                let mut n = lower_expr_simple(
                    owned_list.as_ref().unwrap_or(a),
                    instructions,
                    env,
                    counter,
                    tensors,
                    fn_names,
                    host_literals,
                    strings,
                );
                if is_ctor
                    && strings.structs.get(&fname).and_then(|s| s.fields.get(i))
                        .is_some_and(|f| matches!(&f.ty, Type::Ref { mutable: false, .. }))
                    && is_cell_handle(a, strings)
                {
                    n = cell_get(&n, counter, instructions);
                }
                arg_names.push(n);
            }
            // A builtin reads its operands: `r.len()`, `print(r)`. A function says it in its signature.
            if !is_ctor
                && fname != "list_get"
                && !strings.fn_sigs.contains_key(&fname)
                && !strings.lambdas.contains_key(&fname)
                && !env.contains_key(&fname)
            {
                for (a, n) in args.iter().zip(arg_names.iter_mut()) {
                    *n = read_operand(a, std::mem::take(n), counter, instructions);
                }
            }
            export_keep_args(&fname, args, &mut arg_names, instructions, counter, strings);
            if let Some((param, lbody)) = strings.lambdas.get(&fname).cloned() {
                if let Some(a) = arg_names.first() {
                    let mut lenv = env.clone();
                    lenv.insert(param, a.clone());
                    return lower_expr_simple(
                        &lbody,
                        instructions,
                        &mut lenv,
                        counter,
                        tensors,
                        fn_names,
                        host_literals,
                        strings,
                    );
                }
            }
            if fname == "map" && arg_names.len() == 2 {
                // Elementwise lambda: bind the parameter to the tensor and lower the
                // body with the tensor operators.
                if let Expr::Lambda { params, body, .. } = &args[1] {
                    if let (Some(p), true) = (
                        params.first(),
                        tensor_info_for_ssa(&arg_names[0], env, tensors).is_some(),
                    ) {
                        let mut lenv = env.clone();
                        lenv.insert(p.clone(), arg_names[0].clone());
                        return lower_expr_simple(
                            body,
                            instructions,
                            &mut lenv,
                            counter,
                            tensors,
                            fn_names,
                            host_literals,
                            strings,
                        );
                    }
                }
            }
            if fname == "matmul" && arg_names.len() >= 2 {
                let lhs = arg_names[0].clone();
                let rhs = arg_names[1].clone();
                let (m, k, n) = emit_matmul_dim_args(
                    &lhs,
                    &rhs,
                    env,
                    tensors,
                    dim_params,
                    instructions,
                    counter,
                );
                *counter += 1;
                let dest = format!("t{counter}");
                let mm_func = matmul_runtime_name(tensors, &lhs);
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: mm_func,
                    args: vec![lhs.clone(), rhs.clone(), m, k, n],
                });
                if let (Some(li), Some(ri)) = (
                    tensor_info_for_ssa(&lhs, env, tensors),
                    tensor_info_for_ssa(&rhs, env, tensors),
                ) {
                    if let Some(out) = matmul_out_info(&li, &ri) {
                        tensors.insert(dest.clone(), out);
                    }
                }
                return dest;
            }
            if fname == "qmatmul" && arg_names.len() == 4 {
                let a = arg_names[0].clone();
                let w = arg_names[1].clone();
                let scale = arg_names[2].clone();
                let group = arg_names[3].clone();
                let (m, k, n) = emit_matmul_dim_args(
                    &a,
                    &w,
                    env,
                    tensors,
                    dim_params,
                    instructions,
                    counter,
                );
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_qmatmul_f32".into(),
                    args: vec![a, w, scale, group, m, k, n],
                });
                return dest;
            }
            *counter += 1;
            let dest = format!("t{counter}");
            if fname == "load" {
                if let Some(Expr::String { value, .. }) = args.first() {
                    instructions.push(IrInst::Call {
                        dest: Some(dest.clone()),
                        func: "sal_load".into(),
                        args: vec![format!("\"{value}\""), "cpu".into()],
                    });
                    return dest;
                }
            }
            if fname == "list_new" || fname == "list_new_owned" {
                // The element descriptor travels as a string constant (see `list_desc`).
                let enum_elements = type_args.first()
                    .and_then(|arg| match arg {
                        TypeArg::Type(ty) => enum_layout_name_in_map(ty, &strings.enums),
                        TypeArg::Dim(_) => None,
                    })
                    .is_some();
                *counter += 1;
                let desc = format!("t{counter}");
                instructions.push(IrInst::ConstString {
                    dest: desc.clone(),
                    value: list_desc(type_args, &strings.structs, &strings.enums, fname == "list_new_owned" || enum_elements),
                });
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_list_new_desc".into(),
                    args: vec![desc],
                });
                // A list of structs that have glue owns them: its block holds their `drop.<S>`
                // (SPEC «Liberación de locales»), so releasing the list releases each element.
                if let Some(TypeArg::Type(elem_ty)) = type_args.first() {
                    let (name, args) = match elem_ty {
                        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } =>
                            (name.as_str(), args.as_slice()),
                        _ => ("", &[][..]),
                    };
                    if name == "List" && !args.is_empty() && fname == "list_new" {
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_list_set_drop".into(),
                            args: vec![dest.clone(), "sal_list_free_elem".into()],
                        });
                    }
                    let tensor = matches!(elem_ty, Type::Tensor { .. });
                    if fname == "list_new" && (tensor || (name == "Dict" && args.len() == 2) || (name == "Bytes" && args.is_empty())) {
                        let (drop, clone) = if tensor {
                            ("sal_tensor_drop_glue", "sal_tensor_clone_val")
                        } else if name == "Dict" {
                            ("sal_dict_drop_glue", "sal_dict_clone_glue")
                        } else {
                            ("sal_bytes_drop_glue", "sal_bytes_clone_glue")
                        };
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_list_set_drop".into(),
                            args: vec![dest.clone(), drop.into()],
                        });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_list_set_clone".into(),
                            args: vec![dest.clone(), clone.into()],
                        });
                    }
                    if !matches!(elem_ty, Type::Ref { .. }) {
                        if let Some(struct_name) = strings.struct_name_for_type(elem_ty) {
                            if (fname == "list_new" || fname == "list_new_owned")
                            && struct_glue_has(&struct_name, strings)
                        {
                            instructions.push(IrInst::Call {
                                dest: None,
                                func: "sal_list_set_drop".into(),
                                args: vec![dest.clone(), struct_elem_glue_name(&struct_name, strings)],
                            });
                            if struct_clone_glue(&struct_name, strings) {
                                instructions.push(IrInst::Call {
                                    dest: None,
                                    func: "sal_list_set_clone".into(),
                                    args: vec![dest.clone(), format!("clone.{struct_name}")],
                                });
                            }
                            }
                        }
                    }
                }
                return dest;
            }
            if fname == "dict_new" {
                let kinds = dict_kinds(type_args, &strings.structs, &strings.enums);
                let mut call_args = Vec::new();
                for k in kinds {
                    *counter += 1;
                    let kd = format!("t{counter}");
                    instructions.push(IrInst::ConstInt {
                        dest: kd.clone(),
                        value: k,
                    });
                    call_args.push(kd);
                }
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: format!("sal_{fname}"),
                    args: call_args,
                });
                // A value struct that holds a `Drop` has no descriptor: the dict releases each
                // value with its glue, on `put` over a key and when it goes (subplan 20, D8).
                // A container value is the dict's: it releases it, `d.get(k)` copies it and
                // `d.clone()` copies every value with the same glue (SPEC «Memoria»).
                if let Some(TypeArg::Type(value_ty)) = type_args.get(1) {
                    let (name, args) = match value_ty {
                        Type::Named { name, args, .. } | Type::Qualified { name, args, .. } =>
                            (name.as_str(), args.as_slice()),
                        _ => ("", &[][..]),
                    };
                    let container = match name {
                        "List" if !args.is_empty() => Some(("sal_list_drop_glue", "sal_list_clone_glue")),
                        "Dict" if args.len() == 2 => Some(("sal_dict_drop_glue", "sal_dict_clone_glue")),
                        "Bytes" if args.is_empty() => Some(("sal_bytes_drop_glue", "sal_bytes_clone_glue")),
                        _ => None,
                    };
                    if let Some((drop, clone)) = container {
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_dict_set_drop".into(),
                            args: vec![dest.clone(), drop.into()],
                        });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_dict_set_clone".into(),
                            args: vec![dest.clone(), clone.into()],
                        });
                    } else if !matches!(value_ty, Type::Ref { .. }) {
                        if let Some(struct_name) = strings.struct_name_for_type(value_ty) {
                            if struct_holds_drop(&struct_name, strings) {
                            instructions.push(IrInst::Call {
                                dest: None,
                                func: "sal_dict_set_drop".into(),
                                args: vec![dest.clone(), struct_elem_glue_name(&struct_name, strings)],
                            });
                            if struct_clone_glue(&struct_name, strings) {
                                instructions.push(IrInst::Call {
                                    dest: None,
                                    func: "sal_dict_set_clone".into(),
                                    args: vec![dest.clone(), format!("clone.{struct_name}")],
                                });
                                }
                            }
                        }
                    }
                }
                return dest;
            }
            if fname == "clone_copy" && arg_names.len() == 1 {
                return arg_names.into_iter().next().unwrap_or(dest);
            }
            // The mutable borrow selects the element ABI. The list primitive
            // itself takes the list handle even through a transparent wrapper.
            if fname == "list_get" && arg_names.len() == 2 && is_cell_handle(&args[0], strings) {
                arg_names[0] = cell_get(&arg_names[0], counter, instructions);
            }
            // `xs.get_mut(i)` of a cell type: the `&mut T` is the element's own word.
            if fname == "list_get" && arg_names.len() == 2 && is_list_slot_call(e, strings) {
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_list_slot".into(),
                    args: arg_names,
                });
                return dest;
            }
            // Immutable Option payload borrows preserve the payload's native reference ABI.
            if fname == "list_option_get_ref" && arg_names.len() == 2 {
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_list_option_get_ref".into(),
                    args: arg_names,
                });
                return dest;
            }
            // Mutable Option payloads use a slot for cell/enum values, but the object handle
            // itself for non-transparent structs (matching the language's reference ABI).
            if fname == "list_option_get_mut" && arg_names.len() == 2 {
                let slot_ref = matches!(
                    strings.types.get(&(span.start, span.end)),
                    Some(Type::Ref { mutable: true, inner, .. })
                        if crate::scalarize::is_cell_type(inner, &strings.structs)
                            || matches!(inner.as_ref(), Type::Named { name, .. } if strings.enums.contains_key(name))
                );
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: if slot_ref { "sal_list_option_get_mut" } else { "sal_list_option_get_ref" }.into(),
                    args: arg_names,
                });
                return dest;
            }
            if fname == "struct_clone" && arg_names.len() == 1 {
                // A struct with a `List`/`Dict` field has no descriptor: its glue copies it.
                // The receiver may be a borrow (`xs.get(i).clone()`): the type is its referent.
                fn peel(t: &Type) -> &Type {
                    match t {
                        Type::Ref { inner, .. } => peel(inner),
                        other => other,
                    }
                }
                let recv_ty = strings.expr_type(&args[0]);
                // The copy of a `Copy` struct is its fields read into a new value, with no box of
                // its own (SPEC «Memoria»): it lives in slots like any other struct value.
                if let Some((sn, n)) = recv_ty.as_ref().and_then(|t| copy_value_struct(t, strings)) {
                    let fields = extract_fields(&arg_names[0], &sn, n, counter, instructions);
                    instructions.push(IrInst::Aggregate { dest: dest.clone(), struct_name: sn, fields });
                    return dest;
                }
                let by_glue = recv_ty.as_ref().and_then(|t| match peel(t) {
                    Type::Named { name, .. } | Type::Qualified { name, .. } => {
                        struct_clone_glue(name, strings).then(|| name.clone())
                    }
                    _ => None,
                });
                if let Some(sn) = by_glue {
                    instructions.push(IrInst::Call {
                        dest: Some(dest.clone()),
                        func: format!("clone.{sn}"),
                        args: vec![arg_names[0].clone()],
                    });
                    return dest;
                }
                let desc = recv_ty
                    .as_ref()
                    .and_then(|t| match peel(t) {
                        Type::Named { name, .. } | Type::Qualified { name, .. } => {
                            struct_desc(name, &strings.structs, &strings.enums)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| "i".into());
                *counter += 1;
                let ds = format!("t{counter}");
                instructions.push(IrInst::ConstString {
                    dest: ds.clone(),
                    value: desc,
                });
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_desc_copy".into(),
                    args: vec![ds, arg_names[0].clone()],
                });
                return dest;
            }
            if let Some(sdef) = strings.structs.get(&fname) {
                if sdef.type_params.is_empty() && arg_names.len() == sdef.fields.len() {
                    // `Holder(r)` with `r` a cell parameter: the field keeps the address, and
                    // naming `r` reads the value.
                    let mut arg_names = arg_names;
                    for (i, field) in sdef.fields.iter().enumerate() {
                        if let (Type::Ref { mutable: true, .. }, Some(cell)) = (&field.ty, cell_param_alias(&args[i])) {
                            arg_names[i] = cell;
                        }
                    }
                    if is_transparent_struct(sdef) {
                        // The value is the field, with the shape the field declares: a
                        // `[1, 3]` in a `Tensor[F32, ?]` has one axis from here on.
                        if let (Some(info), Some(value)) = (tensor_info_from_type(&sdef.fields[0].ty), arg_names.first()) {
                            if tensors.get(value).is_some_and(|t| t.dims.len() != info.dims.len()) {
                                tensors.insert(value.clone(), info);
                            }
                        }
                        return arg_names.into_iter().next().unwrap_or(dest);
                    }
                    instructions.push(IrInst::Aggregate {
                        dest: dest.clone(),
                        struct_name: fname,
                        fields: arg_names,
                    });
                    return dest;
                }
            }
            if let Some((edef, vdef)) = find_variant_in_enums(&fname, &strings.enums) {
                let vidx = enum_variant_index(edef, &vdef.name).unwrap_or(0) as u32;
                let mut arg_names = arg_names;
                for (i, a) in args.iter().enumerate().take(28) {
                    // A `Copy` struct named by value (a local, a pattern's binder) is copied into the
                    // payload, as Rust copies it: the enum owns its own box, and the name keeps its
                    // own (released at its scope's end, or with the box it was bound from).
                    let a = crate::drops::moved_operand(a);
                    let Expr::Ident { name: an, .. } = a else { continue };
                    // A local `elaborate_drops` releases (behind its flag), or the box of a copy
                    // (`x.clone()`) the local owns, is moved here.
                    let fname = SCOPE_CTX.with(|c| c.borrow().as_ref().map(|x| x.f.name.clone())).unwrap_or_default();
                    if crate::drops::released_locals(&fname).contains(an) {
                        continue;
                    }
                    let copies = SCOPE_CTX.with(|c| c.borrow().as_ref().map(|x| owned_copy_locals(&x.f.body)));
                    if copies.is_some_and(|c| c.contains(an)) {
                        continue;
                    }
                    let Some(field) = payload_field_type(a, edef, vdef.fields.get(i), strings) else { continue };
                    if enum_struct_flat_fields(&field, strings).is_none() {
                        continue;
                    }
                    let Type::Named { name: sn, .. } = &field else { continue };
                    // A `Copy` struct in slots: the payload is its fields read into a new value.
                    if let Some((sn, n)) = copy_value_struct(&field, strings) {
                        arg_names[i] = copy_struct_fields(&arg_names[i], &sn, n, counter, instructions);
                        continue;
                    }
                    let Some(desc) = struct_desc(sn, &strings.structs, &strings.enums) else { continue };
                    *counter += 1;
                    let ds = format!("t{counter}");
                    instructions.push(IrInst::ConstString { dest: ds.clone(), value: desc });
                    *counter += 1;
                    let copy = format!("t{counter}");
                    instructions.push(IrInst::Call {
                        dest: Some(copy.clone()),
                        func: "sal_desc_copy".into(),
                        args: vec![ds, arg_names[i].clone()],
                    });
                    arg_names[i] = copy;
                }
                instructions.push(IrInst::EnumMake {
                    dest: dest.clone(),
                    enum_name: edef.name.clone(),
                    variant_index: vidx,
                    payload: arg_names.clone(),
                    owned: enum_owned_mask(args, edef, vdef, strings),
                });
                for (i, a) in args.iter().enumerate().take(28) {
                    let Some(field) = payload_field_type(a, edef, vdef.fields.get(i), strings) else { continue };
                    let field = &field;
                    if matches!(field, Type::Named { name, args, .. } if name == "Dict" && args.len() == 2) {
                        // A `Dict` payload is the box's to release and to copy (`VDict(d)`).
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_glue".into(),
                            args: vec![dest.clone(), index, "sal_dict_drop_glue".into(), "sal_dict_clone_glue".into()],
                        });
                    } else if matches!(field, Type::Named { name, args, .. } if name == "Bytes" && args.is_empty()) {
                        // A `Bytes` payload is the box's to release and to copy (`Raw(b)`).
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_glue".into(),
                            args: vec![dest.clone(), index, "sal_bytes_drop_glue".into(), "sal_bytes_clone_glue".into()],
                        });
                    } else if matches!(field, Type::Tensor { .. }) {
                        // A tensor payload is the box's too.
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_glue".into(),
                            args: vec![dest.clone(), index, "sal_tensor_drop_glue".into(), "sal_tensor_clone_val".into()],
                        });
                    } else if matches!(field, Type::Named { name, .. } if name == "any") {
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_glue".into(),
                            args: vec![dest.clone(), index, "sal_any_drop_glue".into(), "sal_any_clone_glue".into()],
                        });
                    } else if let Some(name) = enum_struct_glue_type(field, strings) {
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_glue".into(),
                            args: vec![dest.clone(), index, format!("drop.{name}"), format!("clone.{name}")],
                        });
                    } else if let Some(words) = enum_struct_flat_fields(field, strings) {
                        *counter += 1;
                        let index = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: index.clone(), value: i as i64 });
                        *counter += 1;
                        let nfields = format!("t{counter}");
                        instructions.push(IrInst::ConstInt { dest: nfields.clone(), value: words as i64 });
                        instructions.push(IrInst::Call {
                            dest: None,
                            func: "sal_enum_set_struct_flat".into(),
                            args: vec![dest.clone(), index, nfields],
                        });
                    }
                }
                return dest;
            }
            if fname == "where" && arg_names.len() == 2 {
                let frame = strings.expr_type(e).and_then(|ty| strings.struct_name_for_type(ty));
                let def = frame.and_then(|n| strings.structs.get(&n).cloned());
                let mask = tensor_info_for_ssa(&arg_names[1], env, tensors).or_else(|| match strings.expr_type(&args[1])? {
                    Type::Ref { inner, .. } => tensor_info_from_type(inner),
                    ty => tensor_info_from_type(ty),
                });
                if let (Some(def), Some(info)) = (def, mask) {
                    let len = tensor_len_operand(&info, &arg_names[1], dim_params, instructions, counter);
                    return lower_where(&def, &arg_names, len, dest, counter, instructions);
                }
            }
            if fname == "reshape" && arg_names.len() >= 2 {
                let src = arg_names[0].clone();
                let info = tensor_info_for_ssa(&src, env, tensors)
                    .or_else(|| strings.expr_type(&args[0]).and_then(|t| tensor_info_from_type(&t)));
                if let Some(mut info) = info {
                    let mut new_dims = Vec::new();
                    let mut concrete = Vec::new();
                    for a in &args[1..] {
                        if let Expr::Int { value: v, .. } = a {
                            new_dims.push(Dim::Static(*v as u64));
                            concrete.push(Some(*v as u64));
                        }
                    }
                    if !new_dims.is_empty() {
                        info.dims = new_dims;
                        info.concrete = concrete;
                    }
                    tensors.insert(dest.clone(), info);
                }
                instructions.push(IrInst::TensorRebind {
                    dest: dest.clone(),
                    src: src.clone(),
                });
                return dest;
            }
            // The shape of an operand that is a call comes from its type.
            let operand_info = |tensors: &HashMap<String, TensorInfo>| {
                tensor_info_for_ssa(&arg_names[0], env, tensors)
                    .or_else(|| args.first().and_then(|a| strings.expr_type(a)).and_then(|t| tensor_info_from_type(&t)))
            };
            if fname == "transpose" && !arg_names.is_empty() {
                let src = arg_names[0].clone();
                if let Some(mut info) = operand_info(tensors) {
                    let n = info.dims.len();
                    let axes = tensor_axes(&info);
                    if n >= 2 {
                        info.dims.swap(n - 1, n - 2);
                        info.concrete.swap(n - 1, n - 2);
                    }
                    let elem = info.elem;
                    tensors.insert(dest.clone(), info);
                    // An F32 tensor is really transposed (new buffer): a matrix of known shape by its
                    // rows and columns, any other by its axes.
                    if elem == TensorElem::F32 && n == 2 && axes.iter().all(|d| *d >= 0) {
                        let rows = push_const_dim(axes[0] as u64, instructions, counter);
                        let cols = push_const_dim(axes[1] as u64, instructions, counter);
                        instructions.push(IrInst::Call {
                            dest: Some(dest.clone()),
                            func: "sal_transpose_f32".into(),
                            args: vec![src, rows, cols],
                        });
                        return dest;
                    }
                    if elem == TensorElem::F32 && n >= 2 {
                        let mut call = vec![src];
                        call.extend(axes.iter().map(i64::to_string));
                        instructions.push(IrInst::Call {
                            dest: Some(dest.clone()),
                            func: "sal_transpose_dims_f32".into(),
                            args: call,
                        });
                        return dest;
                    }
                }
                instructions.push(IrInst::TensorRebind {
                    dest: dest.clone(),
                    src: src.clone(),
                });
                return dest;
            }
            if (fname == "softmax" || fname == "reduce") && !arg_names.is_empty() {
                if let Some(mut info) = operand_info(tensors) {
                    let axes = tensor_axes(&info);
                    let axis = match args.get(1) {
                        Some(Expr::Int { value, .. }) => Some(*value as usize),
                        _ => None,
                    };
                    if fname == "reduce" {
                        match axis {
                            Some(i) if i < info.dims.len() => {
                                info.dims.remove(i);
                                info.concrete.remove(i);
                            }
                            _ => info.dims.clear(),
                        }
                        if info.dims.is_empty() {
                            info.dims = vec![Dim::Static(1)];
                            info.concrete = vec![Some(1)];
                        }
                    }
                    tensors.insert(dest.clone(), info);
                    if let Some(i) = axis {
                        let mut call = vec![arg_names[0].clone(), i.to_string()];
                        call.extend(axes.iter().map(i64::to_string));
                        instructions.push(IrInst::Call {
                            dest: Some(dest.clone()),
                            func: if fname == "softmax" { "sal_softmax_axis_f32" } else { "sal_reduce" }.into(),
                            args: call,
                        });
                        return dest;
                    }
                }
            }
            // The index along the axis; the other axes have length 1, which the runtime checks in a `?`.
            if let ("argmax", [_, Expr::Int { value, .. }]) = (fname.as_str(), args.as_slice()) {
                let info = operand_info(tensors).expect("the operand of `argmax` is a tensor");
                let mut call = vec![arg_names[0].clone(), value.to_string()];
                call.extend(tensor_axes(&info).iter().map(i64::to_string));
                instructions.push(IrInst::Call { dest: Some(dest.clone()), func: "sal_argmax".into(), args: call });
                return dest;
            }
            if fname == "attention" && arg_names.len() == 4 {
                let q = arg_names[0].clone();
                let k = arg_names[1].clone();
                let v = arg_names[2].clone();
                let causal = arg_names[3].clone();
                let q_info = tensor_info_for_ssa(&q, env, tensors);
                let k_info = tensor_info_for_ssa(&k, env, tensors);
                let (seq, heads, head_dim) = attention_shape_q(q_info.as_ref(), &q);
                let kv_heads = attention_shape_kv(k_info.as_ref(), &k);
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_attention_f32".into(),
                    args: vec![
                        q,
                        k,
                        v,
                        seq,
                        heads,
                        kv_heads,
                        head_dim,
                        causal,
                    ],
                });
                if let Some(info) = tensor_info_for_ssa(&arg_names[0], env, tensors) {
                    tensors.insert(dest.clone(), info);
                }
                return dest;
            }
            if fname == "tensor_append" && arg_names.len() == 2 {
                let cache = arg_names[0].clone();
                let row = arg_names[1].clone();
                let row_elems_total = tensors
                    .get(&row)
                    .and_then(|r| dims_elems(r).ok())
                    .unwrap_or(1);
                let rows_add = tensors
                    .get(&row)
                    .and_then(|r| match r.dims.first() {
                        Some(Dim::Static(n)) => Some(*n),
                        _ => Some(1),
                    })
                    .unwrap_or(1);
                let row_stride = if rows_add > 0 {
                    row_elems_total / rows_add
                } else {
                    row_elems_total
                };
                let dim_key = format!("{cache}_d0");
                let seq_ssa = if let Some(s) = env.get(&dim_key) {
                    s.clone()
                } else {
                    let s = push_const_dim(0, instructions, counter);
                    env.insert(dim_key.clone(), s.clone());
                    s
                };
                if rows_add > 1 {
                    instructions.push(IrInst::Call {
                        dest: None,
                        func: "sal_tensor_write_rows_f32".into(),
                        args: vec![
                            cache.clone(),
                            seq_ssa.clone(),
                            row,
                            rows_add.to_string(),
                            row_stride.to_string(),
                        ],
                    });
                } else {
                    instructions.push(IrInst::Call {
                        dest: None,
                        func: "sal_tensor_write_row_f32".into(),
                        args: vec![
                            cache.clone(),
                            seq_ssa.clone(),
                            row,
                            row_stride.to_string(),
                        ],
                    });
                }
                *counter += 1;
                let new_seq = format!("t{counter}");
                let rows_add_ssa = push_const_dim(rows_add, instructions, counter);
                instructions.push(IrInst::Binary {
                    dest: new_seq.clone(),
                    op: "add".into(),
                    left: seq_ssa.clone(),
                    right: rows_add_ssa,
                });
                env.insert(format!("{dest}_d0"), new_seq.clone());
                if let Some(c) = tensors.get(&cache).cloned() {
                    tensors.insert(dest.clone(), c);
                }
                env.insert(format!("{cache}_d0"), new_seq);
                env.insert(dest.clone(), cache.clone());
                return dest;
            }
            if fname == "rope" && arg_names.len() == 2 {
                let input = arg_names[0].clone();
                let pos = arg_names[1].clone();
                let info = tensor_info_for_ssa(&input, env, tensors);
                let (seq, dim) = rope_seq_dim_ssa(
                    info.as_ref(),
                    &input,
                    dim_params,
                    instructions,
                    counter,
                );
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_rope".into(),
                    args: vec![input.clone(), seq, dim, pos],
                });
                if let Some(i) = info {
                    tensors.insert(dest.clone(), i);
                }
                return dest;
            }
            if fname == "silu" && !arg_names.is_empty() {
                let input = arg_names[0].clone();
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: "sal_silu".into(),
                    args: vec![input.clone()],
                });
                if let Some(i) = tensor_info_for_ssa(&input, env, tensors) {
                    tensors.insert(dest.clone(), i);
                }
                return dest;
            }
            let mut func_name = runtime_call_name(&fname, fn_names);
            // `print` of an integer: the backend only sees an SSA name and, unless it is a
            // constant, took it for a string pointer (`print(x)`, `print(-1)`, `print(f())`
            // segfaulted in `sal_print_str`). The type is known here, so pick the runtime
            // entry now.
            if func_name == "sal_print" && args.len() == 1 && print_arg_is_int(&args[0], strings) {
                func_name = "sal_print_i64".into();
            }
            let cells = cell_call_args(&fname, args, env);
            let places = place_call_args(&fname, args, env, strings);
            let mut arg_names = arg_names;
            if let Some(sig) = strings.fn_sigs.get(&fname) {
                for (i, arg) in args.iter().enumerate() {
                    if sig.cell.get(i).copied().unwrap_or(false) {
                        // Method resolution passes a bare receiver. A local
                        // already kept in a cell must pass that cell, not its load.
                        if let Expr::Ident { name, .. } = arg {
                            if let Some(cell) = cell_local(name) {
                                arg_names[i] = cell;
                            }
                        }
                    } else if sig.shared_ref.get(i).copied().unwrap_or(false) && is_cell_handle(arg, strings) {
                        arg_names[i] = cell_get(&arg_names[i], counter, instructions);
                    }
                }
            }
            // (ssa passed, place, whether the ssa is a cell)
            let mut place_names: Vec<(String, Expr, bool)> = Vec::new();
            for (i, place, cell) in places {
                if cell {
                    *counter += 1;
                    let c = format!("t{counter}");
                    instructions.push(IrInst::Call {
                        dest: Some(c.clone()),
                        func: "sal_cell_new".into(),
                        args: vec![arg_names[i].clone()],
                    });
                    arg_names[i] = c;
                }
                place_names.push((arg_names[i].clone(), place, cell));
            }
            for (i, _) in &cells {
                *counter += 1;
                let c = format!("t{counter}");
                instructions.push(IrInst::Call {
                    dest: Some(c.clone()),
                    func: "sal_cell_new".into(),
                    args: vec![arg_names[*i].clone()],
                });
                arg_names[*i] = c;
            }
            let cell_names: Vec<(String, String)> =
                cells.iter().map(|(i, x)| (arg_names[*i].clone(), x.clone())).collect();
            instructions.push(IrInst::Call {
                dest: Some(dest.clone()),
                func: func_name,
                args: arg_names,
            });
            // The callee may have rebound `*x`: read it back and release the cell.
            for (c, x) in cell_names {
                *counter += 1;
                let v = format!("t{counter}");
                instructions.push(IrInst::Call {
                    dest: Some(v.clone()),
                    func: "sal_cell_get".into(),
                    args: vec![c.clone()],
                });
                instructions.push(IrInst::Call {
                    dest: None,
                    func: "sal_cell_free".into(),
                    args: vec![c],
                });
                cell_write_back(&x, &v, instructions);
                env.insert(x, v);
            }
            // `&mut a.b`: the field takes the value back (not an overwrite: the callee already
            // released whatever it replaced).
            for (c, place, cell) in place_names {
                let v = if cell {
                    *counter += 1;
                    let v = format!("t{counter}");
                    instructions.push(IrInst::Call {
                        dest: Some(v.clone()),
                        func: "sal_cell_get".into(),
                        args: vec![c.clone()],
                    });
                    instructions.push(IrInst::Call {
                        dest: None,
                        func: "sal_cell_free".into(),
                        args: vec![c],
                    });
                    v
                } else {
                    c
                };
                store_field_path(&place, &v, false, instructions, env, counter, strings);
            }
            if fn_names.contains_key(&fname) {
                if let Some(ret_ty) = strings.fn_tensor_rets.get(&fname) {
                    register_ssa_tensor(ret_ty, &dest, tensors);
                }
            }
            dest
        }
        Expr::Lambda { body, .. } => {
            let _ = body;
            *counter += 1;
            format!("t{counter}")
        }
        Expr::On {
            place,
            kernel_index,
            body,
            ..
        } => {
            if let Some(ki) = kernel_index {
                let place_s = place_str(place);
                let bounds = kernel_bounds(ki, tensors, env);
                *counter += 1;
                let dest = format!("t{counter}");
                let mut kenv = env.clone();
                for n in &ki.names {
                    kenv.insert(n.clone(), format!("__{n}"));
                }
                let mut body_insts = Vec::new();
                let mut kstrings = strings.clone();
                for st in &body.stmts {
                    lower_stmt(
                        st,
                        &mut body_insts,
                        &mut kenv,
                        counter,
                        regions,
                        tensors,
                        dim_params,
                        fn_names,
                        host_literals,
                        &mut kstrings,
                    );
                }
                let tail = if let Some(t) = &body.tail {
                    lower_expr(
                        t,
                        &mut body_insts,
                        &mut kenv,
                        counter,
                        regions,
                        tensors,
                        dim_params,
                        fn_names,
                        host_literals,
                        &mut kstrings,
                    )
                } else {
                    let z = format!("t{}", *counter + 1);
                    *counter += 1;
                    body_insts.push(IrInst::ConstInt {
                        dest: z.clone(),
                        value: 0,
                    });
                    z
                };
                instructions.push(IrInst::KernelGrid {
                    place: place_s,
                    index_names: ki.names.clone(),
                    bounds,
                    body: body_insts,
                    tail,
                    dest: dest.clone(),
                });
                return dest;
            }
            let place_s = place_str(place);
            let mut ops = Vec::new();
            if let Some(t) = &body.tail {
                collect_fused_ops(t, &mut ops, env, tensors);
            }
            let has_epilogue = ops
                .iter()
                .any(|o| matches!(o, FusedOp::MapEpilogue { .. }));
            let has_column = ops
                .iter()
                .any(|o| matches!(o, FusedOp::ColumnBin { .. }));
            let fused = has_epilogue
                || has_column
                || ops.len() > 1
                || ops.iter().any(|o| matches!(o, FusedOp::Matmul { .. }));
            let (peak_bytes, peak_symbolic) = estimate_peak_for_region(&ops, tensors, &place_s);
            regions.push(FusedRegion {
                place: place_s.clone(),
                ops: ops.clone(),
                peak_bytes,
                peak_symbolic,
                fused,
                matmuls: vec![],
            });
            let region = regions.len() - 1;
            let first = instructions.len();

            if let Some(FusedOp::Matmul { lhs, rhs, .. }) = ops
                .iter()
                .find(|o| matches!(o, FusedOp::Matmul { .. }))
                .filter(|_| body.stmts.is_empty() && body.tail.as_deref().is_some_and(is_fused_matmul))
            {
                let (m, k, n) = emit_matmul_dim_args(
                    lhs,
                    rhs,
                    env,
                    tensors,
                    dim_params,
                    instructions,
                    counter,
                );
                *counter += 1;
                let dest = format!("t{counter}");
                let mm_func = matmul_runtime_name(tensors, &lhs);
                instructions.push(IrInst::Call {
                    dest: Some(dest.clone()),
                    func: mm_func,
                    args: vec![lhs.clone(), rhs.clone(), m, k, n],
                });
                regions[region].matmuls.push(dest.clone());
                // The region's value is a tensor, as `matmul` outside `on`: `c - k` after
                // `c = on cpu …` is a tensor op.
                let out_info = match (
                    tensor_info_for_ssa(lhs, env, tensors),
                    tensor_info_for_ssa(rhs, env, tensors),
                ) {
                    (Some(li), Some(ri)) => matmul_out_info(&li, &ri),
                    _ => None,
                };
                if let Some(info) = &out_info {
                    tensors.insert(dest.clone(), info.clone());
                }
                if has_epilogue {
                    *counter += 1;
                    let out = format!("t{counter}");
                    instructions.push(IrInst::Call {
                        dest: Some(out.clone()),
                        func: "sal_relu".into(),
                        args: vec![dest],
                    });
                    if let Some(info) = out_info {
                        tensors.insert(out.clone(), info);
                    }
                    return out;
                }
                return dest;
            }

            let mut on_strings = strings.clone();
            for st in &body.stmts {
                lower_stmt(
                    st,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    &mut on_strings,
                );
            }
            let value = if let Some(t) = &body.tail {
                lower_expr(
                    t,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    &mut on_strings,
                )
            } else {
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::ConstInt {
                    dest: dest.clone(),
                    value: 0,
                });
                dest
            };
            for inst in &instructions[first..] {
                if let IrInst::Call { dest: Some(d), func, .. } = inst {
                    if func.starts_with("sal_matmul") {
                        regions[region].matmuls.push(d.clone());
                    }
                }
            }
            value
        }
        Expr::To { place, expr, .. } => {
            let src = lower_expr_simple(expr, instructions, env, counter, tensors, fn_names, host_literals, strings);
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::PlaceCopy {
                dest: dest.clone(),
                from: src.clone(),
                to_place: place_str(place),
            });
            // Drop records the source binding name (corpus / stage1 IR); LLVM frees via `from` ptrs.
            instructions.push(IrInst::Drop {
                name: expr_name(expr),
            });
            // `to place` puts the tensor on that place, whatever place its source had (an
            // `on p` result of a call keeps the name `p` until here).
            if let Some(mut info) = tensors.get(&src).cloned() {
                info.place = place.clone();
                tensors.insert(dest.clone(), info);
            }
            dest
        }
        Expr::If {
            cond,
            then_block,
            elsifs,
            else_block,
            ..
        } => {
            let else_block = else_block_for_elsifs(else_block.clone(), elsifs);
            let c = if matches!(cond.as_ref(), Expr::Block(_)) {
                // The temporaries of an `elsif` condition: a scope of their own.
                lower_arm_body(cond, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings)
            } else {
                lower_expr_simple(cond, instructions, env, counter, tensors, fn_names, host_literals, strings)
            };
            let mut then_body = Vec::new();
            let mut else_body = Vec::new();
            let mut then_env = env.clone();
            let mut else_env = env.clone();
            let mut then_strings = strings.clone();
            let mut else_strings = strings.clone();
            let mut then_diverged = false;
            let outer: HashSet<String> = env.keys().cloned().collect();
            OPEN_BRANCHES.with(|b| b.borrow_mut().push(((*then_block).clone(), outer.clone())));
            for st in &then_block.stmts {
                if lower_stmt(
                    st,
                    &mut then_body,
                    &mut then_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    &mut then_strings,
                ) {
                    then_diverged = true;
                    break;
                }
            }
            let then_val = if then_diverged {
                *counter += 1;
                format!("t{counter}")
            } else if let Some(t) = &then_block.tail {
                lower_expr(
                    t,
                    &mut then_body,
                    &mut then_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    &mut then_strings,
                )
            } else {
                *counter += 1;
                let d = format!("t{counter}");
                then_body.push(IrInst::ConstInt {
                    dest: d.clone(),
                    value: 0,
                });
                d
            };
            OPEN_BRANCHES.with(|b| b.borrow_mut().pop());
            if !then_diverged {
                block_struct_drops(&then_block, &mut then_body, &then_env, counter, &then_strings, &outer);
            }
            let else_scope = else_block.clone();
            if let Some(eb) = &else_block {
                OPEN_BRANCHES.with(|b| b.borrow_mut().push((eb.clone(), outer.clone())));
            }
            let mut else_diverged = false;
            let else_val = if let Some(else_block) = else_block {
                for st in &else_block.stmts {
                    if lower_stmt(
                        st,
                        &mut else_body,
                        &mut else_env,
                        counter,
                        regions,
                        tensors,
                        dim_params,
                        fn_names,
                        host_literals,
                        &mut else_strings,
                    ) {
                        else_diverged = true;
                        break;
                    }
                }
                if else_diverged {
                    *counter += 1;
                    format!("t{counter}")
                } else if let Some(t) = &else_block.tail {
                    lower_expr(
                        t,
                        &mut else_body,
                        &mut else_env,
                        counter,
                        regions,
                        tensors,
                        dim_params,
                        fn_names,
                        host_literals,
                        &mut else_strings,
                    )
                } else {
                    *counter += 1;
                    let d = format!("t{counter}");
                    else_body.push(IrInst::ConstInt {
                        dest: d.clone(),
                        value: 0,
                    });
                    d
                }
            } else {
                *counter += 1;
                let d = format!("t{counter}");
                else_body.push(IrInst::ConstInt {
                    dest: d.clone(),
                    value: 0,
                });
                d
            };
            if else_scope.is_some() {
                OPEN_BRANCHES.with(|b| b.borrow_mut().pop());
            }
            if let Some(eb) = &else_scope {
                if !else_diverged {
                    block_struct_drops(eb, &mut else_body, &else_env, counter, &else_strings, &outer);
                }
            }
            *counter += 1;
            let dest = format!("t{counter}");
            let parent_env = env.clone();
            let carried = merge_if_carries(&parent_env, &then_env, &else_env, counter, env, tensors);
            instructions.push(IrInst::If {
                cond: c,
                then_body,
                else_body,
                then_val,
                else_val,
                dest: dest.clone(),
                carried,
            });
            dest
        }
        Expr::Try { expr: inner, on_err, span } => {
            let v = lower_expr_simple(inner, instructions, env, counter, tensors, fn_names, host_literals, strings);
            // Failing variant (`Err` / `None`) of the operand's enum.
            let fail_tag = match strings.expr_type(inner) {
                Some(crate::ast::Type::Named { name, .. }) => strings.enums.get(name).and_then(|ed| {
                    ed.variants
                        .iter()
                        .find(|x| x.name == "Err" || x.name == "None")
                        .map(|x| enum_variant_tag(ed, x))
                }),
                _ => None,
            };
            let Some(tag) = fail_tag else { return v };
            *counter += 1;
            let low = format!("t{counter}");
            instructions.push(IrInst::EnumTag { dest: low.clone(), value: v.clone() });
            *counter += 1;
            let tagc = format!("t{counter}");
            instructions.push(IrInst::ConstInt { dest: tagc.clone(), value: tag });
            *counter += 1;
            let cond = format!("t{counter}");
            instructions.push(IrInst::Binary { dest: cond.clone(), op: "eq".into(), left: low, right: tagc });
            // The failing path releases what a `return` here would (the drops pass gave the list).
            let mut then_body = Vec::new();
            let mut err_env = env.clone();
            for st in on_err {
                lower_stmt(st, &mut then_body, &mut err_env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
            }
            let ret = Stmt::Return { value: None, span: *span };
            return_struct_drops(true, &ret, &mut then_body, &err_env, counter, strings);
            then_body.push(IrInst::Return { value: v.clone() });
            *counter += 1;
            let join = format!("t{counter}");
            instructions.push(IrInst::If {
                cond,
                then_body,
                else_body: Vec::new(),
                then_val: v.clone(),
                else_val: v.clone(),
                dest: join,
                carried: Vec::new(),
            });
            *counter += 1;
            let payload = format!("t{counter}");
            instructions.push(IrInst::EnumField { dest: payload.clone(), value: v.clone(), index: 0 });
            // A call's box is a temporary: the payload moves out and the shell is released. So is
            // that of a local the `try` moves.
            let moved_local = |name: &str, at: Span| {
                SCOPE_CTX.with(|c| c.borrow().as_ref().is_some_and(|ctx| {
                    crate::borrowck::published_moves(&ctx.f.name).iter()
                        .any(|m| m.place == name && (m.start, m.end) == (at.start, at.end))
                }))
            };
            if matches!(inner.as_ref(), Expr::Call { .. })
                || matches!(inner.as_ref(), Expr::Ident { name, span } if moved_local(name, *span))
            {
                instructions.push(IrInst::Call {
                    dest: None,
                    func: "sal_enum_free_shell".into(),
                    args: vec![v],
                });
            }
            payload
        }
        Expr::Field { base, field, .. } => {
            let mut base_ssa = lower_expr_simple(
                base,
                instructions,
                env,
                counter,
                tensors,
                fn_names,
                host_literals,
                strings,
            );
            if let Some(name) = struct_name_of_base(base, strings) {
                if let Some(sdef) = strings.structs.get(&name) {
                    if is_cell_handle(base, strings) {
                        base_ssa = cell_get(&base_ssa, counter, instructions);
                    }
                    if is_transparent_struct(sdef) {
                        return base_ssa;
                    }
                    if let Some(idx) = struct_field_index(sdef, field) {
                        *counter += 1;
                        let dest = format!("t{counter}");
                        instructions.push(IrInst::Extract {
                            dest: dest.clone(),
                            base: base_ssa,
                            struct_name: name,
                            field_index: idx as u32,
                        });
                        return dest;
                    }
                }
            }
            base_ssa
        }
        Expr::Match { scrutinee, arms, .. } => {
            let scrut = lower_expr_simple(
                scrutinee,
                instructions,
                env,
                counter,
                tensors,
                fn_names,
                host_literals,
                strings,
            );
            let scrut_ty = strings.expr_type(scrutinee).cloned();
            lower_match_chain(
                scrut,
                scrut_ty,
                arms,
                instructions,
                env,
                counter,
                regions,
                tensors,
                dim_params,
                fn_names,
                host_literals,
                strings,
            )
        }
        Expr::Block(b) => {
            let mut diverged = false;
            for st in &b.stmts {
                if lower_stmt(
                    st,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                ) {
                    diverged = true;
                    break;
                }
            }
            if diverged {
                *counter += 1;
                format!("t{counter}")
            } else if let Some(t) = &b.tail {
                lower_expr(
                    t,
                    instructions,
                    env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                )
            } else {
                *counter += 1;
                let d = format!("t{counter}");
                instructions.push(IrInst::ConstInt {
                    dest: d.clone(),
                    value: 0,
                });
                d
            }
        }
    }
}

/// Fields of a variant constructor that the new box owns: fresh strings, moved
/// `String` locals, and enum, list, `Dict`, `Bytes` or supported struct values moved
/// into fields of those types.
///
/// An `Ident` whose field type is `String` is treated as moved ownership: without
/// the kinds bit, `sal_enum_copy` shares the pointer and any later free of an
/// alias leaves a dangling name in the box (stage1 SEGV in `strdup` / `str_slice`
/// on `XCall` names). An enum field owns its value regardless of how it was
/// produced; reference fields stay at kind 0.
/// The type a payload argument moves into: the declared field type, or, for a field whose type
/// is a parameter of the enum (`Ok(T)`), the type of the local passed there (`Ok(out)` with
/// `out: List[Value]`), so the box owns it like a field declared with that type (SPEC «Memoria»).
fn payload_field_type(a: &Expr, edef: &crate::ast::EnumDef, declared: Option<&Type>, strings: &StringEnv) -> Option<Type> {
    let declared = declared?;
    let a = crate::drops::moved_operand(a);
    let generic = matches!(declared, Type::Named { name, args, .. } if args.is_empty() && edef.type_params.contains(name));
    if !generic {
        return Some(declared.clone());
    }
    // The payload's own type fills `T`: a local (`Some(p)`), an owned field moved out of its
    // struct (`Some(w.k)`), a struct constructor (`Err(P(1, 2))`,
    // a new box the enum owns), a payload taken out of another enum (`Err(e) => Err(e)`, whose
    // box moves to the new one), or a value of a struct that holds a `Drop`, whose box must run
    // it (subplan 20), or a `Copy` struct in slots (`Some(f())`, `Ok(*q)`), which reaches the
    // payload as a new box of its fields. Other values keep the declared `T` (the selfhost
    // lowers them alike).
    let span = a.span();
    match strings.types.get(&(span.start, span.end)) {
        Some(t @ Type::Named { name, .. })
            if matches!(a, Expr::Ident { .. })
                || struct_holds_drop(name, strings)
                || is_struct_ctor(a, strings)
                || is_enum_take(a)
                || is_owned_field(a, t)
                || copy_value_struct(t, strings).is_some() =>
        {
            Some(t.clone())
        }
        Some(t @ Type::Tensor { .. }) => Some(t.clone()),
        _ => Some(declared.clone()),
    }
}

/// `enum_take(t, i)`: the payload a `match` arm took out of `t` (`take_moved_binder`).
fn is_enum_take(a: &Expr) -> bool {
    matches!(a, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "enum_take"))
}

/// `Some(w.k)`: a `String` or container field moves out of its struct into the payload.
fn is_owned_field(a: &Expr, t: &Type) -> bool {
    matches!(a, Expr::Field { .. })
        && matches!(t, Type::Named { name, .. } if matches!(name.as_str(), "String" | "List" | "Dict" | "Bytes"))
}

/// `P(..)` of a non-generic struct: the payload is a new box of that struct.
fn is_struct_ctor(a: &Expr, strings: &StringEnv) -> bool {
    matches!(a, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. }
        if strings.structs.get(name).is_some_and(|sd| sd.type_params.is_empty())))
}

fn enum_owned_mask(
    args: &[Expr],
    edef: &crate::ast::EnumDef,
    vdef: &crate::ast::EnumVariant,
    strings: &StringEnv,
) -> u64 {
    let mut mask = 0u64;
    for (i, a) in args.iter().enumerate().take(28) {
        let a = crate::drops::moved_operand(a);
        let field_owned = payload_field_type(a, edef, vdef.fields.get(i), strings);
        let field_ty = field_owned.as_ref();
        let is_string_field = matches!(
            field_ty,
            Some(crate::ast::Type::Named { name, args: ta, .. })
                if name == "String" && ta.is_empty()
        );
        let kind = if matches!(field_ty, Some(crate::ast::Type::Tensor { .. }))
            || matches!(field_ty, Some(crate::ast::Type::Named { name, .. }) if name == "List" || name == "Dict" || name == "any" || name == "Bytes")
            || field_ty.is_some_and(|ty| enum_struct_glue_type(ty, strings).is_some())
            || field_ty.is_some_and(|ty| enum_struct_flat_fields(ty, strings).is_some())
        {
            3
        } else if crate::drops::is_fresh_value(a) {
            1
        } else if is_string_field && matches!(a, Expr::Ident { .. } | Expr::Field { .. }) {
            1
        } else if matches!(field_ty, Some(crate::ast::Type::Named { name, .. }) if strings.enums.contains_key(name)) {
            2
        } else if let Expr::Call { func, args: inner, .. } = a {
            match func.as_ref() {
                Expr::Ident { name, .. }
                    if !inner.is_empty() && find_variant_in_enums(name, &strings.enums).is_some() =>
                {
                    2
                }
                _ => 0,
            }
        } else {
            0
        };
        mask |= kind << (2 * i);
    }
    mask
}

/// A boxed struct that frees nothing (scalar fields only): the enum box still owns it
/// (`sal_enum_set_struct_flat` with its field count), as `Some(P)` owns its `P` in Rust.
fn enum_struct_flat_fields(ty: &Type, strings: &StringEnv) -> Option<usize> {
    if matches!(ty, Type::Ref { .. }) { return None; }
    let name = strings.struct_name_for_type(ty)?;
    if !struct_is_boxed(&name, strings) || struct_glue_has(&name, strings) {
        return None;
    }
    strings.structs.get(&name).map(|sd| sd.fields.len())
}

fn enum_struct_glue_type(ty: &Type, strings: &StringEnv) -> Option<String> {
    if matches!(ty, Type::Ref { .. }) { return None; }
    let name = strings.struct_name_for_type(ty)?;
    let drop = struct_glue_has(&name, strings);
    if (struct_is_boxed(&name, strings) || drop) && struct_enum_glue(&name, strings) {
        Some(name)
    } else {
        None
    }
}

fn find_variant_in_enums<'a>(
    variant: &str,
    enums: &'a HashMap<String, crate::ast::EnumDef>,
) -> Option<(&'a crate::ast::EnumDef, &'a crate::ast::EnumVariant)> {
    for edef in enums.values() {
        if let Some(v) = edef.variants.iter().find(|v| v.name == variant) {
            return Some((edef, v));
        }
    }
    None
}

fn skip_ref_expr(e: &Expr) -> &Expr {
    match e {
        Expr::Unary { op: UnOp::Ref | UnOp::RefMut | UnOp::Deref, expr, .. } => skip_ref_expr(expr),
        other => other,
    }
}

/// One step `base.field` of an assignment target: the struct of `base`, whether it is a
/// transparent newtype (the field is the value itself), the field index and the field type.
struct FieldStep {
    struct_name: String,
    transparent: bool,
    index: usize,
    ty: Type,
}

/// `a.b.c = v` (two or more fields; `a.b = v` keeps its own lowering in `lower_stmt`): the
/// value is computed first, then [`store_field_path`] writes it. Returns false (nothing
/// emitted) when the target is not such a chain or a level is not a known struct.
#[allow(clippy::too_many_arguments)]
fn lower_nested_field_assign(
    target: &Expr,
    value: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> bool {
    let Expr::Field { base, .. } = target else { return false };
    if !matches!(base.as_ref(), Expr::Field { .. }) || field_path_steps(target, env, strings).is_none() {
        return false;
    }
    let new_val = lower_expr(
        value,
        instructions,
        env,
        counter,
        regions,
        tensors,
        dim_params,
        fn_names,
        host_literals,
        strings,
    );
    store_field_path(target, &new_val, true, instructions, env, counter, strings)
}

/// `f(..).a.….k = v` where the root of the chain is not a local but a call that lends a struct
/// block: a fn declared `-> &mut T` / `-> &T`, or `list_get` (`xs.get_mut(i)`, whose element
/// shares the list's box). As in Rust, the value is computed first, then the place: the call
/// runs once, its block takes the value in place (`sal_struct_set`, releasing the old field),
/// and nothing is rebound. Returns false for any other target (a local root, a transparent
/// level, a struct the lowering does not know).
fn lower_borrowed_field_assign(
    target: &Expr,
    value: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> bool {
    let mut chain: Vec<(&Expr, &String)> = Vec::new();
    let mut root = target;
    while let Expr::Field { base, field, .. } = root {
        chain.push((base.as_ref(), field));
        root = base.as_ref();
    }
    if chain.is_empty() || !lends_struct_block(root, strings) {
        return false;
    }
    chain.reverse();
    let mut steps = Vec::new();
    for (base, field) in &chain {
        let Some(sn) = struct_name_of_base(base, strings) else { return false };
        let Some(sdef) = strings.structs.get(&sn) else { return false };
        let Some(index) = struct_field_index(sdef, field) else { return false };
        if is_transparent_struct(sdef) {
            return false;
        }
        steps.push(FieldStep { struct_name: sn.clone(), transparent: false, index, ty: sdef.fields[index].ty.clone() });
    }
    let new_val = lower_expr(value, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
    let mut cur = lower_expr(root, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
    // A mutable slot-producing call returns a cell handle, not the struct block itself.
    if is_cell_handle(root, strings) {
        *counter += 1;
        let d = format!("t{counter}");
        instructions.push(IrInst::Call { dest: Some(d.clone()), func: "sal_cell_get".into(), args: vec![cur] });
        cur = d;
    }
    // Down to the innermost container: every level is the same block or one it points to.
    let (leaf, outer) = steps.split_last().expect("one or more fields");
    for st in outer {
        *counter += 1;
        let d = format!("t{counter}");
        instructions.push(IrInst::Extract {
            dest: d.clone(),
            base: cur,
            struct_name: st.struct_name.clone(),
            field_index: st.index as u32,
        });
        cur = d;
    }
    *counter += 1;
    let old = format!("t{counter}");
    instructions.push(IrInst::Extract {
        dest: old.clone(),
        base: cur.clone(),
        struct_name: leaf.struct_name.clone(),
        field_index: leaf.index as u32,
    });
    emit_owned_value_drop(&old, &leaf.ty, strings, counter, instructions);
    emit_flat_block_drop(&old, &leaf.ty, false, strings, instructions);
    *counter += 1;
    let idx_ssa = format!("t{counter}");
    instructions.push(IrInst::ConstInt { dest: idx_ssa.clone(), value: leaf.index as i64 });
    instructions.push(IrInst::Call { dest: None, func: "sal_struct_set".into(), args: vec![cur, idx_ssa, new_val] });
    true
}

/// A call whose result is a struct block the caller does not own: a fn that returns a
/// reference, or a list element (`list_get`).
fn lends_struct_block(e: &Expr, strings: &StringEnv) -> bool {
    let Expr::Call { func, .. } = e else { return false };
    let Expr::Ident { name, .. } = func.as_ref() else { return false };
    matches!(name.as_str(), "list_get" | "list_get_mut" | "list_option_get_ref" | "list_option_get_mut") || strings.fn_ref_rets.contains(name)
}

/// The root local and the steps of a field chain `root.f1.….fk` whose every level is a known
/// struct.
fn field_path_steps(
    target: &Expr,
    env: &HashMap<String, String>,
    strings: &StringEnv,
) -> Option<(String, Vec<FieldStep>)> {
    let mut chain: Vec<(&Expr, &String)> = Vec::new();
    let mut e = target;
    while let Expr::Field { base, field, .. } = e {
        chain.push((base.as_ref(), field));
        e = base.as_ref();
    }
    let Expr::Ident { name: root, .. } = e else { return None };
    if chain.is_empty() || !env.contains_key(root) {
        return None;
    }
    chain.reverse();
    let mut steps = Vec::new();
    for (base, field) in &chain {
        let sn = struct_name_of_base(base, strings)?;
        let sdef = strings.structs.get(&sn)?;
        let index = struct_field_index(sdef, field)?;
        steps.push(FieldStep {
            struct_name: sn.clone(),
            transparent: is_transparent_struct(sdef),
            index,
            ty: sdef.fields[index].ty.clone(),
        });
    }
    Some((root.clone(), steps))
}

/// Write `new_val` into the place `root.f1.….fk`. With `drop_old`, the old leaf is released
/// first (an overwrite). Each level is written back innermost first: in place
/// (`sal_struct_set`) once the container is a block (a box or `&mut` root, or the referent of
/// a reference field), otherwise by rebuilding it, up to the root local, which a cell
/// parameter writes through. A transparent level is the value of its only field.
fn store_field_path(
    target: &Expr,
    new_val: &str,
    drop_old: bool,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    strings: &mut StringEnv,
) -> bool {
    let Some((root, steps)) = field_path_steps(target, env, strings) else { return false };
    let root_ssa = env.get(&root).cloned().unwrap_or_else(|| "0".into());
    let root_box = written_in_place(&root, strings);
    // Down: `vals[i]` is the i-th container; `inplace[i]`, whether it is a block.
    let mut vals = vec![root_ssa];
    let mut inplace = vec![root_box];
    for (i, st) in steps.iter().enumerate() {
        let next = if st.transparent {
            vals[i].clone()
        } else {
            *counter += 1;
            let d = format!("t{counter}");
            instructions.push(IrInst::Extract {
                dest: d.clone(),
                base: vals[i].clone(),
                struct_name: st.struct_name.clone(),
                field_index: st.index as u32,
            });
            d
        };
        vals.push(next);
        inplace.push(inplace[i] || matches!(st.ty, Type::Ref { .. }));
    }
    if drop_old {
        let leaf = steps.last().expect("one or more fields");
        emit_owned_value_drop(&vals[steps.len()], &leaf.ty, strings, counter, instructions);
        emit_flat_block_drop(&vals[steps.len()], &leaf.ty, leaf.transparent, strings, instructions);
    }
    // Up: write the new value into each container, innermost first.
    let mut cur = new_val.to_string();
    for (i, st) in steps.iter().enumerate().rev() {
        if st.transparent {
            continue;
        }
        if inplace[i] {
            *counter += 1;
            let idx_ssa = format!("t{counter}");
            instructions.push(IrInst::ConstInt { dest: idx_ssa.clone(), value: st.index as i64 });
            instructions.push(IrInst::Call {
                dest: None,
                func: "sal_struct_set".into(),
                args: vec![vals[i].clone(), idx_ssa, cur],
            });
            return true;
        }
        let n = strings.structs.get(&st.struct_name).map_or(0, |d| d.fields.len());
        let mut fields = Vec::with_capacity(n);
        for j in 0..n {
            if j == st.index {
                fields.push(cur.clone());
            } else {
                *counter += 1;
                let d = format!("t{counter}");
                instructions.push(IrInst::Extract {
                    dest: d.clone(),
                    base: vals[i].clone(),
                    struct_name: st.struct_name.clone(),
                    field_index: j as u32,
                });
                fields.push(d);
            }
        }
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::Aggregate {
            dest: dest.clone(),
            struct_name: st.struct_name.clone(),
            fields,
        });
        cur = dest;
    }
    cell_write_back(&root, &cur, instructions);
    env.insert(root, cur);
    true
}

/// The root of a field chain that a write into the chain rebinds: a cell parameter, or a local
/// that is not a block (a box or `&mut` root is written in place and keeps its name).
fn rebound_field_root<'a>(e: &'a Expr, strings: &StringEnv) -> Option<&'a str> {
    let root = field_root_ident(e)?;
    let cell = CELL_PARAMS.with(|c| c.borrow().contains(root));
    (cell || !written_in_place(root, strings)).then_some(root)
}

/// Whether a field store into local `name` writes its block: a borrowed one (`BOX_PLACE`,
/// `MUT_REF_PLACE`), or that of a struct that is moved and never lives in slots. A new block with
/// the field replaced would leave the old one with no owner.
fn written_in_place(name: &str, strings: &StringEnv) -> bool {
    BOX_PLACE.with(|b| b.borrow().contains(name))
        || MUT_REF_PLACE.with(|m| m.borrow().contains(name))
        || strings.struct_types.get(name).is_some_and(|sn| owned_block_struct(sn, strings))
}

/// A struct of two or more fields that `scalarize` keeps in its block (`agg_struct`) and whose
/// names own it: it is moved (it owns heap), or each use by value copies it (`block_copy`).
fn owned_block_struct(sn: &str, strings: &StringEnv) -> bool {
    let named = Type::Named { name: sn.to_string(), args: vec![], span: Default::default() };
    strings.structs.get(sn).is_some_and(|sd| !is_transparent_struct(sd))
        && crate::scalarize::agg_struct(&named, &strings.structs).is_none()
        && (struct_glue_has(sn, strings) || crate::block_copy::is_copy_block(sn, &strings.structs))
}

/// The local at the root of a field chain `root.f1.….fk`.
fn field_root_ident(e: &Expr) -> Option<&str> {
    match e {
        Expr::Field { base, .. } => field_root_ident(base),
        Expr::Ident { name, .. } => Some(name),
        _ => None,
    }
}

/// Whether `print`'s argument is an integer (`Int`, `Bool`, `I8`), so it must go to
/// `sal_print_i64` rather than `sal_print_str`.
fn print_arg_is_int(arg: &Expr, strings: &StringEnv) -> bool {
    if matches!(arg, Expr::Int { .. }) {
        return true;
    }
    match strings.expr_type(arg).map(peel_ref_ty) {
        Some(Type::Named { name, args, .. }) => args.is_empty() && matches!(name.as_str(), "Int" | "Bool" | "I8"),
        _ => false,
    }
}

/// A `Copy` struct (SPEC «Memoria») that `scalarize` keeps in slots, with its field count: its
/// copy is a read of its fields (`x.clone()`), not a box.
pub(crate) fn copy_value_struct(ty: &Type, strings: &StringEnv) -> Option<(String, usize)> {
    let Type::Named { name, args, .. } = peel_ref_ty(ty) else { return None };
    if !args.is_empty() {
        return None;
    }
    let named = Type::Named { name: name.clone(), args: vec![], span: Default::default() };
    if crate::scalarize::agg_struct(&named, &strings.structs).as_deref() != Some(name.as_str())
        || !crate::ownership::is_copy_type_ext(&named, &strings.structs)
    {
        return None;
    }
    Some((name.clone(), strings.structs.get(name)?.fields.len()))
}

/// The fields of the struct value `src` of `sn`, one `Extract` each.
fn extract_fields(src: &str, sn: &str, n: usize, counter: &mut u32, instructions: &mut Vec<IrInst>) -> Vec<String> {
    (0..n)
        .map(|i| {
            *counter += 1;
            let f = format!("t{counter}");
            instructions.push(IrInst::Extract {
                dest: f.clone(),
                base: src.to_string(),
                struct_name: sn.to_string(),
                field_index: i as u32,
            });
            f
        })
        .collect()
}

/// A new value of `sn` with the fields of `src` (the copy of a `Copy` struct).
fn copy_struct_fields(src: &str, sn: &str, n: usize, counter: &mut u32, instructions: &mut Vec<IrInst>) -> String {
    let fields = extract_fields(src, sn, n, counter, instructions);
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::Aggregate { dest: dest.clone(), struct_name: sn.to_string(), fields });
    dest
}

fn peel_ref_ty(ty: &Type) -> &Type {
    match ty {
        Type::Ref { inner, .. } => peel_ref_ty(inner),
        other => other,
    }
}

fn struct_name_of_base(base: &Expr, strings: &StringEnv) -> Option<String> {
    if let Some(ty) = strings.expr_type(base) {
        if let Some(sn) = strings.struct_name_for_type(ty) {
            return Some(sn);
        }
    }
    match base {
        Expr::Ident { name, .. } => strings.struct_types.get(name).cloned(),
        // `o.i.a`: the struct type of `o.i` is the declared type of field `i`.
        Expr::Field { base: inner, field, .. } => {
            let outer = struct_name_of_base(inner, strings)?;
            let sdef = strings.structs.get(&outer)?;
            let f = sdef.fields.iter().find(|f| &f.name == field)?;
            // A reference field (`pool: &'a mut Pool`) reads the struct it points at.
            strings.struct_name_for_type(&f.ty)
        }
        Expr::Call { func, args, .. } => match func.as_ref() {
            Expr::Ident { name, .. } if strings.structs.contains_key(name) => Some(name.clone()),
            // `list_get(xs, i).f`: the element type of `xs`. (A field shares its base's span,
            // so the call's own recorded type is shadowed by the field's.)
            Expr::Ident { name, .. } if matches!(name.as_str(), "list_get" | "list_get_mut" | "list_option_get_ref" | "list_option_get_mut" | "list_pop") => {
                match args.first().map(skip_ref_expr).and_then(|a| strings.expr_type(a)).map(peel_ref_ty) {
                    Some(crate::ast::Type::Named { name: l, args: targs, .. }) if l == "List" => {
                        targs.first().and_then(|ty| strings.struct_name_for_type(ty))
                    }
                    _ => None,
                }
            }
            Expr::Ident { name, .. } => strings.fn_struct_rets.get(name).cloned(),
            _ => None,
        },
        Expr::Unary { op: UnOp::Ref | UnOp::RefMut | UnOp::Deref, expr, .. } => {
            struct_name_of_base(expr, strings)
        }
        _ => None,
    }
}

/// `where(t, mask)`: a new frame with the rows of `t` that pass the mask, copied column by column.
fn lower_where(
    def: &crate::ast::StructDef,
    args: &[String],
    len: String,
    dest: String,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
) -> String {
    // A frame of one column is that column.
    let single = is_transparent_struct(def);
    let columns = if single {
        vec![args[0].clone()]
    } else {
        extract_fields(&args[0], &def.name, def.fields.len(), counter, instructions)
    };
    let mut fields = Vec::new();
    for (column, field) in columns.into_iter().zip(&def.fields) {
        let mut call = vec![column, args[1].clone(), len.clone()];
        let func = match &field.ty {
            Type::Tensor { elem, .. } => {
                *counter += 1;
                let bytes = format!("t{counter}");
                instructions.push(IrInst::ConstInt { dest: bytes.clone(), value: elem_bytes(*elem) as i64 });
                call.push(bytes);
                "sal_tensor_select"
            }
            _ => "sal_list_select",
        };
        if single {
            instructions.push(IrInst::Call { dest: Some(dest.clone()), func: func.into(), args: call });
            return dest;
        }
        *counter += 1;
        let kept = format!("t{counter}");
        instructions.push(IrInst::Call { dest: Some(kept.clone()), func: func.into(), args: call });
        fields.push(kept);
    }
    instructions.push(IrInst::Aggregate { dest: dest.clone(), struct_name: def.name.clone(), fields });
    dest
}

fn type_named_is(name: &str, ty: Option<&Type>) -> bool {
    matches!(ty, Some(Type::Named { name: n, .. }) if n == name)
}

/// `match` on `&E` / `&mut E` sees the enum. `&` of a heap enum is the box itself.
fn peel_match_ty(ty: Option<Type>) -> Option<Type> {
    match ty {
        Some(Type::Ref { inner, .. }) => peel_match_ty(Some(*inner)),
        other => other,
    }
}

fn match_scrut_uses_enum_switch(scrut_ty: Option<&Type>, strings: &StringEnv) -> bool {
    matches!(
        scrut_ty,
        Some(Type::Named { name, .. }) if strings.enums.contains_key(name)
    )
}

fn match_should_use_switch(
    arms: &[MatchArm],
    scrut_ty: Option<&Type>,
    strings: &StringEnv,
) -> bool {
    if !arms.iter().all(|a| {
        matches!(
            a.pattern,
            Pattern::Variant { .. } | Pattern::Ident(_, _) | Pattern::Wild(_)
        )
    }) {
        return false;
    }
    if type_named_is("String", scrut_ty) {
        return false;
    }
    if match_has_nested_tests(arms, strings) {
        return false;
    }
    if arms
        .iter()
        .any(|a| matches!(a.pattern, Pattern::Variant { .. }))
    {
        return true;
    }
    if type_named_is("Int", scrut_ty) {
        return true;
    }
    match_scrut_uses_enum_switch(scrut_ty, strings)
}

/// The body of a `match` arm. A block is a scope: the struct locals it binds are released when it
/// ends, as those of an `if` branch (SPEC «Memoria»).
#[allow(clippy::too_many_arguments)]
fn lower_arm_body(
    body: &Expr,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let Expr::Block(b) = body else {
        return lower_expr(body, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
    };
    let outer: HashSet<String> = env.keys().cloned().collect();
    OPEN_BRANCHES.with(|o| o.borrow_mut().push((b.clone(), outer.clone())));
    let value = lower_expr(body, instructions, env, counter, regions, tensors, dim_params, fn_names, host_literals, strings);
    OPEN_BRANCHES.with(|o| o.borrow_mut().pop());
    // A `return` released them before the value went out.
    if !matches!(b.stmts.last(), Some(Stmt::Return { .. })) {
        block_struct_drops(b, instructions, env, counter, strings, &outer);
    }
    value
}

fn lower_match_chain(
    scrut: String,
    scrut_ty: Option<Type>,
    arms: &[MatchArm],
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let full_ty = scrut_ty.clone();
    let scrut_ty = peel_match_ty(scrut_ty);
    if arms.is_empty() {
        *counter += 1;
        return format!("t{counter}");
    }
    // A `Switch` has no carries: an arm that assigns a name of the enclosing scope needs the
    // chain form, whose branches merge their assignments like an `if` does (SPEC «Memoria»).
    if !arms_assign_outer(arms, env, strings) && match_should_use_switch(arms, scrut_ty.as_ref(), strings) {
        return lower_match_switch(
            scrut,
            full_ty,
            arms,
            instructions,
            env,
            counter,
            regions,
            tensors,
            dim_params,
            fn_names,
            host_literals,
            strings,
        );
    }
    let parent = env.clone();
    let arm = &arms[0];
    let rest = &arms[1..];
    let (cond_ssa, mut arm_env) = match_arm_cond(
        &scrut,
        &arm.pattern,
        scrut_ty.as_ref(),
        counter,
        instructions,
        strings,
    );
    let mut then_body = Vec::new();
    let binds = note_variant_binding(&arm.pattern, full_ty.as_ref(), strings);
    if let Pattern::Variant { args, .. } = &arm.pattern {
        bind_variant_pattern_args(&scrut, args, &binds.slots, &mut then_body, &mut arm_env, counter);
    }
    for (k, v) in env.iter() {
        arm_env.entry(k.clone()).or_insert_with(|| v.clone());
    }
    let then_val = lower_arm_body(
        &arm.body,
        &mut then_body,
        &mut arm_env,
        counter,
        regions,
        tensors,
        dim_params,
        fn_names,
        host_literals,
        strings,
    );
    binds.end_arm();
    if rest.is_empty() {
        let carried = merge_if_carries(&parent, &arm_env, &parent, counter, env, tensors);
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::If {
            cond: cond_ssa,
            then_body,
            else_body: Vec::new(),
            then_val,
            else_val: "0".into(),
            dest: dest.clone(),
            carried,
        });
        return dest;
    }
    let mut else_env = parent.clone();
    let mut else_body = Vec::new();
    let else_val = lower_match_chain_into(
        scrut.clone(),
        full_ty,
        rest,
        &mut else_body,
        &mut else_env,
        counter,
        regions,
        tensors,
        dim_params,
        fn_names,
        host_literals,
        strings,
    );
    let carried = merge_if_carries(&parent, &arm_env, &else_env, counter, env, tensors);
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::If {
        cond: cond_ssa,
        then_body,
        else_body,
        then_val,
        else_val,
        dest: dest.clone(),
        carried,
    });
    dest
}

/// The chain of `arms` with its instructions in `out` (the else branch of an enclosing `if`).
fn lower_match_chain_into(
    scrut: String,
    scrut_ty: Option<Type>,
    arms: &[MatchArm],
    out: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    lower_match_chain(
        scrut,
        scrut_ty,
        arms,
        out,
        env,
        counter,
        regions,
        tensors,
        dim_params,
        fn_names,
        host_literals,
        strings,
    )
}

/// True when some arm assigns a name that the enclosing scope already binds.
fn arms_assign_outer(arms: &[MatchArm], env: &HashMap<String, String>, strings: &StringEnv) -> bool {
    let mut assigned = HashSet::new();
    for arm in arms {
        collect_assigned_expr(&arm.body, strings, &mut assigned);
    }
    assigned.iter().any(|n| env.contains_key(n)) || arms.iter().any(|a| moves_flagged_field(&a.body, env))
}

/// Some field use in `e` moves a field that has a drop flag (`__fmv:p.f`): the flag is a local
/// the arm assigns, so the arms join like the branches of an `if`.
fn moves_flagged_field(e: &Expr, env: &HashMap<String, String>) -> bool {
    let found = std::cell::Cell::new(false);
    let mut c = e.clone();
    crate::specialize::walk_expr(
        &mut c,
        &mut |x| {
            if let Expr::Field { span, .. } = x {
                let hit = FIELD_MOVES.with(|m| {
                    m.borrow().get(&(span.start, span.end)).is_some_and(|p| env.contains_key(&format!("__fmv:{p}")))
                });
                if hit {
                    found.set(true);
                }
            }
        },
        &mut |_| {},
    );
    found.get()
}

/// `_`, or a name that no enum has as a variant.
fn match_arm_takes_rest(pat: &Pattern, strings: &StringEnv) -> bool {
    match pat {
        Pattern::Wild(_) => true,
        Pattern::Ident(name, _) => find_variant_in_enums(name, &strings.enums).is_none(),
        _ => false,
    }
}

fn lower_match_switch(
    scrut: String,
    scrut_ty: Option<Type>,
    arms: &[MatchArm],
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
    regions: &mut Vec<FusedRegion>,
    tensors: &mut HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    fn_names: &HashMap<String, ()>,
    host_literals: &mut Vec<IrHostLiteral>,
    strings: &mut StringEnv,
) -> String {
    let mut switch_arms = Vec::new();
    let mut default_body = Vec::new();
    let mut default_val = "0".to_string();
    for arm in arms {
        match &arm.pattern {
            // `_` and a name that is no variant take what is left: no later arm is reached.
            Pattern::Wild(_) | Pattern::Ident(_, _) if match_arm_takes_rest(&arm.pattern, strings) => {
                let mut arm_env = env.clone();
                if let Pattern::Ident(name, _) = &arm.pattern {
                    arm_env.insert(name.clone(), scrut.clone());
                }
                default_val = lower_arm_body(
                    &arm.body,
                    &mut default_body,
                    &mut arm_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                );
                break;
            }
            Pattern::Ident(vname, _) => {
                let (edef, vdef) = find_variant_in_enums(vname, &strings.enums).unwrap();
                let tag = enum_variant_tag(edef, vdef);
                let mut arm_env = env.clone();
                let mut body = Vec::new();
                let value = lower_arm_body(
                    &arm.body,
                    &mut body,
                    &mut arm_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                );
                switch_arms.push(SwitchArm { tag, body, value });
            }
            Pattern::Variant { name, args, .. } => {
                let tag = match find_variant_in_enums(name, &strings.enums) {
                    Some((edef, vdef)) => enum_variant_tag(edef, vdef),
                    None => variant_tag_for_name(name) + 1,
                };
                let mut body = Vec::new();
                let mut arm_env = env.clone();
                let binds = note_variant_binding(&arm.pattern, scrut_ty.as_ref(), strings);
                bind_variant_pattern_args(&scrut, args, &binds.slots, &mut body, &mut arm_env, counter);
                let value = lower_arm_body(
                    &arm.body,
                    &mut body,
                    &mut arm_env,
                    counter,
                    regions,
                    tensors,
                    dim_params,
                    fn_names,
                    host_literals,
                    strings,
                );
                binds.end_arm();
                switch_arms.push(SwitchArm { tag, body, value });
            }
            _ => {}
        }
    }
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::Switch {
        scrut,
        arms: switch_arms,
        default_body,
        default_val,
        dest: dest.clone(),
    });
    dest
}

/// What the names of a variant pattern stand for in its arm.
#[derive(Default)]
struct VariantBinds {
    /// Names that hold a cell and did not before: the arm's end forgets them.
    cells: Vec<String>,
    /// Names that hold the address of the payload's word in the box (`bind_one_match_payload`).
    slots: HashSet<String>,
}

impl VariantBinds {
    /// The arm is lowered: its names are no longer cells.
    fn end_arm(self) {
        REF_CELLS.with(|cells| {
            let mut cells = cells.borrow_mut();
            for name in &self.cells {
                cells.remove(name);
            }
        });
    }
}

/// `Some(p)` over a struct payload: `p.field` needs to know `p` is that struct. A
/// generic field (`Option[T]`) takes its type from the scrutinee's type arguments.
/// Over a `&mut E`, a payload without a block of its own is lent as the address of its word
/// (SPEC «Memoria»: the payloads bind as `&mut T`).
fn note_variant_binding(pat: &Pattern, scrut_ty: Option<&Type>, strings: &mut StringEnv) -> VariantBinds {
    let mut binds = VariantBinds::default();
    let by_mut = matches!(scrut_ty, Some(Type::Ref { mutable: true, .. }));
    let mut cell_refs = Vec::new();
    note_variant_names(pat, scrut_ty.map(peel_ref_ty), by_mut, &mut cell_refs, &mut binds.slots, strings);
    REF_CELLS.with(|cells| {
        let mut cells = cells.borrow_mut();
        for bind in cell_refs {
            if cells.insert(bind.clone()) {
                binds.cells.push(bind);
            }
        }
    });
    binds
}

fn note_variant_names(
    pat: &Pattern,
    scrut_ty: Option<&Type>,
    by_mut: bool,
    cell_refs: &mut Vec<String>,
    slots: &mut HashSet<String>,
    strings: &mut StringEnv,
) {
    let Pattern::Variant { name, args, span, .. } = pat else { return };
    let Some((edef, vdef)) = find_variant_in_enums(name, &strings.enums) else { return };
    let scrut_args: &[Type] = match scrut_ty {
        Some(Type::Named { args, .. }) => args,
        _ => &[],
    };
    let fields: Vec<Type> = vdef
        .fields
        .iter()
        .map(|fty| crate::infer::subst_type_params(fty, &edef.type_params, scrut_args, *span))
        .collect();
    for (arg, resolved) in args.iter().zip(&fields) {
        let bind = match arg {
            Pattern::Ident(bind, _) if find_variant_in_enums(bind, &strings.enums).is_none() => bind,
            Pattern::Variant { .. } => {
                let by_mut = match resolved {
                    Type::Ref { mutable, .. } => *mutable,
                    _ => by_mut,
                };
                note_variant_names(arg, Some(peel_ref_ty(resolved)), by_mut, cell_refs, slots, strings);
                continue;
            }
            _ => continue,
        };
        let in_cell = |ty: &Type| {
            crate::scalarize::is_cell_type(ty, &strings.structs)
                || matches!(ty, Type::Named { name, .. } if strings.enums.contains_key(name))
        };
        match resolved {
            Type::Ref { mutable: true, inner, .. } if in_cell(inner) => cell_refs.push(bind.clone()),
            Type::Ref { .. } => {}
            ty if by_mut && in_cell(ty) => {
                cell_refs.push(bind.clone());
                slots.insert(bind.clone());
            }
            _ => {}
        }
        if let Type::Named { name: sn, args: targs, .. } = peel_ref_ty(resolved) {
            if targs.is_empty() && strings.structs.contains_key(sn) {
                strings.struct_types.insert(bind.clone(), sn.clone());
            }
        }
    }
}

/// Bind names from a variant's payload fields (`EnumField` per index). Nested
/// `Variant` patterns bind from the extracted sub-value.
fn bind_variant_pattern_args(
    scrut: &str,
    args: &[Pattern],
    slots: &HashSet<String>,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
) {
    for (i, a) in args.iter().enumerate() {
        bind_one_match_payload(scrut, i as u32, a, slots, instructions, env, counter);
    }
}

fn bind_one_match_payload(
    scrut: &str,
    field_index: u32,
    pat: &Pattern,
    slots: &HashSet<String>,
    instructions: &mut Vec<IrInst>,
    env: &mut HashMap<String, String>,
    counter: &mut u32,
) {
    *counter += 1;
    let payload = format!("t{counter}");
    if let Pattern::Ident(bind, _) = pat {
        if slots.contains(bind) {
            // The payloads follow the header and the arity (`sal_enum_field`).
            instructions.push(IrInst::Binary {
                dest: payload.clone(),
                op: "add".into(),
                left: scrut.to_string(),
                right: format!("{}", 16 + 8 * field_index),
            });
            env.insert(bind.clone(), payload);
            return;
        }
    }
    instructions.push(IrInst::EnumField {
        dest: payload.clone(),
        value: scrut.to_string(),
        index: field_index,
    });
    match pat {
        Pattern::Ident(bind, _) => {
            env.insert(bind.clone(), payload);
        }
        Pattern::Variant { args, .. } => {
            bind_variant_pattern_args(&payload, args, slots, instructions, env, counter);
        }
        Pattern::Wild(_)
        | Pattern::Int(_, _)
        | Pattern::Str(_, _)
        | Pattern::Regex(_, _)
        | Pattern::Symbol(_, _) => {}
    }
}

fn match_arm_cond(
    scrut: &str,
    pat: &Pattern,
    scrut_ty: Option<&Type>,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
    strings: &StringEnv,
) -> (String, HashMap<String, String>) {
    let mut env = HashMap::new();
    match pat {
        Pattern::Wild(_) => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstInt {
                dest: dest.clone(),
                value: 1,
            });
            (dest, env)
        }
        Pattern::Int(v, _) => {
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::Binary {
                dest: dest.clone(),
                op: "eq".into(),
                left: scrut.to_string(),
                right: format!("{v}"),
            });
            (dest, env)
        }
        // `:nombre` (subplan 19): the symbol is its global's address, so it is an `eq` of `i64`s.
        Pattern::Symbol(name, _) => {
            *counter += 1;
            let rhs = format!("t{counter}");
            instructions.push(IrInst::ConstSymbol {
                dest: rhs.clone(),
                name: name.clone(),
            });
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::Binary {
                dest: dest.clone(),
                op: "eq".into(),
                left: scrut.to_string(),
                right: rhs,
            });
            (dest, env)
        }
        Pattern::Str(lit, _) => {
            *counter += 1;
            let rhs = format!("t{counter}");
            instructions.push(IrInst::ConstString {
                dest: rhs.clone(),
                value: lit.clone(),
            });
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::Call {
                dest: Some(dest.clone()),
                func: "sal_str_eq".into(),
                args: vec![scrut.to_string(), rhs],
            });
            (dest, env)
        }
        Pattern::Regex(re, _) => {
            *counter += 1;
            let rhs = format!("t{counter}");
            instructions.push(IrInst::ConstString {
                dest: rhs.clone(),
                value: re.clone(),
            });
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::Call {
                dest: Some(dest.clone()),
                func: "sal_regex_match".into(),
                args: vec![scrut.to_string(), rhs],
            });
            (dest, env)
        }
        Pattern::Ident(name, _) => {
            let enum_unit = match scrut_ty {
                Some(Type::Named { name: en, .. }) => strings.enums.get(en).and_then(|edef| {
                    edef.variants
                        .iter()
                        .find(|v| v.name == *name && v.fields.is_empty())
                        .map(|v| enum_variant_tag(edef, v))
                }),
                _ => None,
            };
            // Only the first variant without payload is the value 0: any other has its tag.
            if enum_unit.is_some_and(|tag| tag != 0) {
                return (nested_pattern_cond(scrut, pat, counter, instructions, strings), env);
            }
            if enum_unit.is_some() {
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::Binary {
                    dest: dest.clone(),
                    op: "eq".into(),
                    left: scrut.to_string(),
                    right: "0".into(),
                });
                return (dest, env);
            }
            env.insert(name.clone(), scrut.to_string());
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::ConstInt {
                dest: dest.clone(),
                value: 1,
            });
            (dest, env)
        }
        Pattern::Variant { .. } => (nested_pattern_cond(scrut, pat, counter, instructions, strings), env),
    }
}

/// A sub-pattern that can fail: a variant (or a unit variant written as a name), a literal or
/// a regex. `Some(Line(n))` has one; `Some(x)` and `Some(_)` do not.
fn pattern_refutable(pat: &Pattern, strings: &StringEnv) -> bool {
    match pat {
        Pattern::Variant { .. } | Pattern::Int(..) | Pattern::Str(..) | Pattern::Regex(..) | Pattern::Symbol(..) => true,
        Pattern::Ident(name, _) => unit_variant(name, strings).is_some(),
        Pattern::Wild(_) => false,
    }
}

fn unit_variant<'a>(name: &str, strings: &'a StringEnv) -> Option<(&'a crate::ast::EnumDef, &'a crate::ast::EnumVariant)> {
    find_variant_in_enums(name, &strings.enums).filter(|(_, v)| v.fields.is_empty())
}

/// Some arm tests a payload: a `switch` on the outer tag alone would pick the wrong arm.
fn match_has_nested_tests(arms: &[MatchArm], strings: &StringEnv) -> bool {
    arms.iter().any(|a| match &a.pattern {
        Pattern::Variant { args, .. } => args.iter().any(|p| pattern_refutable(p, strings)),
        _ => false,
    })
}

/// Whether `v` matches the variant pattern `pat`: its tag, and then, only when the tag is
/// right (the payload exists), each refutable sub-pattern in order (SPEC «Expresiones»:
/// the first arm whose whole pattern matches).
fn nested_pattern_cond(
    v: &str,
    pat: &Pattern,
    counter: &mut u32,
    instructions: &mut Vec<IrInst>,
    strings: &StringEnv,
) -> String {
    let tag_eq = |v: &str, vtag: i64, counter: &mut u32, instructions: &mut Vec<IrInst>| {
        *counter += 1;
        let low = format!("t{counter}");
        instructions.push(IrInst::EnumTag { dest: low.clone(), value: v.to_string() });
        *counter += 1;
        let eq = format!("t{counter}");
        instructions.push(IrInst::Binary { dest: eq.clone(), op: "eq".into(), left: low, right: vtag.to_string() });
        eq
    };
    match pat {
        Pattern::Variant { name, args, .. } => {
            let vtag = match find_variant_in_enums(name, &strings.enums) {
                Some((edef, vdef)) => enum_variant_tag(edef, vdef),
                None => variant_tag_for_name(name) + 1,
            };
            let mut cond = tag_eq(v, vtag, counter, instructions);
            for (i, sub) in args.iter().enumerate() {
                if !pattern_refutable(sub, strings) {
                    continue;
                }
                let mut body = Vec::new();
                *counter += 1;
                let field = format!("t{counter}");
                body.push(IrInst::EnumField { dest: field.clone(), value: v.to_string(), index: i as u32 });
                let sub_cond = nested_pattern_cond(&field, sub, counter, &mut body, strings);
                *counter += 1;
                let dest = format!("t{counter}");
                instructions.push(IrInst::If {
                    cond,
                    then_body: body,
                    else_body: Vec::new(),
                    then_val: sub_cond,
                    else_val: "0".into(),
                    dest: dest.clone(),
                    carried: Vec::new(),
                });
                cond = dest;
            }
            cond
        }
        Pattern::Ident(name, _) => match unit_variant(name, strings) {
            Some((edef, vdef)) => tag_eq(v, enum_variant_tag(edef, vdef), counter, instructions),
            None => "1".into(),
        },
        Pattern::Int(..) | Pattern::Str(..) | Pattern::Regex(..) | Pattern::Symbol(..) => {
            let (c, _) = match_arm_cond(v, pat, None, counter, instructions, strings);
            c
        }
        Pattern::Wild(_) => "1".into(),
    }
}

/// Low-byte tag `EnumMake` gives a variant: `index + 1`, except a payload-free
/// first variant, which is 0.
fn enum_variant_tag(edef: &crate::ast::EnumDef, vdef: &crate::ast::EnumVariant) -> i64 {
    let idx = enum_variant_index(edef, &vdef.name).unwrap_or(0) as i64;
    if vdef.fields.is_empty() && idx == 0 {
        0
    } else {
        idx + 1
    }
}

fn variant_tag_for_name(name: &str) -> i64 {
    match name {
        "None" => 0,
        "Some" => 1,
        "Ok" => 1,
        "Err" => 2,
        _ => 1,
    }
}

/// Emit SSA names for matmul `(m, k, n)`: ConstInt when known, else `{tensor}_d{axis}` for `?`.
fn emit_matmul_dim_args(
    lhs: &str,
    rhs: &str,
    env: &HashMap<String, String>,
    tensors: &HashMap<String, TensorInfo>,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> (String, String, String) {
    let lhs_info = tensor_info_for_ssa(lhs, env, tensors);
    let rhs_info = tensor_info_for_ssa(rhs, env, tensors);
    let li = lhs_info.as_ref();
    let ri = rhs_info.as_ref();
    let m = matmul_batch_m_ssa(li, lhs, dim_params, instructions, counter);
    let k = axis_len_ssa(li, lhs, /*row*/ false, dim_params, instructions, counter);
    let n = axis_len_ssa(ri, rhs, /*row*/ false, dim_params, instructions, counter);
    (m, k, n)
}

/// Product of leading axes of `lhs` (all but the last two) flattened into batch `m`.
fn matmul_batch_m_ssa(
    info: Option<&TensorInfo>,
    tensor: &str,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> String {
    let Some(t) = info else {
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::ConstInt { dest: dest.clone(), value: 1 });
        return dest;
    };
    if t.dims.len() <= 2 {
        return axis_len_ssa(Some(t), tensor, true, dim_params, instructions, counter);
    }
    let lead = &t.dims[0..t.dims.len() - 2];
    let mut acc = axis_len_ssa_for_dim(t, tensor, 0, &lead[0], dim_params, instructions, counter);
    for (i, d) in lead.iter().enumerate().skip(1) {
        let next = axis_len_ssa_for_dim(t, tensor, i, d, dim_params, instructions, counter);
        *counter += 1;
        let dest = format!("t{counter}");
        instructions.push(IrInst::Binary {
            dest: dest.clone(),
            op: "mul".into(),
            left: acc,
            right: next,
        });
        acc = dest;
    }
    acc
}

fn axis_len_ssa_for_dim(
    t: &TensorInfo,
    tensor: &str,
    idx: usize,
    d: &Dim,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> String {
    match (d, t.concrete.get(idx).copied().flatten()) {
        (Dim::Static(n), _) => push_const_dim(*n, instructions, counter),
        (Dim::Dynamic, Some(n)) => push_const_dim(n, instructions, counter),
        (Dim::Dynamic, None) => {
            let name = format!("{tensor}_d{idx}");
            let _ = dim_params;
            name
        }
    }
}

fn axis_len_ssa(
    info: Option<&TensorInfo>,
    tensor: &str,
    take_row: bool,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> String {
    let Some(t) = info else {
        // Unknown shape: still name a runtime length (never hardcode 0 here).
        let name = format!("{tensor}_d{}", if take_row { 0 } else { 1 });
        return name;
    };
    if t.dims.len() < 2 {
        if let Some(d) = t.dims.first() {
            return axis_len_ssa_for_dim(t, tensor, 0, d, dim_params, instructions, counter);
        }
        let name = format!("{tensor}_d0");
        return name;
    }
    let idx = if take_row {
        t.dims.len() - 2
    } else {
        t.dims.len() - 1
    };
    match (&t.dims[idx], t.concrete.get(idx).copied().flatten()) {
        (Dim::Static(n), _) => push_const_dim(*n, instructions, counter),
        (Dim::Dynamic, Some(n)) => push_const_dim(n, instructions, counter),
        (Dim::Dynamic, None) => {
            let name = format!("{tensor}_d{idx}");
            debug_assert!(
                dim_params.is_empty() || dim_params.iter().any(|d| d == &name),
                "dynamic axis {name} should be listed in dim_params"
            );
            let _ = dim_params;
            name
        }
    }
}

fn push_const_dim(n: u64, instructions: &mut Vec<IrInst>, counter: &mut u32) -> String {
    *counter += 1;
    let dest = format!("t{counter}");
    instructions.push(IrInst::ConstInt {
        dest: dest.clone(),
        value: n as i64,
    });
    dest
}

fn expr_name(e: &Expr) -> String {
    match e {
        Expr::Ident { name, .. } => name.clone(),
        _ => "tmp".into(),
    }
}

fn place_str(p: &Place) -> String {
    match p {
        Place::Cpu => "cpu".into(),
        Place::Gpu => "gpu".into(),
        Place::Tpu => "tpu".into(),
        Place::Param(n) => n.clone(),
    }
}

fn tensor_info_for_ssa(
    ssa: &str,
    env: &HashMap<String, String>,
    tensors: &HashMap<String, TensorInfo>,
) -> Option<TensorInfo> {
    if let Some(i) = tensors.get(ssa) {
        return Some(i.clone());
    }
    if let Some(i) = env.get(ssa).and_then(|n| tensors.get(n)) {
        return Some(i.clone());
    }
    for (name, bound) in env {
        if bound == ssa {
            if let Some(i) = tensors.get(name) {
                return Some(i.clone());
            }
        }
    }
    None
}

fn tensor_place_name(info: &TensorInfo, _env: &HashMap<String, String>) -> String {
    place_str(&info.place)
}

fn tensor_len_operand(
    info: &TensorInfo,
    tensor_ssa: &str,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> String {
    // `x_d0` is the length of a parameter `x`; that of a value computed here comes from its buffer.
    let computed = tensor_ssa.strip_prefix('t').is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
    if info.dims.len() == 1 && !(computed && dims_elems(info).is_err()) {
        return axis_len_ssa(
            Some(info),
            tensor_ssa,
            false,
            dim_params,
            instructions,
            counter,
        );
    }
    match dims_elems(info) {
        Ok(n) => push_const_dim(n, instructions, counter),
        Err(_) => {
            // A `?` axis no literal resolves: the runtime reads the length of the buffer
            // (`sal_tensor_elems(t, bytes of one element)`).
            let elem_bytes = match info.elem {
                TensorElem::F32 => 4,
                TensorElem::F16 | TensorElem::BF16 => 2,
                TensorElem::I8 => 1,
            };
            let eb = push_const_dim(elem_bytes, instructions, counter);
            *counter += 1;
            let dest = format!("t{counter}");
            instructions.push(IrInst::Call {
                dest: Some(dest.clone()),
                func: "sal_tensor_elems".into(),
                args: vec![tensor_ssa.to_string(), eb],
            });
            dest
        }
    }
}

fn expr_has_tensor(e: &Expr, env: &HashMap<String, String>, tensors: &HashMap<String, TensorInfo>) -> bool {
    match e {
        Expr::Ident { name, .. } => {
            tensors.contains_key(name)
                || env
                    .get(name)
                    .and_then(|n| tensors.get(n))
                    .is_some()
        }
        Expr::TensorLit { .. } => true,
        Expr::Binary { left, right, .. } => {
            expr_has_tensor(left, env, tensors) || expr_has_tensor(right, env, tensors)
        }
        _ => false,
    }
}

/// The length of each axis; -1 is a `?` no literal resolves.
fn tensor_axes(t: &TensorInfo) -> Vec<i64> {
    t.dims
        .iter()
        .enumerate()
        .map(|(i, d)| match (d, t.concrete.get(i).copied().flatten()) {
            (Dim::Static(n), _) => *n as i64,
            (Dim::Dynamic, Some(n)) => n as i64,
            (Dim::Dynamic, None) => -1,
        })
        .collect()
}

/// The axes of two operands aligned at the end, when they are not known to be the same.
fn broadcast_dims(l: &TensorInfo, r: &TensorInfo) -> Option<(Vec<i64>, Vec<i64>)> {
    if l.dims.is_empty() || r.dims.is_empty() {
        return None;
    }
    let rank = l.dims.len().max(r.dims.len());
    let axes = |t: &TensorInfo| {
        let mut out = vec![1i64; rank - t.dims.len()];
        out.extend(tensor_axes(t));
        out
    };
    let (l, r) = (axes(l), axes(r));
    (l != r || l.contains(&-1)).then_some((l, r))
}

fn tensor_op_name(op: &BinOp) -> &'static str {
    match op {
        BinOp::Add => "add",
        BinOp::Sub => "sub",
        BinOp::Mul => "mul",
        BinOp::Div => "div",
        BinOp::Mod => "mod",
        BinOp::Band => "band",
        BinOp::Bxor => "bxor",
        BinOp::Bor => "bor",
        BinOp::Shl => "shl",
        BinOp::Shr => "shr",
        BinOp::Eq => "eq",
        BinOp::Ne => "ne",
        BinOp::Lt => "lt",
        BinOp::Le => "le",
        BinOp::Gt => "gt",
        BinOp::Ge => "ge",
        BinOp::And | BinOp::Or => unreachable!("`&&` and `||` are lowered as `if`"),
    }
}

fn try_tensor_bin(
    op: &BinOp,
    l_ssa: &str,
    left: &Expr,
    r_ssa: &str,
    right: &Expr,
    strings: &StringEnv,
    dest: String,
    tensors: &mut HashMap<String, TensorInfo>,
    env: &HashMap<String, String>,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> Option<String> {
    let is_tensor = |e: &Expr| {
        expr_has_tensor(e, env, tensors) || matches!(strings.expr_type(e).map(peel_ref_ty), Some(Type::Tensor { .. }))
    };
    let (left_tensor, right_tensor) = (is_tensor(left), is_tensor(right));
    if !left_tensor && !right_tensor {
        return None;
    }
    let (tensor_side, other_ssa) = if left_tensor {
        (l_ssa, r_ssa)
    } else {
        (r_ssa, l_ssa)
    };
    let mut info = tensor_info_for_ssa(tensor_side, env, tensors)?;
    let place = tensor_place_name(&info, env);
    if left_tensor && right_tensor && l_ssa != r_ssa {
        let other = tensor_info_for_ssa(r_ssa, env, tensors);
        if let Some((left_dims, right_dims)) = other.as_ref().and_then(|r| broadcast_dims(&info, r)) {
            let mut out = info.clone();
            out.dims = left_dims
                .iter()
                .zip(&right_dims)
                .map(|(&l, &r)| match (l, r) {
                    (1, d) | (d, 1) => d,
                    (-1, d) | (d, _) => d,
                })
                .map(|d| if d < 0 { Dim::Dynamic } else { Dim::Static(d as u64) })
                .collect();
            out.concrete = out.dims.iter().map(|d| if let Dim::Static(n) = d { Some(*n) } else { None }).collect();
            if matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
                out.elem = TensorElem::I8;
            }
            instructions.push(IrInst::TensorBroadcast {
                dest: dest.clone(),
                op: tensor_op_name(op).into(),
                elem: info.elem,
                place,
                left: l_ssa.to_string(),
                right: r_ssa.to_string(),
                left_dims,
                right_dims,
            });
            tensors.insert(dest.clone(), out);
            return Some(dest);
        }
        // `[3] + [1, 3]` is a `[1, 3]`: the operand of more axes gives the shape.
        if let Some(r) = other.filter(|r| r.dims.len() > info.dims.len()) {
            info.dims = r.dims;
            info.concrete = r.concrete;
        }
    }
    let len = tensor_len_operand(&info, tensor_side, dim_params, instructions, counter);
    // `scalar op tensor`: the kernel takes the scalar on the right, so swap the
    // operands (flipping order comparisons) or rewrite `s - t` as `-t + s`.
    let scalar_left = !left_tensor;
    let mut op = op.clone();
    let mut sub_neg: Option<String> = None;
    if scalar_left {
        op = match op {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            BinOp::Sub => {
                *counter += 1;
                let neg = format!("t{counter}");
                instructions.push(IrInst::TensorUnary {
                    dest: neg.clone(),
                    op: "neg".into(),
                    elem: info.elem,
                    place: place.clone(),
                    input: tensor_side.to_string(),
                    len: len.clone(),
                });
                tensors.insert(neg.clone(), info.clone());
                sub_neg = Some(neg);
                BinOp::Add
            }
            other => other,
        };
    }
    let op = &op;
    let (l_ssa, other_ssa) = match (scalar_left, sub_neg.as_deref()) {
        (false, _) => (l_ssa, other_ssa),
        (true, Some(neg)) => (neg, l_ssa),
        (true, None) => (r_ssa, l_ssa),
    };
    let op_s = tensor_op_name(op);
    let right_scalar = !(left_tensor && right_tensor);
    let right_ssa = if right_scalar {
        scalar_as_float(other_ssa.to_string(), if scalar_left { left } else { right }, strings, instructions, counter)
    } else {
        other_ssa.to_string()
    };
    instructions.push(IrInst::TensorBin {
        dest: dest.clone(),
        op: op_s.into(),
        elem: info.elem,
        place,
        left: l_ssa.to_string(),
        right: right_ssa,
        len,
        right_scalar,
    });
    let out_info = if matches!(
        op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    ) {
        TensorInfo {
            elem: TensorElem::I8,
            dims: info.dims.clone(),
            place: info.place.clone(),
            concrete: info.concrete.clone(),
        }
    } else {
        info.clone()
    };
    tensors.insert(dest.clone(), out_info);
    Some(dest)
}

fn collect_fused_ops(
    e: &Expr,
    ops: &mut Vec<FusedOp>,
    env: &HashMap<String, String>,
    tensors: &HashMap<String, TensorInfo>,
) {
    match e {
        Expr::Binary { op, left, right, .. } => {
            collect_fused_ops(left, ops, env, tensors);
            collect_fused_ops(right, ops, env, tensors);
            if expr_has_tensor(left, env, tensors) || expr_has_tensor(right, env, tensors) {
                let op_s = tensor_op_name(op);
                let scalar = if expr_has_tensor(left, env, tensors) {
                    if expr_has_tensor(right, env, tensors) {
                        None
                    } else {
                        Some(expr_id(right, env))
                    }
                } else {
                    Some(expr_id(left, env))
                };
                ops.push(FusedOp::ColumnBin {
                    op: op_s.into(),
                    left: expr_id(left, env),
                    right: expr_id(right, env),
                    dest: format!("col_{}", ops.len()),
                    scalar,
                });
            }
        }
        Expr::Call { func, args, .. } => {
            for a in args {
                collect_fused_ops(a, ops, env, tensors);
            }
            let fname = match func.as_ref() {
                Expr::Ident { name, .. } => name.as_str(),
                _ => return,
            };
            match fname {
                "relu" | "map" => {
                    if let Some(FusedOp::Matmul { dest, .. }) = ops.last() {
                        let mm_dest = dest.clone();
                        ops.push(FusedOp::MapEpilogue {
                            op: fname.into(),
                            input: mm_dest.clone(),
                            dest: format!("{mm_dest}_epilogue"),
                        });
                    }
                }
                "matmul" => {
                    if args.len() == 2 {
                        ops.push(FusedOp::Matmul {
                            lhs: expr_id(&args[0], env),
                            rhs: expr_id(&args[1], env),
                            dest: "mm".into(),
                        });
                    }
                }
                "softmax" => {
                    ops.push(FusedOp::Softmax {
                        input: expr_id(args.first().unwrap(), env),
                        dest: "sm".into(),
                    });
                }
                _ => {}
            }
        }
        Expr::Lambda { .. } => {
            // Callback body is not expanded; map epilogue is keyed off the call name.
        }
        _ => {}
    }
}

/// `matmul(a, b)` or `relu(matmul(a, b))` of two names: the only bodies of `on` that are one kernel.
fn is_fused_matmul(e: &Expr) -> bool {
    let Expr::Call { func, args, .. } = e else { return false };
    match func.as_ref() {
        Expr::Ident { name, .. } if name == "matmul" => {
            args.len() == 2 && args.iter().all(|a| matches!(a, Expr::Ident { .. }))
        }
        Expr::Ident { name, .. } if name == "relu" => {
            matches!(args.as_slice(), [m @ Expr::Call { func, .. }]
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "matmul") && is_fused_matmul(m))
        }
        _ => false,
    }
}

fn expr_id(e: &Expr, env: &HashMap<String, String>) -> String {
    match e {
        Expr::Ident { name, .. } => env.get(name).cloned().unwrap_or_else(|| name.clone()),
        _ => "tmp".into(),
    }
}

fn elem_bytes(elem: TensorElem) -> u64 {
    match elem {
        TensorElem::F32 => 4,
        TensorElem::F16 | TensorElem::BF16 => 2,
        TensorElem::I8 => 1,
    }
}

/// Product of dims as either a concrete element count or a symbolic expression.
fn dims_elems(info: &TensorInfo) -> Result<u64, String> {
    let mut product = 1u64;
    let mut parts: Vec<String> = Vec::new();
    let mut any_dyn = false;
    for (i, d) in info.dims.iter().enumerate() {
        match d {
            Dim::Static(n) => {
                product = product.saturating_mul(*n);
                parts.push(n.to_string());
            }
            Dim::Dynamic => {
                if let Some(Some(n)) = info.concrete.get(i).copied() {
                    product = product.saturating_mul(n);
                    parts.push(n.to_string());
                } else {
                    any_dyn = true;
                    parts.push("?".into());
                }
            }
        }
    }
    if any_dyn {
        Err(parts.join("*"))
    } else {
        Ok(product)
    }
}

fn tensor_nbytes(info: &TensorInfo) -> Result<u64, String> {
    match dims_elems(info) {
        Ok(n) => Ok(n.saturating_mul(elem_bytes(info.elem))),
        Err(sym) => Err(format!("{sym}*{}", elem_bytes(info.elem))),
    }
}

fn rope_seq_dim_ssa(
    info: Option<&TensorInfo>,
    tensor: &str,
    dim_params: &mut Vec<String>,
    instructions: &mut Vec<IrInst>,
    counter: &mut u32,
) -> (String, String) {
    let Some(t) = info else {
        let one = push_const_dim(1, instructions, counter);
        return (one.clone(), one);
    };
    if t.dims.len() >= 2 {
        let seq = axis_len_ssa_for_dim(t, tensor, 0, &t.dims[0], dim_params, instructions, counter);
        let dim = axis_len_ssa_for_dim(
            t,
            tensor,
            t.dims.len() - 1,
            t.dims.last().unwrap(),
            dim_params,
            instructions,
            counter,
        );
        return (seq, dim);
    }
    (push_const_dim(1, instructions, counter), push_const_dim(1, instructions, counter))
}

fn attention_shape_q(info: Option<&TensorInfo>, tensor: &str) -> (String, String, String) {
    match info {
        Some(t) if t.dims.len() >= 3 => (
            dim_lit_or_name(t, tensor, 0, "1"),
            dim_lit_or_name(t, tensor, 1, "1"),
            dim_lit_or_name(t, tensor, 2, "1"),
        ),
        _ => ("1".into(), "1".into(), "1".into()),
    }
}

fn attention_shape_kv(info: Option<&TensorInfo>, tensor: &str) -> String {
    match info {
        Some(t) if t.dims.len() >= 2 => dim_lit_or_name(t, tensor, 1, "1"),
        _ => "1".into(),
    }
}

fn dim_lit_or_name(t: &TensorInfo, tensor: &str, idx: usize, fallback: &str) -> String {
    match (t.dims.get(idx), t.concrete.get(idx).copied().flatten()) {
        (Some(Dim::Static(n)), _) => n.to_string(),
        (Some(Dim::Dynamic), Some(n)) => n.to_string(),
        (Some(Dim::Dynamic), None) => format!("{tensor}_d{idx}"),
        _ => fallback.into(),
    }
}

fn matmul_out_info(lhs: &TensorInfo, rhs: &TensorInfo) -> Option<TensorInfo> {
    if lhs.dims.len() < 2 || rhs.dims.len() < 2 {
        return None;
    }
    let mut out_dims = lhs.dims[..lhs.dims.len() - 1].to_vec();
    out_dims.extend_from_slice(&rhs.dims[rhs.dims.len() - 1..]);
    let mut concrete: Vec<Option<u64>> = out_dims.iter().map(|_| None).collect();
    // Copy concrete for kept lhs batch dims + rhs n.
    for (i, _) in out_dims.iter().enumerate().take(lhs.dims.len() - 1) {
        concrete[i] = lhs.concrete.get(i).copied().flatten();
    }
    let n_idx = out_dims.len() - 1;
    let rhs_n = rhs.dims.len() - 1;
    concrete[n_idx] = match &rhs.dims[rhs_n] {
        Dim::Static(n) => Some(*n),
        Dim::Dynamic => rhs.concrete.get(rhs_n).copied().flatten(),
    };
    Some(TensorInfo {
        elem: lhs.elem,
        dims: out_dims,
        place: lhs.place.clone(),
        concrete,
    })
}

/// Peak = simultaneous live weights + activations + work buffer (fused epilogue adds 0).
fn estimate_peak_for_region(
    ops: &[FusedOp],
    tensors: &HashMap<String, TensorInfo>,
    place: &str,
) -> (BTreeMap<String, u64>, BTreeMap<String, String>) {
    let mut peak_bytes = BTreeMap::new();
    let mut peak_symbolic = BTreeMap::new();

    let mut static_total: u64 = 0;
    let mut sym_parts: Vec<String> = Vec::new();
    let mut saw_shaped = false;

    for op in ops {
        match op {
            FusedOp::Matmul { lhs, rhs, .. } => {
                let li = tensors.get(lhs);
                let ri = tensors.get(rhs);
                if let (Some(l), Some(r)) = (li, ri) {
                    saw_shaped = true;
                    // activations (lhs) + weights (rhs) + output work buffer
                    for (label, info) in [("act", l), ("w", r)] {
                        match tensor_nbytes(info) {
                            Ok(n) => static_total = static_total.saturating_add(n),
                            Err(s) => sym_parts.push(format!("{label}:{s}")),
                        }
                    }
                    if let Some(out) = matmul_out_info(l, r) {
                        match tensor_nbytes(&out) {
                            Ok(n) => static_total = static_total.saturating_add(n),
                            Err(s) => sym_parts.push(format!("out:{s}")),
                        }
                    }
                } else {
                    // Unknown shapes: document symbolic placeholder (no magic 4096).
                    sym_parts.push(format!("matmul({lhs},{rhs}):symbolic"));
                }
            }
            FusedOp::MapEpilogue { .. } => {
                // Fused into matmul epilogue — no extra intermediate buffer.
            }
            FusedOp::Softmax { input, .. } => {
                if let Some(info) = tensors.get(input) {
                    saw_shaped = true;
                    match tensor_nbytes(info) {
                        Ok(n) => static_total = static_total.saturating_add(n),
                        Err(s) => sym_parts.push(format!("softmax:{s}")),
                    }
                } else {
                    sym_parts.push(format!("softmax({input}):symbolic"));
                }
            }
            FusedOp::Load { .. } => {}
            FusedOp::ColumnBin { left, .. } => {
                if let Some(info) = tensors.get(left) {
                    saw_shaped = true;
                    match tensor_nbytes(info) {
                        Ok(n) => static_total = static_total.saturating_add(n.saturating_mul(2)),
                        Err(s) => sym_parts.push(format!("col:{s}")),
                    }
                } else {
                    sym_parts.push(format!("column_bin({left}):symbolic"));
                }
            }
        }
    }

    if !sym_parts.is_empty() {
        let formula = if static_total > 0 {
            format!("{static_total}+{}", sym_parts.join("+"))
        } else {
            sym_parts.join("+")
        };
        peak_symbolic.insert(place.to_string(), formula);
        // Static contribution still reported when partial shapes are known.
        peak_bytes.insert(place.to_string(), static_total);
    } else if saw_shaped || static_total > 0 {
        peak_bytes.insert(place.to_string(), static_total);
    } else if !ops.is_empty() {
        peak_symbolic.insert(place.to_string(), "symbolic(unknown_shapes)".into());
        peak_bytes.insert(place.to_string(), 0);
    }

    (peak_bytes, peak_symbolic)
}

fn kernel_bounds(
    ki: &KernelIndex,
    tensors: &HashMap<String, TensorInfo>,
    env: &HashMap<String, String>,
) -> Vec<u64> {
    let dims = match &ki.shape {
        KernelShape::Type(Type::Tensor { dims, .. }) => dims.clone(),
        KernelShape::Binding(name) => env
            .get(name)
            .and_then(|v| tensors.get(v))
            .map(|t| t.dims.clone())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    dims.iter()
        .map(|d| match d {
            Dim::Static(n) => *n,
            Dim::Dynamic => 1,
        })
        .collect()
}

pub fn ir_to_text(m: &IrModule) -> String {
    let mut s = String::new();
    for e in &m.extern_fns {
        let ps: Vec<&str> = e.params.iter().map(|p| p.c_name()).collect();
        s.push_str(&format!("extern fn {} = @{}({}) -> {}\n", e.name, e.symbol, ps.join(", "), e.ret.c_name()));
    }
    for f in &m.functions {
        s.push_str(&format!("fn {}:\n", f.name));
        if !f.dim_params.is_empty() {
            s.push_str(&format!("  dim_params={:?}\n", f.dim_params));
        }
        for i in &f.instructions {
            s.push_str("  ");
            // Selfhost's emitter omits an empty `carried` list. Debug always prints it.
            let line = format!("{i:?}").replace(", carried: []", "");
            s.push_str(&line);
            s.push('\n');
        }
        for r in &f.regions {
            s.push_str(&format!(
                "  region on {} fused={} peak_bytes={:?}"
                ,
                r.place, r.fused, r.peak_bytes
            ));
            if !r.peak_symbolic.is_empty() {
                s.push_str(&format!(" peak_symbolic={:?}", r.peak_symbolic));
            }
            s.push('\n');
            for op in &r.ops {
                match op {
                    FusedOp::MapEpilogue { op: eop, input, dest } => {
                        s.push_str(&format!(
                            "    MapEpilogue {{ op: \"{eop}\", input: \"{input}\", dest: \"{dest}\" }}  # fused epilogue, no intermediate buffer\n"
                        ));
                    }
                    FusedOp::ColumnBin {
                        op,
                        left,
                        right,
                        dest,
                        scalar,
                    } => {
                        s.push_str(&format!(
                            "    ColumnBin {{ op: \"{op}\", left: \"{left}\", right: \"{right}\", dest: \"{dest}\", scalar: {scalar:?} }}\n"
                        ));
                    }
                    other => s.push_str(&format!("    {other:?}\n")),
                }
            }
        }
    }
    s
}


#[cfg(test)]
mod arena_export_emission_tests {
    use super::*;

    #[test]
    fn int_to_string_expression_has_owned_string_export_tag() {
        let source = "fn main() -> Int ! alloc\n    let s = int_to_str(42)\n    0\n";
        let prog = crate::parser::parse(source).unwrap();
        let inferred = crate::infer::infer_program(&prog).unwrap();
        let strings = StringEnv::from_program(&prog).with_infer(&inferred);
        let Item::Fn(main) = prog.items.iter().find(|item| matches!(item, Item::Fn(f) if f.name == "main")).unwrap() else {
            panic!("main function missing");
        };
        let Stmt::Let { init, .. } = &main.body.stmts[0] else {
            panic!("expected local string binding");
        };
        assert_eq!(export_tag(init, &strings), Some((1, String::new())));
    }

    #[test]
    fn arena_dict_method_emits_allocator_aware_value_export() {
        let source = "@arena\nfn handle(cache: &mut Dict[String, String]) -> Int ! alloc\n    _a = cache.put(\"k\", int_to_str(42))\n    0\n";
        let mut prog = crate::parser::parse(source).unwrap();
        crate::methods::prepare_program(&mut prog).unwrap();
        let ir = lower_program(&prog);
        let handle = ir.functions.iter().find(|f| f.name == "handle").unwrap();
        assert!(
            handle.instructions.iter().any(
                |inst| matches!(inst, IrInst::Call { func, .. } if func == "sal_arena_enter")
            ),
            "@arena must enter an arena in the lowered function"
        );
        assert!(
            handle.instructions.iter().any(
                |inst| matches!(inst, IrInst::Call { func, .. } if func == "sal_arena_export")
            ),
            "an @arena Dict.put of an owned String must export the value to the container's allocator; IR: {:?}",
            handle.instructions
        );
    }
}


#[cfg(test)]
mod generic_container_drop_tests {
    use super::*;
    use crate::span::Span;

    #[test]
    fn generic_enum_and_struct_elements_keep_owned_drop_glue() {
        let program = crate::parser::parse(
            "struct Box[T]\n    value: T\nstruct Box__String\n    value: String\nenum Maybe[T]\n    Some(T)\n    None\n",
        ).unwrap();
        let env = StringEnv::from_program(&program);
        let string = Type::Named { name: "String".into(), args: vec![], span: Span::default() };
        let maybe = Type::Named { name: "Maybe".into(), args: vec![string.clone()], span: Span::default() };
        let boxed = Type::Named { name: "Box".into(), args: vec![string], span: Span::default() };
        let enum_args = vec![TypeArg::Type(maybe.clone())];

        assert_eq!(env.enum_name_for_type(&maybe).as_deref(), Some("Maybe"));
        assert_eq!(list_desc(&enum_args, &env.structs, &env.enums, true), "+E");
        assert_eq!(list_desc(&enum_args, &env.structs, &env.enums, false), "i");
        assert_eq!(dict_val_kind(&maybe, &env.structs, &env.enums), 5);
        assert!(field_drop(&maybe, &env, Glue { nested: true, containers: true }, 0).is_some());
        assert_eq!(enum_struct_glue_type(&boxed, &env).as_deref(), Some("Box__String"));
        assert!(struct_holds_drop("Box__String", &env));
    }

    #[test]
    fn builtin_option_elements_keep_owned_enum_drop_glue() {
        let program = crate::parser::parse("").unwrap();
        let env = StringEnv::from_program(&program);
        let option = Type::Named {
            name: "Option".into(),
            args: vec![Type::Named { name: "String".into(), args: vec![], span: Span::default() }],
            span: Span::default(),
        };
        let args = vec![TypeArg::Type(option)];
        assert_eq!(list_desc(&args, &env.structs, &env.enums, true), "+E");
    }
}
