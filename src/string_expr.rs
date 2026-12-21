use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::{BinOp, EnumDef, Expr, Item, Param, Program, StructDef, Type};
use crate::span::Span;
use crate::infer::InferOutput;
use crate::layout::{collect_enum_defs, collect_layout_structs};

/// Types infer recorded per expression span, plus the nominal structs/enums the
/// lowering needs for `.field` and variants. `+` on strings is decided by the
/// type of the left operand as infer saw it, never by the syntax of the operands.
#[derive(Clone, Debug, Default)]
pub struct StringEnv {
    /// `(span.start, span.end)` -> type, from `ExprTypeEntry`.
    pub types: Rc<HashMap<(u32, u32), Type>>,
    pub structs: Rc<HashMap<String, StructDef>>,
    pub enums: Rc<HashMap<String, EnumDef>>,
    /// Local/param names bound to a struct type (for `.field` lowering).
    pub struct_types: HashMap<String, String>,
    /// Locals bound to a lambda (`f = x => body`): parameter and body, inlined at calls.
    pub lambdas: HashMap<String, (String, Expr)>,
    /// User functions whose return type is a nominal struct (for assign/init typing).
    pub fn_struct_rets: Rc<HashMap<String, String>>,
    /// The subset of `fn_struct_rets` whose declared result is a reference (`-> &P`): the
    /// result borrows from an argument, so the caller's local does not own the struct.
    pub fn_ref_rets: Rc<HashSet<String>>,
    /// User functions that return a mutable reference forwarded from a container slot.
    pub fn_cell_rets: Rc<HashSet<String>>,
    /// User functions that return `Tensor[…]` (for IR shape on call results).
    pub fn_tensor_rets: Rc<HashMap<String, Type>>,
    /// Scalarised signature of every function in the graph (see `scalarize`).
    pub fn_sigs: Rc<HashMap<String, crate::scalarize::FnSig>>,
    /// Name of the binding an `x = x + ...` chain accumulates into, while its
    /// left spine is being lowered.
    pub accumulate: Option<String>,
    pub protocol_calls: Rc<HashMap<(u32, u32), (String, String, u32)>>,
    pub any_coercions: Rc<HashMap<(u32, u32), (String, String)>>,
    /// Boxes made for a borrowed `&T` passed as `&any[P]`, still to release: the call that
    /// takes them frees their shell (`sal_any_free_shell`) and leaves the value to its owner.
    pub any_shells: Vec<String>,
    pub protocols: Rc<HashMap<String, crate::ast::ProtocolDef>>,
    /// Struct and enum variant constructors across the module graph (`P(…)`, `V(…)` with fields).
    pub ctor_names: Rc<HashSet<String>>,
    /// Parameter indices a function returns as a branch-tail value (see `ir::returns_param_map`).
    pub returns_param: Rc<HashMap<String, Vec<usize>>>,
    /// Module constants visible while lowering this function, after qualify.
    pub consts: Rc<HashMap<String, crate::consteval::ConstValue>>,
}


/// True only when a function result is structurally forwarded from a mutable container slot.
/// The call site's inferred result type is checked separately before using the cell ABI.
fn expr_returns_cell_handle(expr: &Expr, cell_fns: &HashSet<String>) -> bool {
    fn slot_call(expr: &Expr, cell_fns: &HashSet<String>) -> bool {
        let Expr::Call { func, args, .. } = expr else { return false };
        let Expr::Ident { name, .. } = func.as_ref() else { return false };
        match name.as_str() {
            "list_get" => matches!(args.first(), Some(Expr::Unary { op: crate::ast::UnOp::RefMut, .. })),
            "list_option_get_mut" | "dict_at_mut" | "$dict_nested_slot" | "mutex_enter" => true,
            _ => cell_fns.contains(name),
        }
    }
    match expr {
        Expr::Call { .. } => slot_call(expr, cell_fns),
        Expr::Unary { op: crate::ast::UnOp::RefMut, expr: inner, .. } => match inner.as_ref() {
            Expr::Field { base, .. } => slot_call(base, cell_fns),
            _ => slot_call(inner, cell_fns),
        },
        Expr::Block(block) => block.tail.as_deref().is_some_and(|tail| expr_returns_cell_handle(tail, cell_fns)),
        Expr::If { then_block, elsifs, else_block, .. } => {
            let then_returns = then_block.tail.as_deref().is_some_and(|tail| expr_returns_cell_handle(tail, cell_fns));
            let elsifs_return = elsifs.iter().all(|branch| branch.body.tail.as_deref().is_some_and(|tail| expr_returns_cell_handle(tail, cell_fns)));
            let else_returns = else_block.as_ref().is_some_and(|block| block.tail.as_deref().is_some_and(|tail| expr_returns_cell_handle(tail, cell_fns)));
            then_returns && elsifs_return && else_returns
        }
        Expr::Match { arms, .. } => !arms.is_empty() && arms.iter().all(|arm| expr_returns_cell_handle(&arm.body, cell_fns)),
        Expr::Try { expr, .. } => expr_returns_cell_handle(expr, cell_fns),
        _ => false,
    }
}

fn peel_ref_type(ty: &Type) -> &Type {
    match ty {
        Type::Ref { inner, .. } => peel_ref_type(inner),
        other => other,
    }
}

impl StringEnv {
    /// Struct defs and struct-returning fns from every module in a linked graph.
    pub fn from_module_graph(progs: &[&Program]) -> Self {
        crate::scalarize::note_ref_returned(progs);
        let mut structs = HashMap::new();
        let mut fn_struct_rets = HashMap::new();
        let mut struct_ret_candidates: Vec<(String, String)> = Vec::new();
        let mut fn_ref_rets = HashSet::new();
        let mut fn_tensor_rets = HashMap::new();
        let mut enums = HashMap::new();
        let mut protocols = HashMap::new();
        for prog in progs {
            for (k, v) in collect_layout_structs(prog) {
                structs.entry(k).or_insert(v);
            }
            for (k, v) in collect_enum_defs(prog) {
                enums.entry(k).or_insert(v);
            }
            for item in &prog.items {
                if let Item::Protocol(p) = item {
                    protocols.insert(p.name.clone(), p.clone());
                }
                if let Item::Fn(f) = item {
                    let ret = peel_ref_type(&f.ret);
                    if matches!(f.ret, Type::Ref { .. }) {
                        fn_ref_rets.insert(f.name.clone());
                    }
                    // Checked once every module's structs are known (below): the struct may
                    // be defined by a module that comes later in the graph.
                    if let Type::Named { name, args, .. } = ret {
                        if args.is_empty() {
                            struct_ret_candidates.push((f.name.clone(), name.clone()));
                        }
                    }
                    if let Type::Tensor { .. } = ret {
                        fn_tensor_rets.insert(f.name.clone(), ret.clone());
                    }
                }
            }
        }
        for (f, sn) in struct_ret_candidates {
            if structs.contains_key(&sn) {
                fn_struct_rets.insert(f, sn);
            }
        }
        let fn_sigs = crate::scalarize::sigs_for_programs(progs, &structs);
        let mut fn_cell_rets = HashSet::new();
        // A function that returns a mutable reference to a cell-backed value from a
        // cell-backed parameter must keep the caller's cell alive across the call.
        // Looking only at the syntactic tail misses aliases such as:
        //   slot = &mut self.slot
        //   &mut slot.value
        // and explicit return statements. The signature and borrow-source contract
        // are sufficient to identify this ABI independently of the local alias path.
        for prog in progs {
            for item in &prog.items {
                let Item::Fn(f) = item else { continue };
                let Some(param) = crate::borrowck::ref_return_param(f) else { continue };
                let returns_cell = matches!(&f.ret, Type::Ref { mutable: true, inner, .. }
                    if crate::scalarize::is_cell_type(inner, &structs));
                let takes_cell = fn_sigs.get(&f.name)
                    .and_then(|sig| sig.cell.get(param))
                    .copied()
                    .unwrap_or(false);
                if returns_cell && takes_cell {
                    fn_cell_rets.insert(f.name.clone());
                }
            }
        }
        loop {
            let before = fn_cell_rets.len();
            for prog in progs {
                for item in &prog.items {
                    if let Item::Fn(f) = item {
                        if f.body.tail.as_deref().is_some_and(|tail| {
                            expr_returns_cell_handle(tail, &fn_cell_rets)
                        }) {
                            fn_cell_rets.insert(f.name.clone());
                        }
                    }
                }
            }
            if fn_cell_rets.len() == before {
                break;
            }
        }
        let mut returns_param = HashMap::new();
        for prog in progs {
            returns_param.extend(crate::ir::returns_param_map(prog));
        }
        let mut ctor_names = HashSet::new();
        for prog in progs {
            for item in &prog.items {
                match item {
                    Item::Struct(s) => {
                        ctor_names.insert(s.name.clone());
                    }
                    Item::Enum(e) => {
                        for v in &e.variants {
                            if !v.fields.is_empty() {
                                ctor_names.insert(v.name.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Self {
            types: Rc::new(HashMap::new()),
            fn_sigs: Rc::new(fn_sigs),
            structs: Rc::new(structs),
            enums: Rc::new(enums),
            struct_types: HashMap::new(),
            lambdas: HashMap::new(),
            fn_struct_rets: Rc::new(fn_struct_rets),
            fn_ref_rets: Rc::new(fn_ref_rets),
            fn_cell_rets: Rc::new(fn_cell_rets),
            fn_tensor_rets: Rc::new(fn_tensor_rets),
            accumulate: None,
            protocol_calls: Rc::new(HashMap::new()),
            any_coercions: Rc::new(HashMap::new()),
            any_shells: Vec::new(),
            protocols: Rc::new(protocols),
            ctor_names: Rc::new(ctor_names),
            returns_param: Rc::new(returns_param),
            consts: Rc::new(HashMap::new()),
        }
    }

    pub fn from_program(prog: &Program) -> Self {
        Self::from_module_graph(&[prog])
    }

    /// Attach the expression types infer produced for this program.
    pub fn with_infer(mut self, out: &InferOutput) -> Self {
        let mut map = HashMap::new();
        for (_, entries) in &out.expr_types_by_fn {
            for e in entries {
                map.insert((e.span_start, e.span_end), e.ty.clone());
            }
        }
        self.types = Rc::new(map);
        self.protocol_calls = Rc::new(out.protocol_calls.clone());
        self.any_coercions = Rc::new(out.any_coercions.clone());
        self.consts = Rc::new(out.consts.clone());
        self
    }

    pub fn protocol_call(&self, span: Span) -> Option<(String, String, u32)> {
        self.protocol_calls.get(&(span.start, span.end)).cloned()
    }

    pub fn any_coercion(&self, span: Span) -> Option<(String, String)> {
        self.any_coercions.get(&(span.start, span.end)).cloned()
    }

    /// Types from `infer_program`, or none when the program does not type.
    pub fn from_program_inferred(prog: &Program) -> Self {
        let env = Self::from_program(prog);
        match crate::infer::infer_program(prog) {
            Ok(out) => env.with_infer(&out),
            Err(_) => env,
        }
    }

    pub fn seed_params(&mut self, params: &[Param]) {
        for p in params {
            self.note_struct_binding(&p.name, &p.ty);
        }
    }

    /// Track the struct type of a binding: the declared type wins, else the initializer.
    pub fn note_init(&mut self, name: &str, declared: Option<&Type>, init: &Expr) {
        if let Some(ty) = declared {
            self.note_struct_binding(name, ty);
        } else if let Some(sn) = struct_name_from_init(init, self) {
            self.struct_types.insert(name.to_string(), sn);
        } else if let Expr::Ident { name: src, .. } = init {
            if let Some(sn) = self.struct_types.get(src).cloned() {
                self.struct_types.insert(name.to_string(), sn);
            }
        } else if let Some(ty) = self.expr_type(init).cloned() {
            if let Some(sn) = self.struct_name_for_type(&ty) {
                self.struct_types.insert(name.to_string(), sn);
            }
        }
    }

    pub fn note_struct_binding(&mut self, name: &str, ty: &Type) {
        if let Some(sn) = self.struct_name_for_type(ty) {
            self.struct_types.insert(name.to_string(), sn);
        }
    }

    pub fn expr_type(&self, e: &Expr) -> Option<&Type> {
        let sp = e.span();
        self.types.get(&(sp.start, sp.end))
    }

    /// Resolve a struct type, including a generic application, to the concrete layout
    /// emitted by monomorphization. Fall back to the generic definition for field shape only.
    pub fn struct_name_for_type(&self, ty: &Type) -> Option<String> {
        let ty = peel_ref_type(ty);
        let (name, args, qual) = match ty {
            Type::Named { name, args, .. } => (name.as_str(), args.as_slice(), None),
            Type::Qualified { qual, name, args, .. } => (name.as_str(), args.as_slice(), Some(qual.as_str())),
            _ => return None,
        };
        if !args.is_empty() {
            let instance = crate::specialize::mangled_name(name, args);
            if self.structs.contains_key(&instance) {
                return Some(instance);
            }
            if let Some(qual) = qual {
                let qualified = format!("{qual}_{name}");
                let instance = crate::specialize::mangled_name(&qualified, args);
                if self.structs.contains_key(&instance) {
                    return Some(instance);
                }
                if self.structs.contains_key(&qualified) {
                    return Some(qualified);
                }
            }
        }
        self.structs.contains_key(name).then(|| name.to_string())
    }

    /// Resolve an enum type, including a generic application, to its monomorphized variant layout.
    pub fn enum_name_for_type(&self, ty: &Type) -> Option<String> {
        let ty = peel_ref_type(ty);
        let (name, args, qual) = match ty {
            Type::Named { name, args, .. } => (name.as_str(), args.as_slice(), None),
            Type::Qualified { qual, name, args, .. } => (name.as_str(), args.as_slice(), Some(qual.as_str())),
            _ => return None,
        };
        if !args.is_empty() {
            let instance = crate::specialize::mangled_name(name, args);
            if self.enums.get(&instance).is_some_and(|e| e.type_params.is_empty()) {
                return Some(instance);
            }
            if let Some(qual) = qual {
                let qualified = format!("{qual}_{name}");
                let instance = crate::specialize::mangled_name(&qualified, args);
                if self.enums.get(&instance).is_some_and(|e| e.type_params.is_empty()) {
                    return Some(instance);
                }
            }
        }
        if self.enums.contains_key(name) {
            return Some(name.to_string());
        }
        self.enums.iter()
            .find(|(candidate, e)| !e.type_params.is_empty() && name.starts_with(&format!("{candidate}__")))
            .map(|(candidate, _)| candidate.clone())
    }


    pub fn expr_is_float(&self, e: &Expr) -> bool {
        matches!(self.expr_type(e), Some(Type::Named { name, args, .. }) if args.is_empty() && name == "Float")
    }

    pub fn expr_is_string(&self, e: &Expr) -> bool {
        self.expr_type(e).map(is_string_type).unwrap_or(false)
    }

    /// `+` whose left operand is a `String`: concatenation.
    pub fn add_is_string_concat(&self, e: &Expr) -> bool {
        match e {
            Expr::Binary {
                op: BinOp::Add,
                left,
                ..
            } => self.expr_is_string(left),
            _ => false,
        }
    }

    /// The type infer recorded for `e` is a reference (`&T` / `&mut T`).
    pub fn expr_is_ref(&self, e: &Expr) -> bool {
        matches!(self.expr_type(e), Some(Type::Ref { .. }))
    }

    /// The leaves of the left spine of the string `+` chain `e`, in evaluation order
    /// (`((a + b) + c)` -> `a`, `b`, `c`), with adjacent plain literals folded into one
    /// (SPEC «Expresiones»). A `+` on the right is one leaf: its own chain.
    pub fn string_chain_leaves<'a>(&self, e: &'a Expr) -> Vec<ChainLeaf<'a>> {
        let mut spine = Vec::new();
        let mut cur = e;
        while let Expr::Binary { op: BinOp::Add, left, right, .. } = cur {
            if !self.add_is_string_concat(cur) {
                break;
            }
            spine.push(right.as_ref());
            cur = left.as_ref();
        }
        spine.push(cur);
        spine.reverse();
        let mut out: Vec<ChainLeaf<'a>> = Vec::new();
        for leaf in spine {
            let lit = match leaf {
                Expr::String { value, parts, .. } if parts.is_empty() => Some(value),
                _ => None,
            };
            if let (Some(v), Some(prev)) = (lit, out.last_mut()) {
                if let Some(merged) = prev.literal_text() {
                    let span = prev.span();
                    *prev = ChainLeaf::Lit(Expr::String {
                        value: format!("{merged}{v}"),
                        parts: Vec::new(),
                        span: Span::merge(span, leaf.span()),
                    });
                    continue;
                }
            }
            out.push(ChainLeaf::Expr(leaf));
        }
        out
    }
}

/// One leaf of a string `+` chain: an operand of the source, or literals folded together.
#[derive(Debug)]
pub enum ChainLeaf<'a> {
    Expr(&'a Expr),
    Lit(Expr),
}

impl ChainLeaf<'_> {
    pub fn expr(&self) -> &Expr {
        match self {
            ChainLeaf::Expr(e) => e,
            ChainLeaf::Lit(e) => e,
        }
    }

    fn literal_text(&self) -> Option<String> {
        match self.expr() {
            Expr::String { value, parts, .. } if parts.is_empty() => Some(value.clone()),
            _ => None,
        }
    }

    fn span(&self) -> Span {
        self.expr().span()
    }
}

/// `x = x + …` accumulates into `x` (SPEC «Expresiones»): `x` is the leftmost leaf of the
/// `+` chain and is not a reference (`leaf_is_ref` says what infer recorded). The assignment
/// moves `x` into the `+`, so the lowering may reuse its block; through a reference it is a
/// plain concatenation that binds `x` to a new `String`.
pub fn accumulates_into(target: &str, value: &Expr, leaf_is_ref: impl Fn(&Expr) -> bool) -> bool {
    matches!(value, Expr::Binary { op: BinOp::Add, .. })
        && matches!(add_chain_leftmost(value), leaf @ Expr::Ident { name, .. } if name == target && !leaf_is_ref(leaf))
}

pub(crate) fn struct_name_from_init(init: &Expr, env: &StringEnv) -> Option<String> {
    if let Some(ty) = env.expr_type(init) {
        if let Some(sn) = env.struct_name_for_type(ty) {
            return Some(sn);
        }
    }
    match init {
        Expr::Call { func, args, .. } => {
            if let Expr::Ident { name, .. } = func.as_ref() {
                if env.structs.contains_key(name) && !args.is_empty() {
                    return Some(name.clone());
                }
                if let Some(sn) = env.fn_struct_rets.get(name) {
                    return Some(sn.clone());
                }
            }
            None
        }
        _ => None,
    }
}
/// Leftmost leaf of a `+` chain: `((a + b) + c)` -> `a`.
pub fn add_chain_leftmost(e: &Expr) -> &Expr {
    match e {
        Expr::Binary {
            op: BinOp::Add,
            left,
            ..
        } => add_chain_leftmost(left),
        _ => e,
    }
}

/// Runtime builtins that return a fresh heap `String` nobody else owns. Used to
/// free the right operand of `+` after it has been copied into the result.
/// `str_from_int` is a pure cast and user functions may return borrowed
/// handles, so neither is here.
pub fn call_allocates_fresh_string(name: &str) -> bool {
    matches!(
        name,
        "int_to_str"
            | "char_to_str"
            | "str_slice"
            | "strdup"
            | "read_file"
            | "f64_bits_to_str"
            | "bytes_to_str"
            | "argv"
            | "getenv"
    )
}

/// A left operand that is itself a fresh-string call is a temporary the first
/// `str_concat` of a chain copies from and must release.
pub fn add_left_is_fresh_call(left: &Expr) -> bool {
    match left {
        Expr::Call { func, .. } => {
            matches!(func.as_ref(), Expr::Ident { name, .. } if call_allocates_fresh_string(name))
        }
        _ => false,
    }
}

/// The right operand of a string `+` is a temporary this expression owns.
pub fn add_right_is_fresh_temp(right: &Expr, env: &StringEnv) -> bool {
    match right {
        Expr::Binary { op: BinOp::Add, .. } => env.add_is_string_concat(right),
        Expr::Call { func, .. } => {
            if let Expr::Ident { name, .. } = func.as_ref() {
                call_allocates_fresh_string(name)
            } else {
                false
            }
        }
        _ => false,
    }
}

pub fn is_string_type(t: &Type) -> bool {
    let mut t = t;
    while let Type::Ref { inner, .. } = t {
        t = inner;
    }
    matches!(t, Type::Named { name, .. } if name == "String")
}


#[cfg(test)]
mod generic_struct_name_resolution_tests {
    use super::*;

    #[test]
    fn resolves_generic_applications_to_monomorphized_layouts() {
        let program = crate::parser::parse(
            "struct Box[T]\n    value: T\nstruct Box__Int\n    value: Int\nenum Maybe[T]\n    Some(T)\n    None\nenum Maybe__Int\n    Some(Int)\n    None\n",
        ).unwrap();
        let env = StringEnv::from_program(&program);
        let int = Type::Named { name: "Int".into(), args: vec![], span: Span::default() };
        let boxed = Type::Named { name: "Box".into(), args: vec![int.clone()], span: Span::default() };
        let maybe = Type::Named { name: "Maybe".into(), args: vec![int], span: Span::default() };
        assert_eq!(env.struct_name_for_type(&boxed).as_deref(), Some("Box__Int"));
        assert_eq!(env.enum_name_for_type(&maybe).as_deref(), Some("Maybe__Int"));
    }
}
