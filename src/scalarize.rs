//! Struct values without the heap.
//!
//! The IR keeps a multi-field struct as one SSA name (`Aggregate` / `Extract`), which
//! the LLVM backend used to turn into a `malloc`ed block of `i64` slots. This pass runs
//! just before LLVM emission and rewrites every struct value it can type into one
//! scalar SSA name per leaf field, so a struct costs nothing but registers:
//!
//! - `Aggregate` becomes bookkeeping (the field operands are the slots) and `Extract`
//!   becomes a copy of one slot;
//! - parameters are flattened, and a function returning a struct gets a hidden first
//!   parameter `sret` pointing at a caller-side stack buffer (`SretStore` / `CallSret`);
//! - `if` / `while` / `match` carry one phi per slot.
//!
//! A struct is boxed back into the old heap form (`Aggregate`) only where it flows into
//! something that holds plain `i64` values: runtime builtins, containers, enum payloads.
//! The inverse (a handle read from a container, used as a struct argument) unboxes with
//! `Extract`. Both forms share the layout: one slot per field, nested structs boxed.

use std::collections::{HashMap, HashSet};

use crate::ast::{Dim, FnDef, Item, Place, Program, StructDef, TensorElem, Type};
use crate::ir::{IfCarry, IrFunction, IrInst, IrModule, SwitchArm, WhileCarry};

/// Scalarised view of a function signature. `None` entries are ordinary `i64` values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FnSig {
    pub params: Vec<Option<String>>,
    pub ret: Option<String>,
    /// Per parameter: exclusive borrow (`&mut`), so a boxed scalarised arg must write back.
    pub mut_ref: Vec<bool>,
    /// Per parameter: shared borrow (`&T`).
    pub shared_ref: Vec<bool>,
    /// Per parameter: `&mut T` of a value without a box (`Int`, `Float`, `Bool`, a one-field
    /// struct). The argument is a cell (`sal_cell_new`) the callee reads and writes.
    pub cell: Vec<bool>,
    /// Parameters that are a `List[Int]` or `List[Float]` (also behind `&` / `&mut`): every
    /// such list keeps one word per element and nothing to release, so the LLVM emitter
    /// accesses it in place (`KNOWN_LISTS` in src/llvm.rs).
    pub word_list_params: Vec<String>,
    /// Per parameter: a tensor taken by value. The argument moves into the callee, which
    /// releases it (SPEC «Memoria»), so the caller's tensor emitter stops owning that buffer.
    pub tensor_by_value: Vec<bool>,
    /// Per parameter: the shape of a tensor (also behind `&` / `&mut`). A callee reads the
    /// length of a `?` axis and the place of an `on p` from the buffer it is handed.
    pub tensor_params: Vec<Option<TensorParamSig>>,
    /// The fn returns a tensor of its own (not a `&T`).
    pub ret_tensor: bool,
}

/// The declared shape of a tensor parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct TensorParamSig {
    /// The parameter's name, which the IR keeps.
    pub name: String,
    /// Bytes of one element.
    pub elem_bytes: u64,
    /// Each axis: its length, or `None` for `?`.
    pub dims: Vec<Option<u64>>,
    /// Its place: `cpu`, `gpu`, `tpu`, or the name of a place parameter (`p` in `on p`).
    pub place: String,
    /// The place is a parameter, known only at run time.
    pub generic_place: bool,
}

fn tensor_param_sig(name: &str, ty: &Type) -> Option<TensorParamSig> {
    match ty {
        Type::Ref { inner, .. } => tensor_param_sig(name, inner),
        Type::Tensor { elem, dims, place, .. } => Some(TensorParamSig {
            name: name.to_string(),
            elem_bytes: match elem {
                TensorElem::F32 => 4,
                TensorElem::F16 | TensorElem::BF16 => 2,
                TensorElem::I8 => 1,
            },
            dims: dims
                .iter()
                .map(|d| match d {
                    Dim::Static(n) => Some(*n),
                    Dim::Dynamic => None,
                })
                .collect(),
            place: match place {
                Place::Cpu => "cpu".into(),
                Place::Gpu => "gpu".into(),
                Place::Tpu => "tpu".into(),
                Place::Param(p) => p.clone(),
            },
            generic_place: matches!(place, Place::Param(_)),
        }),
        _ => None,
    }
}

/// Resolve a struct type, including a generic application, to its concrete monomorphized layout.
fn struct_layout_name(ty: &Type, structs: &HashMap<String, StructDef>) -> Option<String> {
    let mut ty = ty;
    while let Type::Ref { inner, .. } = ty {
        ty = inner;
    }
    let (name, args, qual) = match ty {
        Type::Named { name, args, .. } => (name.as_str(), args.as_slice(), None),
        Type::Qualified { qual, name, args, .. } => (name.as_str(), args.as_slice(), Some(qual.as_str())),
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

/// `T` in `&mut T` is reached through a cell: scalar slots, enums (a variant without payload is
/// its tag) and transparent one-field structs have no box of their own, including concrete
/// generic instances.
pub fn is_cell_type(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    let mut ty = ty;
    while let Type::Ref { inner, .. } = ty {
        ty = inner;
    }
    match ty {
        Type::Named { name, .. } | Type::Qualified { name, .. }
            if matches!(name.as_str(), "Int" | "Float" | "Bool" | "String" | "Symbol") =>
        {
            true
        }
        Type::Named { name, .. } | Type::Qualified { name, .. }
            if !structs.contains_key(name) && crate::borrowck::is_enum_name(name) =>
        {
            true
        }
        _ => struct_layout_name(ty, structs)
            .and_then(|name| structs.get(&name))
            .is_some_and(crate::layout::is_transparent_struct),
    }
}

/// A cell type whose value has to be released: a `String`, an enum, or a one-field struct
/// around one.
pub fn cell_needs_drop(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    let mut ty = ty;
    while let Type::Ref { inner, .. } = ty {
        ty = inner;
    }
    match ty {
        Type::Named { name, .. } | Type::Qualified { name, .. }
            if name == "String" || !structs.contains_key(name) && crate::borrowck::is_enum_name(name) =>
        {
            true
        }
        _ => struct_layout_name(ty, structs)
            .and_then(|name| structs.get(&name))
            .is_some_and(|sd| {
                crate::layout::is_transparent_struct(sd)
                    && sd.fields.first().is_some_and(|f| cell_needs_drop(&f.ty, structs))
            }),
    }
}

/// Name of the struct that `ty` is passed as, when it is scalarised.
///
/// Only non-generic structs with at least two fields and no tensor columns qualify
/// (frames keep their handle form because `where` reads columns through it). A
/// single-field struct is a transparent newtype whose value is its field.
pub fn agg_struct(ty: &Type, structs: &HashMap<String, StructDef>) -> Option<String> {
    agg_struct_rec(ty, structs, 0)
}

fn agg_struct_rec(ty: &Type, structs: &HashMap<String, StructDef>, depth: u32) -> Option<String> {
    if depth > 16 {
        return None;
    }
    let Type::Named { name, args, .. } = ty else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    let def = structs.get(name)?;
    if !def.type_params.is_empty() || held_by_ref(name, structs) {
        return None;
    }
    match def.fields.len() {
        0 => None,
        1 => agg_struct_rec(&def.fields[0].ty, structs, depth + 1),
        _ => {
            // A field that stays a heap block (see `held_by_ref`) is kept by pointer in the
            // carrier, which would not release it: the whole struct stays a block too.
            let keeps_block = def.fields.iter().any(|f| {
                matches!(&f.ty, Type::Named { name: n, args, .. }
                    if args.is_empty() && structs.contains_key(n) && held_by_ref(n, structs))
            });
            if keeps_block || def.fields.iter().any(|f| matches!(f.ty, Type::Tensor { .. })) {
                None
            } else {
                Some(name.clone())
            }
        }
    }
}

thread_local! {
    /// Structs some function returns by reference (`fn first(w: &W) -> &P`). The result points
    /// into the argument's own block, so a scalarised copy boxed for the call would be freed
    /// under it: these structs stay heap blocks (see `held_by_ref`).
    static REF_RETURNED: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    /// Structs whose `&mut` an `if` or a `match` chooses (`ref_choice`): the write goes through
    /// the address of the chosen one, so they stay heap blocks too.
    static REF_CHOSEN: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Sets the structs `ref_choice` found, for the program or module graph being compiled.
pub fn set_ref_chosen(names: std::collections::HashSet<String>) {
    REF_CHOSEN.with(|r| *r.borrow_mut() = names);
}

/// Records the structs the functions of `progs` return by reference. Must run before any
/// `agg_struct` / `fn_sig` of the same graph.
pub fn note_ref_returned(progs: &[&crate::ast::Program]) {
    let mut set = std::collections::HashSet::new();
    for prog in progs {
        for item in &prog.items {
            if let crate::ast::Item::Fn(f) = item {
                let mut t = &f.ret;
                let mut is_ref = false;
                while let Type::Ref { inner, .. } = t {
                    is_ref = true;
                    t = inner;
                }
                if let (true, Type::Named { name, .. }) = (is_ref, t) {
                    set.insert(name.clone());
                }
            }
        }
    }
    REF_RETURNED.with(|r| *r.borrow_mut() = set);
}

/// The structs of the module graph that stay heap blocks (`stays_block`), in name order. A
/// module's layout depends on them even when the reason lives in a module that imports it (a
/// field `&'a mut Pool`, a fn returning `&Pool`), so they go in every module's cache key.
/// Empty when no struct stays a block, so the key of such a graph does not move.
pub fn layout_digest(structs: &HashMap<String, StructDef>) -> Vec<u8> {
    let mut names: Vec<&String> = structs.keys().filter(|n| stays_block(n, structs)).collect();
    if names.is_empty() {
        return Vec::new();
    }
    names.sort();
    let mut out = b"blocks:".to_vec();
    for n in names {
        out.extend(n.as_bytes());
        out.push(0);
    }
    out
}

/// Whether the struct is kept as a heap block even though it could be scalarised.
pub fn stays_block(name: &str, structs: &HashMap<String, StructDef>) -> bool {
    held_by_ref(name, structs)
}

/// A struct some other struct keeps a reference to (`pool: &'a mut Pool`) stays a heap
/// block: its address must stay the one place that holds the value, since a scalarised
/// copy in registers would never see the writes made through the stored reference.
fn held_by_ref(name: &str, structs: &HashMap<String, StructDef>) -> bool {
    if REF_RETURNED.with(|r| r.borrow().contains(name)) || REF_CHOSEN.with(|r| r.borrow().contains(name)) {
        return true;
    }
    structs.values().any(|d| {
        d.fields.iter().any(|f| {
            let mut t = &f.ty;
            let mut is_ref = false;
            while let Type::Ref { inner, .. } = t {
                is_ref = true;
                t = inner;
            }
            is_ref && matches!(t, Type::Named { name: n, .. } if n == name)
        })
    })
}

pub fn fn_sig(f: &FnDef, structs: &HashMap<String, StructDef>) -> FnSig {
    FnSig {
        params: f.params.iter().map(|p| agg_struct(&p.ty, structs)).collect(),
        ret: agg_struct(&f.ret, structs),
        mut_ref: f
            .params
            .iter()
            .map(|p| matches!(p.ty, Type::Ref { mutable: true, .. }))
            .collect(),
        shared_ref: f
            .params
            .iter()
            .map(|p| matches!(p.ty, Type::Ref { mutable: false, .. }))
            .collect(),
        cell: f
            .params
            .iter()
            .map(|p| matches!(&p.ty, Type::Ref { mutable: true, inner, .. } if is_cell_type(inner, structs)))
            .collect(),
        word_list_params: f
            .params
            .iter()
            .filter(|p| is_word_list_type(&p.ty))
            .map(|p| p.name.clone())
            .collect(),
        tensor_by_value: f.params.iter().map(|p| is_tensor_value(&p.ty, structs)).collect(),
        tensor_params: f.params.iter().map(|p| tensor_param_sig(&p.name, &p.ty)).collect(),
        ret_tensor: matches!(f.ret, Type::Tensor { .. }),
    }
}

/// A tensor, or a struct whose only field is one: the struct is that buffer.
fn is_tensor_value(ty: &Type, structs: &HashMap<String, StructDef>) -> bool {
    match ty {
        Type::Tensor { .. } => true,
        Type::Named { name, .. } => {
            structs.get(name).is_some_and(|d| d.fields.len() == 1 && is_tensor_value(&d.fields[0].ty, structs))
        }
        _ => false,
    }
}

/// `List[Int]` or `List[Float]`, possibly borrowed. Other element types may arrive in more
/// than one layout (a `List[Bool]` or a list of structs built by `dict_values` keeps a word
/// or a box per element), so only these two are assumed.
fn is_word_list_type(ty: &Type) -> bool {
    match ty {
        Type::Ref { inner, .. } => is_word_list_type(inner),
        Type::Named { name, args, .. } if name == "List" && args.len() == 1 => matches!(
            &args[0],
            Type::Named { name, args, .. }
                if args.is_empty() && (name == "Int" || name == "Float")
        ),
        _ => false,
    }
}

/// Signatures of every function in `progs`, keyed by name.
pub fn sigs_for_programs(
    progs: &[&Program],
    structs: &HashMap<String, StructDef>,
) -> HashMap<String, FnSig> {
    let mut out = HashMap::new();
    for prog in progs {
        for item in &prog.items {
            if let Item::Fn(f) = item {
                out.entry(f.name.clone()).or_insert_with(|| fn_sig(f, structs));
            }
        }
    }
    out
}

/// Number of leaf slots of a scalarised struct.
pub fn slot_count(name: &str, structs: &HashMap<String, StructDef>) -> usize {
    let Some(def) = structs.get(name) else {
        return 1;
    };
    def.fields
        .iter()
        .map(|f| match agg_struct(&f.ty, structs) {
            Some(inner) => slot_count(&inner, structs),
            None => 1,
        })
        .sum()
}

/// Parameter names and slot count of the flattened signature (`sret` included).
pub fn flat_arity(sig: &FnSig, structs: &HashMap<String, StructDef>) -> usize {
    let params: usize = sig
        .params
        .iter()
        .map(|p| match p {
            Some(sn) => slot_count(sn, structs),
            None => 1,
        })
        .sum();
    params + usize::from(sig.ret.is_some())
}

#[derive(Clone)]
struct Val {
    name: String,
    slots: Vec<String>,
}

#[derive(Clone, Default)]
struct Scope {
    vals: HashMap<String, Val>,
    boxed: HashMap<String, String>,
    /// Locals that live in a carrier box while a nested body borrows them `&mut`: local ->
    /// (struct, box). See `Pass::pin`.
    pinned: HashMap<String, (String, String)>,
    /// A struct read from a field of a scalarised one: value -> (container, first slot in it).
    /// A write through a `&mut` of the field (`t = &mut q.p`) is a write of the container.
    parents: HashMap<String, (String, usize)>,
}

/// A local pinned for one nested instruction: its struct, its box, and whether this
/// instruction made the box (and so releases it).
struct Pin {
    local: String,
    struct_name: String,
    handle: String,
    owner: bool,
}

struct Pass<'a> {
    structs: &'a HashMap<String, StructDef>,
    sigs: &'a HashMap<String, FnSig>,
    ret: Option<String>,
    fresh: u32,
    /// SSA name of a string constant.
    strs: HashMap<String, String>,
    /// Value of an integer constant (the field index of `sal_struct_set`).
    ints: HashMap<String, i64>,
    /// `sal_desc_copy` of a struct (`S...`): the box is freed after its fields move out.
    copies: HashSet<String>,
    /// Values the fn rebuilds by writing a field (`c.f = v`), with their struct (`rebuilt_values`).
    rebuilt: HashMap<String, String>,
    /// Copies whose box `slots_of_moved` already released: a later `sal_struct_free_box` of the
    /// same name (the box pass after a call that took it) is dropped.
    released: HashSet<String>,
    /// `any` boxes holding a scalarised local in a carrier box: any box -> (local, struct,
    /// carrier, whether the carrier was made for it). A borrowed box (`&p` as `&any[P]`) reads
    /// the carrier back into the local's slots when its shell goes (`sal_any_free_shell`).
    any_carriers: HashMap<String, (String, String, String, bool)>,
}

pub fn scalarize_module(
    m: &IrModule,
    structs: &HashMap<String, StructDef>,
    sigs: &HashMap<String, FnSig>,
) -> IrModule {
    IrModule {
        functions: m
            .functions
            .iter()
            .map(|f| scalarize_fn(f, structs, sigs))
            .collect(),
        any_vtables: m.any_vtables.clone(),
        extern_fns: m.extern_fns.clone(),
    }
}

fn scalarize_fn(
    f: &IrFunction,
    structs: &HashMap<String, StructDef>,
    sigs: &HashMap<String, FnSig>,
) -> IrFunction {
    let sig = match sigs.get(&f.name) {
        Some(s) if s.params.len() == f.params.len() => s.clone(),
        _ => FnSig {
            params: vec![None; f.params.len()],
            ret: None,
            mut_ref: vec![false; f.params.len()],
            shared_ref: vec![false; f.params.len()],
            cell: vec![false; f.params.len()],
            word_list_params: Vec::new(),
            tensor_by_value: vec![false; f.params.len()],
            tensor_params: vec![None; f.params.len()],
            ret_tensor: false,
        },
    };
    let mut p = Pass {
        structs,
        sigs,
        ret: sig.ret.clone(),
        fresh: 0,
        strs: HashMap::new(),
        ints: HashMap::new(),
        copies: HashSet::new(),
        rebuilt: rebuilt_values(&f.instructions),
        released: HashSet::new(),
        any_carriers: HashMap::new(),
    };
    let mut scope = Scope::default();
    let mut params = Vec::new();
    if sig.ret.is_some() {
        params.push("sret".to_string());
    }
    for (name, sn) in f.params.iter().zip(sig.params.iter()) {
        match sn {
            Some(sn) => {
                let n = slot_count(sn, structs);
                let slots: Vec<String> = (0..n).map(|i| format!("{name}_s{i}")).collect();
                params.extend(slots.iter().cloned());
                scope.vals.insert(
                    name.clone(),
                    Val {
                        name: sn.clone(),
                        slots,
                    },
                );
            }
            None => params.push(name.clone()),
        }
    }
    let instructions = p.list(&f.instructions, &mut scope);
    IrFunction {
        name: f.name.clone(),
        params,
        instructions,
        regions: f.regions.clone(),
        dim_params: f.dim_params.clone(),
        host_literals: f.host_literals.clone(),
    }
}

impl<'a> Pass<'a> {
    fn fresh(&mut self) -> String {
        self.fresh += 1;
        format!("sv{}", self.fresh)
    }

    /// Slot layout of a struct field: `Some(inner)` when it is itself scalarised.
    fn field_kinds(&self, sn: &str) -> Vec<Option<String>> {
        self.structs
            .get(sn)
            .map(|d| d.fields.iter().map(|f| agg_struct(&f.ty, self.structs)).collect())
            .unwrap_or_default()
    }

    /// Heap form of a scalarised value; the instructions that build it go to `out`.
    fn box_val(&mut self, v: &Val, scope: &mut Scope, out: &mut Vec<IrInst>) -> String {
        if let Some(b) = scope.boxed.get(&v.name) {
            return b.clone();
        }
        let handle = self.box_slots(&v.name, &v.slots, out);
        handle
    }

    fn box_slots(&mut self, sn: &str, slots: &[String], out: &mut Vec<IrInst>) -> String {
        let kinds = self.field_kinds(sn);
        let mut fields = Vec::new();
        let mut at = 0usize;
        for k in &kinds {
            match k {
                Some(inner) => {
                    let n = slot_count(inner, self.structs);
                    let h = self.box_slots(inner, &slots[at..at + n], out);
                    fields.push(h);
                    at += n;
                }
                None => {
                    fields.push(slots[at].clone());
                    at += 1;
                }
            }
        }
        let dest = self.fresh();
        out.push(IrInst::Aggregate {
            dest: dest.clone(),
            struct_name: sn.to_string(),
            fields,
        });
        dest
    }

    /// Operand in plain `i64` form: a scalarised value is boxed first.
    fn plain(&mut self, name: &str, scope: &mut Scope, out: &mut Vec<IrInst>) -> String {
        match scope.vals.get(name).cloned() {
            Some(v) => {
                let h = self.box_val(&v, scope, out);
                scope.boxed.insert(name.to_string(), h.clone());
                h
            }
            None => name.to_string(),
        }
    }

    /// Slots of `name` as a value of struct `sn`, unboxing a handle if needed.
    fn slots_of(&mut self, name: &str, sn: &str, scope: &mut Scope, out: &mut Vec<IrInst>) -> Vec<String> {
        if let Some(v) = scope.vals.get(name) {
            if v.name == sn {
                return v.slots.clone();
            }
        }
        let name = self.plain(name, scope, out);
        self.unbox(&name, sn, out)
    }

    /// `slots_of` for a value moved into the slots (a field of a struct being built, a by-value
    /// argument): when it is a fresh copy in heap form (`clone.<S>`, `sal_desc_copy` of a
    /// struct), its contents now live in the slots and its boxes go.
    fn slots_of_moved(&mut self, name: &str, sn: &str, scope: &mut Scope, out: &mut Vec<IrInst>) -> Vec<String> {
        let copy = !scope.vals.contains_key(name) && self.copies.contains(name);
        let slots = self.slots_of(name, sn, scope, out);
        if copy {
            self.free_carrier(sn, name, true, out);
            self.copies.remove(name);
            self.released.insert(name.to_string());
        }
        slots
    }

    fn unbox(&mut self, handle: &str, sn: &str, out: &mut Vec<IrInst>) -> Vec<String> {
        let kinds = self.field_kinds(sn);
        let mut slots = Vec::new();
        for (i, k) in kinds.iter().enumerate() {
            let d = self.fresh();
            out.push(IrInst::Extract {
                dest: d.clone(),
                base: handle.to_string(),
                struct_name: sn.to_string(),
                field_index: i as u32,
            });
            match k {
                Some(inner) => slots.extend(self.unbox(&d, inner, out)),
                None => slots.push(d),
            }
        }
        slots
    }

    /// The arguments the calls of `insts` (nested bodies included) pass to an `&mut` parameter
    /// that takes a box, in order of first use.
    ///
    /// A field stored in place (`r = &mut p`, `r.f = v`: `sal_struct_set`) counts too, with the
    /// structs that contain the one it writes. `parents` maps a field read to its container.
    fn mut_borrowed(&self, insts: &[IrInst], parents: &mut HashMap<String, String>, found: &mut Vec<String>) {
        for inst in insts {
            match inst {
                IrInst::Extract { dest, base, .. } => {
                    parents.insert(dest.clone(), base.clone());
                }
                IrInst::Call { func, args, .. } if func == "sal_struct_set" => {
                    let mut at = args.first();
                    while let Some(a) = at {
                        if !found.contains(a) {
                            found.push(a.clone());
                        }
                        at = parents.get(a);
                    }
                }
                IrInst::Call { func, args, .. } => {
                    let Some(sig) = self.sigs.get(func) else { continue };
                    for (i, a) in args.iter().enumerate() {
                        let boxed_param = sig.params.get(i).is_some_and(|p| p.is_none());
                        if boxed_param && sig.mut_ref.get(i) == Some(&true) && !found.contains(a) {
                            found.push(a.clone());
                        }
                    }
                }
                IrInst::If { then_body, else_body, .. } => {
                    self.mut_borrowed(then_body, parents, found);
                    self.mut_borrowed(else_body, parents, found);
                }
                IrInst::While { cond_insts, body, .. } => {
                    self.mut_borrowed(cond_insts, parents, found);
                    self.mut_borrowed(body, parents, found);
                }
                IrInst::Switch { arms, default_body, .. } => {
                    for arm in arms {
                        self.mut_borrowed(&arm.body, parents, found);
                    }
                    self.mut_borrowed(default_body, parents, found);
                }
                IrInst::KernelGrid { body, .. } => self.mut_borrowed(body, parents, found),
                _ => {}
            }
        }
    }

    /// Before an instruction with nested bodies (`if`, `while`, `match`): every scalarised local
    /// one of those bodies passes as `&mut` moves into a carrier box for the whole instruction.
    /// The callee writes the box, and the box is the one place the value lives until `unpin`:
    /// slots reloaded inside a body are names of that body only, so without the box the writes
    /// would be lost at the join (the next iteration, the code after the branch).
    fn pin(&mut self, inst: &IrInst, scope: &mut Scope, out: &mut Vec<IrInst>) -> Vec<Pin> {
        let mut names = Vec::new();
        let mut parents = scope.parents.iter().map(|(k, (p, _))| (k.clone(), p.clone())).collect();
        self.mut_borrowed(std::slice::from_ref(inst), &mut parents, &mut names);
        let mut pins = Vec::new();
        for local in names {
            let Some(v) = scope.vals.get(&local).cloned() else { continue };
            if let Some((struct_name, handle)) = scope.pinned.get(&local).cloned() {
                pins.push(Pin { local, struct_name, handle, owner: false });
                continue;
            }
            let handle = self.box_slots(&v.name, &v.slots, out);
            scope.pinned.insert(local.clone(), (v.name.clone(), handle.clone()));
            pins.push(Pin { local, struct_name: v.name, handle, owner: true });
        }
        pins
    }

    /// `sal_struct_set(name, index, value)` of a scalarised struct: the field takes its new slots,
    /// in `name` and in every struct that contains it. A pinned one lives in its box, which takes
    /// them too.
    fn set_field(&mut self, name: &str, index: &str, value: &str, scope: &mut Scope, out: &mut Vec<IrInst>) {
        let kinds = self.field_kinds(&scope.vals[name].name);
        let index = self.ints.get(index).map_or(0, |i| *i as usize);
        let width = |k: &Option<String>| k.as_ref().map_or(1, |inner| slot_count(inner, self.structs));
        let mut at: usize = kinds[..index].iter().map(width).sum();
        let new = match &kinds[index] {
            Some(inner) => self.slots_of_moved(value, inner, scope, out),
            None => vec![self.plain(value, scope, out)],
        };
        let mut cur = Some(name.to_string());
        while let Some(name) = cur {
            let Some(v) = scope.vals.get_mut(&name) else { break };
            v.slots[at..at + new.len()].clone_from_slice(&new);
            scope.boxed.remove(&name);
            if let Some((sn, handle)) = scope.pinned.get(&name).cloned() {
                self.store_slots(&handle, &sn, at, &new, out);
            }
            cur = scope.parents.get(&name).map(|(container, first)| {
                at += first;
                container.clone()
            });
        }
    }

    /// Writes `new` into the box of a `sn`, from its slot `at` on (nested structs are boxes).
    fn store_slots(&mut self, handle: &str, sn: &str, at: usize, new: &[String], out: &mut Vec<IrInst>) {
        let mut first = 0usize;
        for (i, k) in self.field_kinds(sn).iter().enumerate() {
            let n = k.as_ref().map_or(1, |inner| slot_count(inner, self.structs));
            let (from, to) = (at.max(first), (at + new.len()).min(first + n));
            if from < to {
                let part = &new[from - at..to - at];
                let d = self.fresh();
                match k {
                    Some(inner) => {
                        out.push(IrInst::Extract {
                            dest: d.clone(),
                            base: handle.to_string(),
                            struct_name: sn.to_string(),
                            field_index: i as u32,
                        });
                        self.store_slots(&d, inner, from - first, part, out);
                    }
                    None => {
                        out.push(IrInst::ConstInt { dest: d.clone(), value: i as i64 });
                        out.push(IrInst::Call {
                            dest: None,
                            func: "sal_struct_set".into(),
                            args: vec![handle.to_string(), d, part[0].clone()],
                        });
                    }
                }
            }
            first += n;
        }
    }

    /// Reads a pinned local back from its box into fresh slots of `scope`.
    fn reload(&mut self, local: &str, sn: &str, handle: &str, scope: &mut Scope, out: &mut Vec<IrInst>) {
        let slots = self.unbox(handle, sn, out);
        scope.vals.insert(local.to_string(), Val { name: sn.to_string(), slots });
        scope.boxed.remove(local);
    }

    /// After the instruction: the locals read their slots back from the box, and the box made
    /// by `pin` for this instruction is released.
    fn unpin(&mut self, pins: Vec<Pin>, scope: &mut Scope, out: &mut Vec<IrInst>) {
        for p in pins {
            self.reload(&p.local, &p.struct_name, &p.handle, scope, out);
            if p.owner {
                self.free_carrier(&p.struct_name, &p.handle, true, out);
                scope.pinned.remove(&p.local);
            }
        }
    }

    /// A `return` leaves every nested body at once: the carrier boxes still pinned go first.
    fn free_pinned(&mut self, scope: &Scope, out: &mut Vec<IrInst>) {
        let mut live: Vec<(String, String)> = scope.pinned.values().cloned().collect();
        live.sort();
        for (sn, handle) in live {
            self.free_carrier(&sn, &handle, true, out);
        }
    }

    fn list(&mut self, insts: &[IrInst], scope: &mut Scope) -> Vec<IrInst> {
        let mut out = Vec::new();
        for inst in insts {
            self.inst(inst, scope, &mut out);
        }
        out
    }

    fn plain_all(&mut self, names: &[String], scope: &mut Scope, out: &mut Vec<IrInst>) -> Vec<String> {
        names.iter().map(|n| self.plain(n, scope, out)).collect()
    }

    fn inst(&mut self, inst: &IrInst, scope: &mut Scope, out: &mut Vec<IrInst>) {
        match inst {
            IrInst::ConstInt { dest, value } => {
                self.ints.insert(dest.clone(), *value);
                out.push(inst.clone());
            }
            IrInst::ConstFloat { .. } | IrInst::ConstSymbol { .. } | IrInst::Drop { .. } => out.push(inst.clone()),
            IrInst::ConstString { dest, value } => {
                self.strs.insert(dest.clone(), value.clone());
                out.push(inst.clone());
            }
            IrInst::Binary { dest, op, left, right } => {
                let l = self.plain(left, scope, out);
                let r = self.plain(right, scope, out);
                out.push(IrInst::Binary {
                    dest: dest.clone(),
                    op: op.clone(),
                    left: l,
                    right: r,
                });
            }
            IrInst::EnumTag { dest, value } => {
                let v = self.plain(value, scope, out);
                out.push(IrInst::EnumTag {
                    dest: dest.clone(),
                    value: v,
                });
            }
            IrInst::EnumField { dest, value, index } => {
                let v = self.plain(value, scope, out);
                out.push(IrInst::EnumField {
                    dest: dest.clone(),
                    value: v,
                    index: *index,
                });
            }
            IrInst::TensorBin { dest, op, elem, place, left, right, len, right_scalar } => {
                let l = self.plain(left, scope, out);
                let r = self.plain(right, scope, out);
                out.push(IrInst::TensorBin {
                    dest: dest.clone(),
                    op: op.clone(),
                    elem: *elem,
                    place: place.clone(),
                    left: l,
                    right: r,
                    len: len.clone(),
                    right_scalar: *right_scalar,
                });
            }
            IrInst::TensorBroadcast { left, right, .. } => {
                let l = self.plain(left, scope, out);
                let r = self.plain(right, scope, out);
                let mut inst = inst.clone();
                if let IrInst::TensorBroadcast { left, right, .. } = &mut inst {
                    *left = l;
                    *right = r;
                }
                out.push(inst);
            }
            IrInst::TensorUnary { dest, op, elem, place, input, len } => {
                let i = self.plain(input, scope, out);
                out.push(IrInst::TensorUnary {
                    dest: dest.clone(),
                    op: op.clone(),
                    elem: *elem,
                    place: place.clone(),
                    input: i,
                    len: len.clone(),
                });
            }
            IrInst::PlaceCopy { dest, from, to_place } => {
                let f = self.plain(from, scope, out);
                out.push(IrInst::PlaceCopy {
                    dest: dest.clone(),
                    from: f,
                    to_place: to_place.clone(),
                });
            }
            IrInst::TensorRebind { dest, src } => {
                let s = self.plain(src, scope, out);
                out.push(IrInst::TensorRebind {
                    dest: dest.clone(),
                    src: s,
                });
            }
            IrInst::EnumMake { dest, enum_name, variant_index, payload, owned } => {
                let payload = payload.iter().map(|p| self.plain(p, scope, out)).collect();
                out.push(IrInst::EnumMake {
                    dest: dest.clone(),
                    enum_name: enum_name.clone(),
                    variant_index: *variant_index,
                    payload,
                    owned: *owned,
                });
            }
            IrInst::Aggregate { dest, struct_name, fields } => {
                if agg_struct(
                    &Type::Named {
                        name: struct_name.clone(),
                        args: vec![],
                        span: Default::default(),
                    },
                    self.structs,
                )
                .as_deref()
                    == Some(struct_name.as_str())
                {
                    let kinds = self.field_kinds(struct_name);
                    if kinds.len() == fields.len() {
                        let mut slots = Vec::new();
                        for (f, k) in fields.iter().zip(kinds.iter()) {
                            match k {
                                Some(inner) => slots.extend(self.slots_of_moved(f, inner, scope, out)),
                                None => {
                                    let p = self.plain(f, scope, out);
                                    slots.push(p);
                                }
                            }
                        }
                        scope.vals.insert(
                            dest.clone(),
                            Val {
                                name: struct_name.clone(),
                                slots,
                            },
                        );
                        return;
                    }
                }
                let fields = self.plain_all(fields, scope, out);
                out.push(IrInst::Aggregate {
                    dest: dest.clone(),
                    struct_name: struct_name.clone(),
                    fields,
                });
            }
            IrInst::Extract { dest, base, struct_name, field_index } => {
                if let Some(v) = scope.vals.get(base).cloned() {
                    let kinds = self.field_kinds(&v.name);
                    let idx = *field_index as usize;
                    if idx < kinds.len() {
                        let mut at = 0usize;
                        for k in &kinds[..idx] {
                            at += match k {
                                Some(inner) => slot_count(inner, self.structs),
                                None => 1,
                            };
                        }
                        match &kinds[idx] {
                            Some(inner) => {
                                let n = slot_count(inner, self.structs);
                                scope.parents.insert(dest.clone(), (base.clone(), at));
                                scope.vals.insert(
                                    dest.clone(),
                                    Val {
                                        name: inner.clone(),
                                        slots: v.slots[at..at + n].to_vec(),
                                    },
                                );
                            }
                            None => out.push(IrInst::Binary {
                                dest: dest.clone(),
                                op: "add".into(),
                                left: v.slots[at].clone(),
                                right: "0".into(),
                            }),
                        }
                        return;
                    }
                }
                out.push(IrInst::Extract {
                    dest: dest.clone(),
                    base: base.clone(),
                    struct_name: struct_name.clone(),
                    field_index: *field_index,
                });
            }
            IrInst::Call { dest: None, func, args }
                if func == "sal_any_free_shell" && args.first().is_some_and(|a| self.any_carriers.contains_key(a)) =>
            {
                out.push(inst.clone());
                let (local, sn, handle, fresh_box) = self.any_carriers.remove(&args[0]).expect("carrier");
                // The callee may have written through `&mut self`: the slots come from the box.
                let slots = self.unbox(&handle, &sn, out);
                scope.vals.insert(local.clone(), Val { name: sn.clone(), slots });
                scope.boxed.remove(&local);
                self.free_carrier(&sn, &handle, fresh_box, out);
            }
            IrInst::Call { func, args, .. } if func == "sal_struct_set" && args.len() == 3 && scope.vals.contains_key(&args[0]) => {
                self.set_field(&args[0], &args[1], &args[2], scope, out);
            }
            IrInst::Call { dest, func, args } => self.call(dest, func, args, scope, out),
            IrInst::AnyBox { dest, vtable, payload, drop_slot } => {
                // The box holds the value in heap form: a scalarised one goes into a carrier.
                let local = scope.vals.get(payload).cloned();
                let fresh_box = !scope.boxed.contains_key(payload);
                let p = self.plain(payload, scope, out);
                if let Some(v) = local {
                    self.any_carriers.insert(dest.clone(), (payload.clone(), v.name, p.clone(), fresh_box));
                }
                out.push(IrInst::AnyBox {
                    dest: dest.clone(),
                    vtable: vtable.clone(),
                    payload: p,
                    drop_slot: *drop_slot,
                });
            }
            IrInst::AnyCall { dest, receiver, slot, args } => {
                let receiver = self.plain(receiver, scope, out);
                // A scalarised argument goes in a carrier for the call; the slots are read back
                // from it afterwards (the method may take `&mut`) and the carrier goes.
                let mut carried = Vec::new();
                let mut flat = Vec::new();
                for a in args {
                    match scope.vals.get(a).cloned() {
                        Some(v) => {
                            let fresh_box = !scope.boxed.contains_key(a);
                            let h = self.plain(a, scope, out);
                            carried.push((a.clone(), v.name, h.clone(), fresh_box));
                            flat.push(h);
                        }
                        None => flat.push(self.plain(a, scope, out)),
                    }
                }
                out.push(IrInst::AnyCall {
                    dest: dest.clone(),
                    receiver,
                    slot: *slot,
                    args: flat,
                });
                for (local, sn, handle, fresh_box) in carried {
                    let slots = self.unbox(&handle, &sn, out);
                    scope.vals.insert(local.clone(), Val { name: sn.clone(), slots });
                    scope.boxed.remove(&local);
                    self.free_carrier(&sn, &handle, fresh_box, out);
                }
            }

            IrInst::CallSret { .. } | IrInst::SretStore { .. } => out.push(inst.clone()),
            IrInst::Return { value } => {
                let copy = self.copies.contains(value);
                if let Some(rs) = self.ret.clone() {
                    let slots = self.slots_of(value, &rs, scope, out);
                    if copy {
                        out.push(IrInst::Call {
                            dest: None,
                            func: "sal_struct_free_box".into(),
                            args: vec![value.clone()],
                        });
                        self.copies.remove(value);
                    }
                    self.free_pinned(scope, out);
                    out.push(IrInst::SretStore { values: slots });
                    out.push(IrInst::Return { value: "0".into() });
                } else {
                    let v = self.plain(value, scope, out);
                    self.free_pinned(scope, out);
                    out.push(IrInst::Return { value: v });
                }
            }
            IrInst::If { cond, then_body, else_body, then_val, else_val, dest, carried } => {
                let pins = self.pin(inst, scope, out);
                self.if_inst(cond, then_body, else_body, then_val, else_val, dest, carried, scope, out);
                self.unpin(pins, scope, out);
            }
            IrInst::While { cond_insts, cond, body, carried } => {
                let pins = self.pin(inst, scope, out);
                self.while_inst(cond_insts, cond, body, carried, &pins, scope, out);
                self.unpin(pins, scope, out);
            }
            IrInst::Switch { scrut, arms, default_body, default_val, dest } => {
                let pins = self.pin(inst, scope, out);
                let scrut = self.plain(scrut, scope, out);
                let mut new_arms = Vec::new();
                // The struct every arm hands over in a box made here for the merge (an arm that
                // returns does not count); `None` once an arm gives anything else.
                let mut merged: Option<Option<String>> = Some(None);
                // Whether every arm hands over a box of its own (`arm_owns_box`), and the arms
                // that release the shell of the box they hand over.
                let mut owned = Some(false);
                let mut shells: Vec<usize> = Vec::new();
                for arm in arms {
                    let mut sc = scope.clone();
                    let mut body = self.list(&arm.body, &mut sc);
                    merged = merge_switch_arm(merged, &arm.value, &sc, &body);
                    owned = self.arm_owns_box(owned, &arm.value, &sc, &body, new_arms.len(), &mut shells);
                    let value = self.plain_in_body(&arm.value, &mut sc, &mut body);
                    new_arms.push(SwitchArm {
                        tag: arm.tag,
                        body,
                        value,
                    });
                }
                let mut sc = scope.clone();
                let mut dbody = self.list(default_body, &mut sc);
                merged = merge_switch_arm(merged, default_val, &sc, &dbody);
                owned = self.arm_owns_box(owned, default_val, &sc, &dbody, usize::MAX, &mut shells);
                let dval = self.plain_in_body(default_val, &mut sc, &mut dbody);
                // A struct in a box each arm owns crosses the merge in that box: it is the value's
                // own (a copy), released where the value moves into slots (a `return`), not
                // before the merge, where the shell release would leave the value dangling.
                if merged.is_none() && owned == Some(true) {
                    for i in shells {
                        if i == usize::MAX {
                            drop_shell_release(&mut dbody, &dval);
                        } else if let Some(arm) = new_arms.get_mut(i) {
                            let v = arm.value.clone();
                            drop_shell_release(&mut arm.body, &v);
                        }
                    }
                    self.copies.insert(dest.clone());
                }
                out.push(IrInst::Switch {
                    scrut,
                    arms: new_arms,
                    default_body: dbody,
                    default_val: dval,
                    dest: dest.clone(),
                });
                // Each arm boxed its struct only to cross the merge: the slots come back out and
                // the box goes, as an `if` keeps the slots of both branches without a box.
                if let Some(Some(sn)) = merged {
                    let slots = self.unbox(dest, &sn, out);
                    self.free_carrier(&sn, dest, true, out);
                    scope.vals.insert(dest.clone(), Val { name: sn, slots });
                }
                self.unpin(pins, scope, out);
            }
            IrInst::KernelGrid { place, index_names, bounds, body, tail, dest } => {
                let pins = self.pin(inst, scope, out);
                let mut sc = scope.clone();
                let mut b = self.list(body, &mut sc);
                let t = self.plain_in_body(tail, &mut sc, &mut b);
                out.push(IrInst::KernelGrid {
                    place: place.clone(),
                    index_names: index_names.clone(),
                    bounds: bounds.clone(),
                    body: b,
                    tail: t,
                    dest: dest.clone(),
                });
                self.unpin(pins, scope, out);
            }
        }
    }

    /// `plain` for a value that leaves a nested body: the boxing goes at its end,
    /// unless the body already ended in a `Return`.
    fn plain_in_body(&mut self, name: &str, scope: &mut Scope, body: &mut Vec<IrInst>) -> String {
        if !scope.vals.contains_key(name) {
            return name.to_string();
        }
        if matches!(body.last(), Some(IrInst::Return { .. })) {
            return "0".into();
        }
        self.plain(name, scope, body)
    }

    fn call(
        &mut self,
        dest: &Option<String>,
        func: &str,
        args: &[String],
        scope: &mut Scope,
        out: &mut Vec<IrInst>,
    ) {
        let Some(sig) = self.sigs.get(func).cloned() else {
            // A scalarised value has no heap shell: field releases already ran on its slots.
            if func == "sal_struct_free_box"
                && args.first().is_some_and(|a| scope.vals.contains_key(a) || self.released.contains(a))
            {
                return;
            }
            // Boxing a scalarised alias for `desc_copy` allocates a shallow block.
            // The deep copy is what the second owner keeps; the shallow block is freed here.
            // `clone.<S>` reads its receiver: the box made for a scalarised one is shallow too.
            let src = match func.strip_prefix("clone.") {
                Some(sn) if self.structs.contains_key(sn) => 0,
                _ => 1,
            };
            let shallow = (func == "sal_desc_copy" || src == 0)
                && args.get(src).is_some_and(|a| scope.vals.contains_key(a));
            let shallow_name = args.get(src).cloned();
            let shallow_struct = shallow_name.as_ref().and_then(|a| scope.vals.get(a)).map(|v| v.name.clone());
            let args = self.plain_all(args, scope, out);
            if func == "sal_desc_copy" {
                if let (Some(d), Some(desc)) = (dest, args.first()) {
                    if self.strs.get(desc).is_some_and(|s| s.starts_with('S')) {
                        self.copies.insert(d.clone());
                    }
                }
            }
            // `xs.pop()` hands its element's box over (SPEC «Memoria»): moved into the slots of a
            // by-value argument, the box goes, as the box of a copy does (`slots_of_moved`).
            // `enum_take(t, i)` moves the payload out of the enum: a struct payload is a box the
            // fn now owns, which goes where the value moves into slots, as a copy's.
            if func == "sal_list_pop" || func == "sal_enum_take" {
                if let Some(d) = dest {
                    self.copies.insert(d.clone());
                }
            }
            // `clone.<S>` is glue: it hands back a new box the caller owns.
            if let (Some(d), Some(sn)) = (dest, func.strip_prefix("clone.")) {
                if self.structs.contains_key(sn) {
                    self.copies.insert(d.clone());
                }
            }
            out.push(IrInst::Call {
                dest: dest.clone(),
                func: func.to_string(),
                args: args.clone(),
            });
            let copied = shallow_struct.clone().filter(|_| func == "sal_desc_copy");
            if shallow {
                if let Some(name) = shallow_name {
                    scope.boxed.remove(&name);
                }
                // The carrier holds the slots of nested structs in boxes of their own
                // (`box_slots`): those go with it.
                if let (Some(b), Some(sn)) = (args.get(src), shallow_struct) {
                    self.free_carrier(&sn, b, true, out);
                }
            }
            // The clone of a struct that lives in slots goes into slots at once, and its box goes:
            // a later field write rebuilds the value from the slots and would leave the box behind.
            // So does its `sal_desc_copy`: a loop that carries the box forgets that it is a copy.
            // The same holds for any other box of its own (the copy of a boxed value, an element
            // popped, a payload taken) with a field written.
            let own = dest.as_ref().filter(|d| self.copies.contains(*d));
            let rebuilt = own.and_then(|d| self.rebuilt.get(d).cloned());
            let clone_of = func
                .strip_prefix("clone.")
                .or(copied.as_deref().filter(|_| own.is_some()))
                .or(rebuilt.as_deref());
            if let (Some(d), Some(sn)) = (dest, clone_of) {
                let named = Type::Named { name: sn.to_string(), args: vec![], span: Default::default() };
                if agg_struct(&named, self.structs).as_deref() == Some(sn) {
                    let slots = self.unbox(d, sn, out);
                    self.free_carrier(sn, d, true, out);
                    self.copies.remove(d);
                    scope.vals.insert(d.clone(), Val { name: sn.to_string(), slots });
                }
            }
            return;
        };
        let mut flat = Vec::new();
        // Scalarised locals boxed for an `&mut` param share that heap box with the callee.
        // Reload slots after the call (Rust writeback). By-value moves must not free the box.
        let mut sync_back: Vec<(String, String, String, bool)> = Vec::new();
        let mut free_temp: Vec<(String, String, bool)> = Vec::new();
        // Pinned locals a callee may have written: their slots are read back from the box.
        let mut reload: Vec<(String, String, String)> = Vec::new();
        for (i, a) in args.iter().enumerate() {
            match sig.params.get(i).cloned().flatten() {
                Some(sn) if sig.mut_ref.get(i) != Some(&true) && sig.shared_ref.get(i) != Some(&true) => {
                    flat.extend(self.slots_of_moved(a, &sn, scope, out))
                }
                Some(sn) => flat.extend(self.slots_of(a, &sn, scope, out)),
                None => {
                    // A pinned local already lives in its box: a borrow passes that box, which
                    // outlives the call.
                    let by_ref = sig.mut_ref.get(i) == Some(&true) || sig.shared_ref.get(i) == Some(&true);
                    if let (true, Some((sn, handle))) = (by_ref, scope.pinned.get(a).cloned()) {
                        if scope.vals.contains_key(a) {
                            if sig.mut_ref.get(i) == Some(&true) {
                                reload.push((a.clone(), sn, handle.clone()));
                            }
                            flat.push(handle);
                            continue;
                        }
                    }
                    if let Some(v) = scope.vals.get(a).cloned() {
                        // A carrier made for this call owns its nested carriers too.
                        let fresh_box = !scope.boxed.contains_key(a);
                        let p = self.plain(a, scope, out);
                        if sig.mut_ref.get(i) == Some(&true) {
                            sync_back.push((a.clone(), v.name.clone(), p.clone(), fresh_box));
                        } else if sig.shared_ref.get(i) == Some(&true) {
                            // Borrow only: free the temporary carrier box after the call.
                            // Drop the cached handle too, or a later use of `a` passes the
                            // freed box to the callee instead of a fresh carrier.
                            scope.boxed.remove(a);
                            free_temp.push((p.clone(), v.name.clone(), fresh_box));
                        } else {
                            // By-value move: ownership left with the callee (or its return).
                            scope.vals.remove(a);
                            scope.boxed.remove(a);
                        }
                        flat.push(p);
                    } else {
                        flat.push(self.plain(a, scope, out));
                    }
                }
            }
        }
        match sig.ret {
            Some(rs) => {
                let n = slot_count(&rs, self.structs);
                let dests: Vec<String> = (0..n).map(|_| self.fresh()).collect();
                out.push(IrInst::CallSret {
                    dests: dests.clone(),
                    func: func.to_string(),
                    args: flat,
                });
                if let Some(d) = dest {
                    scope.vals.insert(
                        d.clone(),
                        Val {
                            name: rs,
                            slots: dests,
                        },
                    );
                }
            }
            None => out.push(IrInst::Call {
                dest: dest.clone(),
                func: func.to_string(),
                args: flat,
            }),
        }
        for (local, sn, handle, fresh_box) in sync_back {
            let slots = self.unbox(&handle, &sn, out);
            scope.vals.insert(
                local.clone(),
                Val {
                    name: sn.clone(),
                    slots,
                },
            );
            // The box was only a carrier for the call (`&mut`); fields live in slots again.
            scope.boxed.remove(&local);
            self.free_carrier(&sn, &handle, fresh_box, out);
        }
        for (handle, sn, fresh_box) in free_temp {
            self.free_carrier(&sn, &handle, fresh_box, out);
        }
        for (local, sn, handle) in reload {
            self.reload(&local, &sn, &handle, scope, out);
        }
    }

    /// Releases a carrier box built by `box_slots`; when it was made for one call (`nested`),
    /// the boxes of its nested structs go with it.
    fn free_carrier(&mut self, sn: &str, handle: &str, nested: bool, out: &mut Vec<IrInst>) {
        if nested {
            for (i, k) in self.field_kinds(sn).iter().enumerate() {
                if let Some(inner) = k {
                    let d = self.fresh();
                    out.push(IrInst::Extract {
                        dest: d.clone(),
                        base: handle.to_string(),
                        struct_name: sn.to_string(),
                        field_index: i as u32,
                    });
                    self.free_carrier(inner, &d, true, out);
                }
            }
        }
        out.push(IrInst::Call {
            dest: None,
            func: "sal_struct_free_box".into(),
            args: vec![handle.to_string()],
        });
    }

    /// Struct both branches agree on, if any.
    fn merge_ty(&self, a: &str, sa: &Scope, b: &str, sb: &Scope) -> Option<String> {
        match (sa.vals.get(a), sb.vals.get(b)) {
            (Some(x), Some(y)) if x.name == y.name => Some(x.name.clone()),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Folds one arm into `acc`: `Some(true)` while every arm that reaches the merge hands over
    /// a struct box of its own: slots boxed here for the merge, a copy (`copies`), or a box whose
    /// shell the arm releases (`shells` gets the arm). `None` once an arm hands over anything else.
    fn arm_owns_box(
        &self,
        acc: Option<bool>,
        value: &str,
        sc: &Scope,
        body: &[IrInst],
        index: usize,
        shells: &mut Vec<usize>,
    ) -> Option<bool> {
        let acc = acc?;
        if matches!(body.last(), Some(IrInst::Return { .. })) || (body.is_empty() && value == "0") {
            return Some(acc);
        }
        if sc.vals.contains_key(value) && !sc.boxed.contains_key(value) {
            return Some(true);
        }
        if self.copies.contains(value) {
            return Some(true);
        }
        if releases_shell(body, value) {
            shells.push(index);
            return Some(true);
        }
        None
    }

    /// The branch hands over a struct box of its own: its slots (boxed at its end), a copy, or
    /// nothing at all (it returns, or it is the empty default of an exhaustive `match`).
    fn branch_owns_box(&self, value: &str, sc: &Scope, body: &[IrInst]) -> bool {
        matches!(body.last(), Some(IrInst::Return { .. }))
            || (body.is_empty() && value == "0")
            || (sc.vals.contains_key(value) && !sc.boxed.contains_key(value))
            || self.copies.contains(value)
    }

    fn if_inst(
        &mut self,
        cond: &str,
        then_body: &[IrInst],
        else_body: &[IrInst],
        then_val: &str,
        else_val: &str,
        dest: &str,
        carried: &[IfCarry],
        scope: &mut Scope,
        out: &mut Vec<IrInst>,
    ) {
        let cond = self.plain(cond, scope, out);
        let mut ts = scope.clone();
        let mut es = scope.clone();
        let mut tb = self.list(then_body, &mut ts);
        let mut eb = self.list(else_body, &mut es);
        let mut phis: Vec<(String, String, String)> = vec![(dest.to_string(), then_val.to_string(), else_val.to_string())];
        for c in carried {
            phis.push((c.dest.clone(), c.then_val.clone(), c.else_val.clone()));
        }
        let mut new_phis: Vec<IfCarry> = Vec::new();
        let mut produced: Vec<(String, Val)> = Vec::new();
        for (d, tv, ev) in &phis {
            if let Some(sn) = self.merge_ty(tv, &ts, ev, &es) {
                let ta = ts.vals[tv].slots.clone();
                let ea = es.vals[ev].slots.clone();
                let slots: Vec<String> = ta.iter().map(|_| self.fresh()).collect();
                for ((s, t), e) in slots.iter().zip(ta.iter()).zip(ea.iter()) {
                    new_phis.push(IfCarry {
                        dest: s.clone(),
                        then_val: t.clone(),
                        else_val: e.clone(),
                    });
                }
                produced.push((d.clone(), Val { name: sn, slots }));
            } else {
                // A struct that each branch boxes only to cross the merge (or a copy, or the `0`
                // of a branch that never comes back) is the value's own box: it goes where the
                // value moves into slots (`copies`), as for a `match` (`arm_owns_box`).
                let owned = d == dest
                    && [(tv, &ts, &tb), (ev, &es, &eb)].iter().all(|(v, sc, b)| self.branch_owns_box(v, sc, b))
                    && [(tv, &ts), (ev, &es)].iter().any(|(v, sc)| sc.vals.contains_key(v.as_str()) || self.copies.contains(v.as_str()));
                let t = self.plain_in_body(tv, &mut ts, &mut tb);
                let e = self.plain_in_body(ev, &mut es, &mut eb);
                if owned {
                    self.copies.insert(dest.to_string());
                }
                new_phis.push(IfCarry {
                    dest: d.clone(),
                    then_val: t,
                    else_val: e,
                });
            }
        }
        // The primary phi must stay first and plain; a struct phi has no primary slot,
        // so give the primary position a dummy plain phi.
        let primary_is_struct = produced.iter().any(|(d, _)| d == dest);
        let (pdest, pthen, pelse, rest) = if primary_is_struct {
            let rest = new_phis;
            ("0".to_string(), "0".to_string(), "0".to_string(), rest)
        } else {
            let mut it = new_phis.into_iter();
            let p = it.next().unwrap();
            (p.dest, p.then_val, p.else_val, it.collect::<Vec<_>>())
        };
        let pdest_real = if primary_is_struct { self.fresh() } else { pdest };
        out.push(IrInst::If {
            cond,
            then_body: tb,
            else_body: eb,
            then_val: pthen,
            else_val: pelse,
            dest: pdest_real,
            carried: rest,
        });
        for (d, v) in produced {
            scope.vals.insert(d, v);
        }
    }

    fn while_inst(
        &mut self,
        cond_insts: &[IrInst],
        cond: &str,
        body: &[IrInst],
        carried: &[WhileCarry],
        pins: &[Pin],
        scope: &mut Scope,
        out: &mut Vec<IrInst>,
    ) {
        let mut inner = scope.clone();
        // Decide, per carry, whether the loop variable is scalarised (by its incoming value).
        struct Plan {
            dest: String,
            incoming: Vec<String>,
            struct_name: Option<String>,
            slots: Vec<String>,
            plain_incoming: String,
        }
        let mut plans: Vec<Plan> = Vec::new();
        for c in carried {
            match scope.vals.get(&c.incoming).cloned() {
                Some(v) => {
                    let slots: Vec<String> = v.slots.iter().map(|_| self.fresh()).collect();
                    inner.vals.insert(
                        c.dest.clone(),
                        Val {
                            name: v.name.clone(),
                            slots: slots.clone(),
                        },
                    );
                    plans.push(Plan {
                        dest: c.dest.clone(),
                        incoming: v.slots.clone(),
                        struct_name: Some(v.name),
                        slots,
                        plain_incoming: String::new(),
                    });
                }
                None => {
                    let pi = c.incoming.clone();
                    // The loop variable is a plain value inside the loop.
                    inner.vals.remove(&c.dest);
                    plans.push(Plan {
                        dest: c.dest.clone(),
                        incoming: Vec::new(),
                        struct_name: None,
                        slots: Vec::new(),
                        plain_incoming: pi,
                    });
                }
            }
        }
        // Each iteration starts from what the previous one left in the box.
        let mut new_cond_insts = Vec::new();
        for p in pins {
            self.reload(&p.local, &p.struct_name, &p.handle, &mut inner, &mut new_cond_insts);
        }
        new_cond_insts.extend(self.list(cond_insts, &mut inner));
        let cond = self.plain(cond, &mut inner, &mut Vec::new());
        let mut new_body = self.list(body, &mut inner);
        let mut new_carried = Vec::new();
        for (c, plan) in carried.iter().zip(plans.iter()) {
            match &plan.struct_name {
                Some(sn) => {
                    let upd = self.slots_of(&c.updated, sn, &mut inner, &mut new_body);
                    for ((d, i), u) in plan.slots.iter().zip(plan.incoming.iter()).zip(upd.iter()) {
                        new_carried.push(WhileCarry {
                            dest: d.clone(),
                            incoming: i.clone(),
                            updated: u.clone(),
                        });
                    }
                }
                None => {
                    let upd = self.plain_in_body(&c.updated, &mut inner, &mut new_body);
                    new_carried.push(WhileCarry {
                        dest: plan.dest.clone(),
                        incoming: plan.plain_incoming.clone(),
                        updated: upd,
                    });
                }
            }
        }
        out.push(IrInst::While {
            cond_insts: new_cond_insts,
            cond,
            body: new_body,
            carried: new_carried,
        });
        for plan in plans {
            if let Some(sn) = plan.struct_name {
                scope.vals.insert(
                    plan.dest,
                    Val {
                        name: sn,
                        slots: plan.slots,
                    },
                );
            }
        }
    }
}

/// Folds one arm of a `Switch` into the struct the merge carries: a scalarised value with no box
/// yet (so the box `plain_in_body` makes is the arm's own), of the same struct as the other arms.
/// An arm that ends in `Return`, and the empty default of an exhaustive `match`, never reach the
/// merge.
/// The values an `Aggregate` of their own struct takes some field from: the lowering of a field
/// write, which leaves the box of the old value behind.
fn rebuilt_values(insts: &[IrInst]) -> HashMap<String, String> {
    fn go(insts: &[IrInst], fields_of: &mut HashMap<String, (String, String)>, found: &mut HashMap<String, String>) {
        for inst in insts {
            match inst {
                IrInst::Extract { dest, base, struct_name, .. } => {
                    fields_of.insert(dest.clone(), (base.clone(), struct_name.clone()));
                }
                IrInst::Aggregate { struct_name, fields, .. } => {
                    for (base, sn) in fields.iter().filter_map(|f| fields_of.get(f)) {
                        if sn == struct_name {
                            found.insert(base.clone(), sn.clone());
                        }
                    }
                }
                IrInst::If { then_body, else_body, .. } => {
                    go(then_body, fields_of, found);
                    go(else_body, fields_of, found);
                }
                IrInst::While { cond_insts, body, .. } => {
                    go(cond_insts, fields_of, found);
                    go(body, fields_of, found);
                }
                IrInst::Switch { arms, default_body, .. } => {
                    arms.iter().for_each(|a| go(&a.body, fields_of, found));
                    go(default_body, fields_of, found);
                }
                _ => {}
            }
        }
    }
    let mut found = HashMap::new();
    go(insts, &mut HashMap::new(), &mut found);
    found
}

/// Removes the top-level `sal_struct_free_box(value)` of an arm: the box goes with the value.
fn drop_shell_release(body: &mut Vec<IrInst>, value: &str) {
    body.retain(|i| {
        !matches!(i, IrInst::Call { func, args, .. } if func == "sal_struct_free_box" && args.len() == 1 && args[0] == value)
    });
}

/// The arm releases the shell of the box it hands over (`sal_struct_free_box(value)`).
fn releases_shell(body: &[IrInst], value: &str) -> bool {
    body.iter().any(|i| {
        matches!(i, IrInst::Call { func, args, .. } if func == "sal_struct_free_box" && args.len() == 1 && args[0] == value)
    })
}

fn merge_switch_arm(acc: Option<Option<String>>, value: &str, sc: &Scope, body: &[IrInst]) -> Option<Option<String>> {
    let acc = acc?;
    // The `0` of an empty default is the arm an exhaustive `match` never takes.
    if matches!(body.last(), Some(IrInst::Return { .. })) || (body.is_empty() && value == "0") {
        return Some(acc);
    }
    let v = sc.vals.get(value)?;
    if sc.boxed.contains_key(value) || acc.as_ref().is_some_and(|sn| *sn != v.name) {
        return None;
    }
    Some(Some(v.name.clone()))
}
