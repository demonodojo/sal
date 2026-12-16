//! Scope-end `free` insertion for owned `String` locals.
//!
//! Runs on the checked AST right before lowering. A local is dropped when it
//! is bound once (`let` or first assignment) to a fresh heap string, is never reassigned (except
//! the in-place `x = x + …`) and never escapes: it is only read by borrowing
//! builtins and by `+`. `str_as_int(s)` only reads `s` (SPEC «Frontera de asas»):
//! the handle it returns owns nothing and the String is released in its scope.
//! Everything else keeps the old behaviour (no free), so handle-typed code
//! (`vec_push`, user calls) stays sound.
//!
//! Frees go at the end of the block that declares the local and before every
//! `return` in its scope. A block value is bound to a temporary first so the
//! free runs after the value is computed.

use std::collections::{HashMap, HashSet};

use crate::ast::*;
use crate::span::Span;

/// Variant name -> per-field "may own heap memory" flags (a field typed `Int`,
/// `Float` or `Bool` is Copy; anything else, including a type parameter, may not be).
type Variants = HashMap<String, Vec<bool>>;

/// Per user fn, per parameter: the fn only reads it (never lets it escape), so a caller
/// keeps ownership of a value passed there.
type ReadOnly = HashMap<String, Vec<bool>>;

thread_local! {
    /// Per fn of the last `insert_drops`, the locals the pass releases itself or binds to hand a
    /// value out (`__retN`): the struct tail of the lowering leaves them alone.
    static RELEASED: std::cell::RefCell<HashMap<String, HashSet<String>>> = std::cell::RefCell::new(HashMap::new());
    /// The fn `insert_drops` is rewriting (the key of `RELEASED`).
    static CUR_FN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Structs with drop glue (`drop.<S>`), set by the lowering before `insert_drops`.
    static GLUE_STRUCTS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Structs with `Drop` (subplan 20): their locals are released here, with the other locals
    /// of the scope and in the same reverse order, since their `drop` is observable.
    static DROP_STRUCTS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Structs that have `Drop` or hold one in a field: a `Dict` of them releases its values.
    static DROP_HOLDERS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Type of each expression by span (from the inference, `StringEnv::types`).
    static EXPR_TYPES: std::cell::RefCell<HashMap<(u32, u32), Type>> = std::cell::RefCell::new(HashMap::new());
    /// The descriptor of each ownable struct (`ir::struct_desc`), for copies released at scope end.
    static STRUCT_DESC: std::cell::RefCell<HashMap<String, String>> = std::cell::RefCell::new(HashMap::new());
    /// `Copy` structs kept in slots (`ir::copy_value_struct`): `x.clone()` of one reads its fields
    /// into a new value, with no box to release.
    static COPY_VALUE_STRUCTS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Field name and type of every struct, so a borrowed field can be copied when it takes ownership.
    static FIELDS: std::cell::RefCell<HashMap<String, Vec<(String, Type)>>> = std::cell::RefCell::new(HashMap::new());
    /// Structs a list can own (see `ir::struct_desc`): name -> the class of each field.
    static OWNABLE: std::cell::RefCell<HashMap<String, Vec<FieldOwn>>> = std::cell::RefCell::new(HashMap::new());
    /// Names of the enum types of the program (a `List[E]` of them owns its boxes).
    static ENUM_TYPES: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Variant constructor names (`Some`, `None`, …). A call of one owns its payload.
    static VARIANT_CTORS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// User fns whose `String` result is always fresh: the caller owns it (see `owned_return_fns`).
    static OWNED_FNS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Per user fn, which parameters are references (`&T`/`&mut T`): a temporary passed there is
    /// still the caller's to release.
    static REF_PARAMS: std::cell::RefCell<HashMap<String, Vec<bool>>> = std::cell::RefCell::new(HashMap::new());
    /// User fns whose enum result is built by the fn on every path: the caller owns the box.
    /// A fn that hands back a borrowed enum (a reference parameter or its field) is not one.
    static FRESH_ENUM_FNS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// The fns `fresh_enum_return_fns` still holds while it reads the bodies.
    static FRESH_ENUM_SEED: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// User fns that return a by-value parameter (`fn same[T](x: T) -> T`) -> the indices of
    /// those parameters. Given a fresh temporary, the result is that same fresh temporary.
    static PASSTHRU_FNS: std::cell::RefCell<HashMap<String, Vec<usize>>> = std::cell::RefCell::new(HashMap::new());
    /// Spans of the calls to a pass-through fn whose argument is a fresh local the call
    /// consumes (`same(s)` with `s = d"…"`): their result is that local's block, owned.
    static PASSTHRU_CALLS: std::cell::RefCell<HashSet<(u32, u32)>> = std::cell::RefCell::new(HashSet::new());
    /// Every struct name of the program (constructor calls).
    static STRUCT_NAMES: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Locals passed to `list_push_share`: the list borrows the element, so a later
    /// `list_get` is the same pointer and the list must not be released with `list_free`.
    static SHARED_LISTS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Names of the user fns (of the program and of the modules it calls). A container one
    /// returns by value is moved to the caller (SPEC «Memoria»): the caller owns and releases it.
    static USER_FNS: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
    /// Frames (a `frame` item, or a struct with a `Tensor` field): their constructor does not
    /// move its columns (SPEC «Memoria»), so the columns stay their locals' to release.
    static FRAMES: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
}

fn is_frame_ctor(name: &str) -> bool {
    FRAMES.with(|f| f.borrow().contains(name))
}

/// The release of the container a user fn returns by value, from the type of the call.
fn user_call_kind(name: &str, call: &Expr) -> Option<&'static str> {
    if !USER_FNS.with(|f| f.borrow().contains(name)) {
        return None;
    }
    // A user fn that builds an enum on every path hands the caller a fresh box (a unit tag,
    // which `sal_enum_free` ignores). One that returns a borrowed enum would be an alias: it
    // is not released.
    let fresh_enum = FRESH_ENUM_FNS.with(|f| f.borrow().contains(name));
    match type_at(call)? {
        Type::Named { name: ty, .. } => match ty.as_str() {
            "List" => Some("list_free"),
            "Dict" => Some("dict_free"),
            "Bytes" => Some("bytes_free"),
            _ if is_ownable_enum(&ty) && fresh_enum => Some("enum_free"),
            _ => None,
        },
        // A tensor a user fn returns by value is the caller's (SPEC «Memoria»): a borrowed
        // parameter cannot be handed back, so it is a buffer the callee allocated or was given.
        Type::Tensor { .. } => Some("tensor_free"),
        _ => None,
    }
}

/// The release of the payload `try f()` moves out of the box `f` built (`retk:`/`tryk:` in
/// selfhost/ir/drops.sal): a `String`, container or ownable enum by value.
fn try_payload_kind(init: &Expr, inner: &Expr) -> Option<(&'static str, bool)> {
    let Expr::Call { func, .. } = inner else { return None };
    let Expr::Ident { name, .. } = func.as_ref() else { return None };
    if !matches!(user_call_kind(name, inner), Some("enum_free")) {
        return None;
    }
    if !matches!(type_at(inner)?, Type::Named { name: ty, .. } if ty == "Option" || ty == "Result") {
        return None;
    }
    let kind = match type_at(init)? {
        Type::Named { name: ty, .. } => match ty.as_str() {
            "String" => "free",
            "List" => "list_free",
            "Dict" => "dict_free",
            "Bytes" => "bytes_free",
            _ if is_ownable_enum(&ty) => "enum_free",
            _ => return None,
        },
        _ => return None,
    };
    Some((kind, false))
}

/// The release of what `t.join()` hands back: the value `f` returned on the thread.
fn joined_kind(call: &Expr) -> Option<&'static str> {
    match type_at(call)? {
        Type::Named { name: ty, .. } => match ty.as_str() {
            "String" => Some("free"),
            "List" => Some("list_free"),
            "Dict" => Some("dict_free"),
            "Bytes" => Some("bytes_free"),
            "Thread" => Some("thread_free"),
            "Semaphore" => Some("sem_free"),
            "Mutex" => Some("mutex_free"),
            "Channel" => Some("chan_free"),
            _ if is_ownable_enum(&ty) => Some("enum_free"),
            _ => None,
        },
        _ => None,
    }
}

fn collect_enum_types(enums: &HashMap<String, EnumDef>) {
    let set = enums.keys().cloned().collect::<HashSet<String>>();
    let ctors = enums
        .values()
        .flat_map(|e| e.variants.iter().map(|v| v.name.clone()))
        .collect::<HashSet<String>>();
    ENUM_TYPES.with(|f| *f.borrow_mut() = set);
    VARIANT_CTORS.with(|f| *f.borrow_mut() = ctors);
}

fn is_variant_ctor(name: &str) -> bool {
    VARIANT_CTORS.with(|f| f.borrow().contains(name))
}

fn is_enum_type(name: &str) -> bool {
    ENUM_TYPES.with(|f| f.borrow().contains(name))
}

/// Every return of the fn (and its tail) builds the enum: a variant constructor, a bare
/// unit variant, a `clone` or a call to another such fn, possibly under a `match` / `if`. Such a fn hands the caller a fresh box;
/// one that returns a borrowed enum (a reference parameter, a field read, a local) does not.
fn fresh_enum_return_fns(
    prog: &Program,
    callees: &[&FnDef],
    enums: &HashMap<String, EnumDef>,
) -> HashSet<String> {
    let has_fields: HashSet<String> = enums
        .values()
        .flat_map(|e| e.variants.iter().filter(|v| !v.fields.is_empty()).map(|v| v.name.clone()))
        .collect();
    let own = prog.items.iter().filter_map(|i| if let Item::Fn(f) = i { Some(f) } else { None });
    let fns: Vec<&FnDef> = own
        .chain(callees.iter().copied())
        .filter(|f| matches!(&f.ret, Type::Named { name, .. } if enums.contains_key(name)))
        .collect();
    // Greatest fixpoint: every fn that returns an enum starts in and is dropped when some path
    // hands out a box it did not build; a call to a fn still in builds one (`innermost(&base)`
    // of a recursive fn). A name stays when some fn with it passes.
    let mut set: HashSet<String> = fns.iter().map(|f| f.name.clone()).collect();
    loop {
        FRESH_ENUM_SEED.with(|s| *s.borrow_mut() = set.clone());
        let next: HashSet<String> =
            fns.iter().filter(|f| set.contains(&f.name) && enum_block_fresh(&f.body, &has_fields, &enum_value_params(f, enums))).map(|f| f.name.clone()).collect();
        if next == set {
            break;
        }
        set = next;
    }
    FRESH_ENUM_SEED.with(|s| s.borrow_mut().clear());
    set
}

/// The parameters that take an enum by value and that no nested block rebinds: the fn owns each
/// box (the caller moved it in), so handing one out gives the caller ownership (SPEC «Memoria»).
fn enum_value_params(f: &FnDef, enums: &HashMap<String, EnumDef>) -> HashSet<String> {
    f.params
        .iter()
        .filter(|p| matches!(&p.ty, Type::Named { name, .. } if enums.contains_key(name)))
        .filter(|p| binds_count(&f.body.stmts, &p.name) == 0 && nested_assigns_fresh(&f.body.stmts, &p.name, true))
        .map(|p| p.name.clone())
        .collect()
}

fn binds_count(stmts: &[Stmt], name: &str) -> usize {
    stmts
        .iter()
        .filter(|st| match st {
            Stmt::Let { name: n, .. } => n == name,
            Stmt::Assign { target: Expr::Ident { name: n, .. }, .. } => n == name,
            _ => false,
        })
        .count()
}

/// The body only `return`s (and ends in) a fresh enum construction, or a local it bound once to
/// one: `a = step(n)` … `a` hands the caller the box `step` built, as a fresh local does for a
/// `String` (`owned_block_string`). `fresh` holds the fresh locals of the enclosing blocks.
fn enum_block_fresh(b: &Block, has_fields: &HashSet<String>, fresh: &HashSet<String>) -> bool {
    let mut fresh = fresh.clone();
    for st in &b.stmts {
        match st {
            Stmt::Return { value: Some(v), .. } if !enum_expr_fresh(v, has_fields, &fresh) => return false,
            // What a loop returns from inside is a box built there, or a fresh local of this
            // block (no nested block binds it again).
            Stmt::While { body, .. } => {
                let mut returns = Vec::new();
                block_returns(body, &mut returns);
                if !returns.iter().all(|v| enum_expr_fresh(v, has_fields, &fresh)) {
                    return false;
                }
            }
            Stmt::Let { name, init: value, .. } | Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } => {
                // Bound once here and never in a nested block: the local holds that box until
                // it is handed out (a move elsewhere would make returning it `E_MOVED`).
                if enum_expr_fresh(value, has_fields, &fresh)
                    && binds_once(&b.stmts, name)
                    && nested_assigns_fresh(&b.stmts, name, false)
                {
                    fresh.insert(name.clone());
                } else {
                    fresh.remove(name);
                }
            }
            _ => {}
        }
    }
    match &b.tail {
        Some(t) => enum_expr_fresh(t, has_fields, &fresh),
        // Every path returned above.
        None => matches!(b.stmts.last(), Some(Stmt::Return { value: Some(_), .. })),
    }
}

fn enum_expr_fresh(e: &Expr, has_fields: &HashSet<String>, fresh: &HashSet<String>) -> bool {
    match e {
        // `x.clone()` (`enum_copy` by now) is a new box the caller owns (SPEC «Memoria»).
        Expr::Call { func, .. } => {
            matches!(func.as_ref(), Expr::Ident { name, .. } if has_fields.contains(name) || name == "enum_copy"
                || FRESH_ENUM_SEED.with(|s| s.borrow().contains(name)))
        }
        Expr::Ident { name, .. } => {
            fresh.contains(name) || (has_fields.get(name).is_none() && VARIANT_CTORS.with(|c| c.borrow().contains(name)))
        }
        Expr::Match { arms, .. } => arms.iter().all(|a| enum_expr_fresh(&a.body, has_fields, fresh)),
        Expr::If { then_block, elsifs, else_block, .. } => {
            enum_block_fresh(then_block, has_fields, fresh)
                && elsifs.iter().all(|a| enum_block_fresh(&a.body, has_fields, fresh))
                && else_block.as_ref().is_some_and(|b| enum_block_fresh(b, has_fields, fresh))
        }
        Expr::Block(b) => enum_block_fresh(b, has_fields, fresh),
        _ => false,
    }
}

/// `list_new[E]()` of a user enum: the list owns the boxes stored in it.
fn list_enum_arg(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, args, .. })] if args.is_empty() && is_enum_type(name))
}

/// `list_new[String]()`: the list owns its strings.
fn list_string_arg(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, args, .. })] if args.is_empty() && name == "String")
}

/// `list_new[String]()` written inline as an argument of a struct constructor: the struct
/// owns the list and its glue releases the strings, so the list is built owned (`+s`).
/// A list bound to a local first goes through `own_enum_list` instead.
pub(crate) fn own_inline_string_list(e: &Expr) -> Option<Expr> {
    let Expr::Call { func, type_args, .. } = e else {
        return None;
    };
    let Expr::Ident { name, span: fspan } = func.as_ref() else {
        return None;
    };
    if name != "list_new" || !list_string_arg(type_args) {
        return None;
    }
    let mut out = e.clone();
    if let Expr::Call { func, .. } = &mut out {
        *func = Box::new(Expr::Ident { name: "list_new_owned".into(), span: *fspan });
    }
    Some(out)
}

/// A variant constructor call `V(..)` builds a new box, and a unit variant `V` is a
/// tag: both are fresh values for a list to own (a box owns the fresh fields it was
/// built with, see `enum_owned_mask`).
fn is_fresh_variant_ctor(e: &Expr, variants: &Variants) -> bool {
    let has_fields = |name: &str| variants.get(name).is_some_and(|f| !f.is_empty());
    match e {
        Expr::Call { func, .. } => matches!(func.as_ref(), Expr::Ident { name, .. } if has_fields(name)),
        Expr::Ident { name, .. } => variants.get(name.as_str()).is_some_and(|f| f.is_empty()),
        _ => false,
    }
}

/// The class of a struct field for ownership: a Copy scalar, a String, an enum box, or a
/// struct box (see `ir::struct_desc`).
#[derive(Clone, Copy)]
enum FieldOwn {
    Scalar,
    Str,
    Enum,
    Struct,
}

/// The program's structs and enums, the imported ones included (as the lowering sees them).
fn collect_ownable(structs: &HashMap<String, StructDef>, enums: &HashMap<String, EnumDef>) {
    let mut m = HashMap::new();
    for sd in structs.values() {
        if crate::ir::struct_desc(&sd.name, &structs, &enums).is_none() {
            continue;
        }
        let kinds = sd
            .fields
            .iter()
            .map(|f| match &f.ty {
                _ if crate::string_expr::is_string_type(&f.ty) => FieldOwn::Str,
                Type::Named { name, .. } if enums.contains_key(name) => FieldOwn::Enum,
                Type::Named { name, .. } if structs.contains_key(name) => FieldOwn::Struct,
                _ => FieldOwn::Scalar,
            })
            .collect();
        m.insert(sd.name.clone(), kinds);
    }
    OWNABLE.with(|f| *f.borrow_mut() = m);
    let fields = structs
        .iter()
        .map(|(n, sd)| {
            (
                n.clone(),
                sd.fields.iter().map(|f| (f.name.clone(), f.ty.clone())).collect(),
            )
        })
        .collect();
    FIELDS.with(|f| *f.borrow_mut() = fields);
    let descs = structs
        .keys()
        .filter_map(|n| crate::ir::struct_desc(n, &structs, &enums).map(|d| (n.clone(), d)))
        .collect();
    STRUCT_DESC.with(|f| *f.borrow_mut() = descs);
    let copy_values = structs
        .keys()
        .filter(|n| {
            let named = Type::Named { name: (*n).clone(), args: vec![], span: Default::default() };
            crate::scalarize::agg_struct(&named, structs).as_deref() == Some(n.as_str())
                && crate::ownership::is_copy_type_ext(&named, structs)
        })
        .cloned()
        .collect();
    COPY_VALUE_STRUCTS.with(|f| *f.borrow_mut() = copy_values);
}

/// `list_get` borrows. Only an explicit `desc_copy` (inserted where the borrow takes
/// ownership) is a fresh struct box. `struct:<desc>` names the release.
fn struct_copy_kind(local: &str, init: &Expr) -> Option<&'static str> {
    let _ = local;
    let Expr::Call { func, args, .. } = init else {
        return None;
    };
    // `x.clone()` of a describable struct is a fresh box too (SPEC «Memoria»).
    if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "struct_clone") {
        let Some(Type::Named { name: sn, args: targs, .. }) = type_at(init) else {
            return None;
        };
        if !targs.is_empty() || !is_ownable_struct(&sn) || COPY_VALUE_STRUCTS.with(|c| c.borrow().contains(&sn)) {
            return None;
        }
        let desc = STRUCT_DESC.with(|t| t.borrow().get(&sn).cloned())?;
        return Some(Box::leak(format!("struct:{desc}").into_boxed_str()));
    }
    if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == "desc_copy") {
        return None;
    }
    let desc = match args.first() {
        Some(Expr::String { value, .. }) if value.starts_with('S') => value.clone(),
        _ => return None,
    };
    Some(Box::leak(format!("struct:{desc}").into_boxed_str()))
}

fn is_ownable_struct(name: &str) -> bool {
    OWNABLE.with(|f| f.borrow().contains_key(name))
}

/// The callee takes ownership of a describable struct's box (`list_push`, a ctor, …).
fn callee_transfers_struct_box(name: &str) -> bool {
    matches!(name, "list_push" | "list_set" | "dict_put") || is_ownable_struct(name)
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum ArgMove {
    Read,
    TransferBox,
    TakeFields,
}

/// `S(a, b, ..)` of a struct a list can own, whose String fields are fresh values, whose
/// enum fields are variant constructors and whose struct fields are fresh constructors:
/// the list that stores it owns the blocks, boxes and strings.
fn is_fresh_struct_ctor(e: &Expr, variants: &Variants) -> bool {
    let Expr::Call { func, args, .. } = e else {
        return false;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return false;
    };
    OWNABLE.with(|f| {
        f.borrow().get(name).is_some_and(|kinds| {
            kinds.len() == args.len()
                && kinds.iter().zip(args).all(|(k, a)| match k {
                    FieldOwn::Scalar => true,
                    FieldOwn::Str => is_fresh_value(a),
                    FieldOwn::Enum => is_fresh_variant_ctor(a, variants),
                    FieldOwn::Struct => is_fresh_struct_ctor(a, variants),
                })
        })
    })
}

/// Builtins that only read a `String` argument and whose own result does not alias it.
fn reads_string_arg(name: &str) -> bool {
    matches!(
        name,
        "str_len"
            | "strdup"
            | "str_eq"
            | "str_char"
            | "str_contains"
            | "str_index_of"
            | "str_index_from"
            | "str_skip"
            | "str_hash"
            | "str_to_f64_bits"
            // `str_as_int(s)` only reads `s`: a fresh temporary it is handed is bound to a local
            // and released at the end of the statement (SPEC «Frontera de asas»).
            | "str_as_int"
            | "print"
            | "print_str"
            | "eprint_str"
            | "write_file"
            | "mkdir_p"
            | "path_readable"
            | "regex_valid"
            | "getenv"
            | "str_slice"
            | "read_file"
            // `load(path)` reads the path, as `read_file` does.
            | "load"
    )
}

/// The key of `dict_put` / `dict_get` / `dict_has` / `dict_remove` is only read: the dict keeps
/// its own copy (SPEC «Memoria»: a `Dict` owns its `String` keys), so the caller still owns it.
fn reads_key_arg(name: &str, i: usize) -> bool {
    i == 1 && matches!(name, "dict_put" | "dict_get" | "dict_has" | "dict_remove")
}

/// A fresh string that is not a literal: a temporary somebody must release.
fn is_fresh_temp(e: &Expr) -> bool {
    !matches!(e, Expr::String { .. }) && (is_fresh_value(e) || is_owned_call(e) || is_passthru_fresh(e) || is_any_string_call(e))
}

/// `x.m(…)` with `x: any[P]` (or a reference to one) and a `String` result: the method hands
/// over a value the caller owns, as any `-> String` does (SPEC «Memoria»).
fn is_any_string_call(e: &Expr) -> bool {
    let Expr::Call { func, .. } = e else { return false };
    let Expr::Field { base, .. } = func.as_ref() else { return false };
    let ty_of = |x: &Expr| {
        let sp = x.span();
        EXPR_TYPES.with(|m| m.borrow().get(&(sp.start, sp.end)).cloned())
    };
    let mut bt = ty_of(base);
    while let Some(Type::Ref { inner, .. }) = bt {
        bt = Some(*inner);
    }
    matches!(&bt, Some(Type::Named { name, .. }) if name == "any")
        && ty_of(e).is_some_and(|t| crate::string_expr::is_string_type(&t))
}

/// `x.m(…)` with `x: any[P]` (or a reference to one): the release of the value the method
/// hands over by value, which the caller owns (SPEC «Memoria»), by its type.
fn any_call_kind(e: &Expr) -> Option<&'static str> {
    let Expr::Call { func, .. } = e else { return None };
    let Expr::Field { base, .. } = func.as_ref() else { return None };
    let sp = base.span();
    let mut bt = EXPR_TYPES.with(|m| m.borrow().get(&(sp.start, sp.end)).cloned());
    while let Some(Type::Ref { inner, .. }) = bt {
        bt = Some(*inner);
    }
    if !matches!(&bt, Some(Type::Named { name, .. }) if name == "any") {
        return None;
    }
    joined_kind(e).filter(|k| matches!(*k, "free" | "list_free" | "dict_free" | "bytes_free" | "enum_free"))
}

/// A call of a user fn that hands over a fresh `List`, `Dict` or `Bytes` (`user_call_kind`).
fn user_container_call(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. }
            if matches!(user_call_kind(name, e), Some("list_free" | "dict_free" | "bytes_free"))))
}

/// The first argument of a builtin that only reads a container (`xs.len()`, `d.get(k)`): a
/// temporary passed there is still the caller's to release.
fn reads_container_arg(name: &str, i: usize) -> bool {
    i == 0
        && matches!(
            name,
            "list_len" | "list_get" | "dict_len" | "dict_get" | "dict_has" | "dict_keys" | "dict_values"
                | "bytes_len" | "bytes_ptr" | "bytes_get_u8" | "bytes_get_u16" | "bytes_get_u32"
                | "bytes_get_i64" | "bytes_to_str" | "bytes_view"
        )
}

/// `Bytes.new(n)`, `bytes_view(..)`, `Bytes.view_mem(..)`: a fresh `Bytes` (a view is a header
/// of its own) the caller releases; read once (`Bytes.view_mem(p, n).to_str()`), it is a
/// temporary dropped after the statement, as in Rust.
fn is_fresh_bytes(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. }
            if matches!(name.as_str(), "bytes_new" | "bytes_view" | "bytes_view_mem")))
}

/// `same(<fresh temporary>)` where `same` returns that by-value parameter: the caller owns
/// the result, which is the argument it handed over.
fn is_passthru_fresh(e: &Expr) -> bool {
    let Expr::Call { func, args, .. } = e else {
        return false;
    };
    let Expr::Ident { name, .. } = func.as_ref() else {
        return false;
    };
    PASSTHRU_FNS.with(|m| {
        m.borrow()
            .get(name)
            .is_some_and(|idx| idx.iter().any(|&i| args.get(i).is_some_and(is_fresh_temp)))
    }) || PASSTHRU_CALLS.with(|c| {
        let sp = e.span();
        c.borrow().contains(&(sp.start, sp.end))
    })
}

/// Records the calls of `e` (and nested) to a pass-through fn whose by-value argument is a
/// fresh local of `fresh`: that local is moved into the call, the result is its block.
fn note_passthru_calls(e: &Expr, fresh: &HashSet<String>) {
    match e {
        Expr::Call { func, args, .. } => {
            if let Expr::Ident { name, .. } = func.as_ref() {
                let hit = PASSTHRU_FNS.with(|m| {
                    m.borrow().get(name).is_some_and(|idx| {
                        idx.iter().any(|&i| matches!(args.get(i), Some(Expr::Ident { name: a, .. }) if fresh.contains(a)))
                    })
                });
                if hit {
                    let sp = e.span();
                    PASSTHRU_CALLS.with(|c| c.borrow_mut().insert((sp.start, sp.end)));
                }
            }
            for a in args {
                note_passthru_calls(a, fresh);
            }
        }
        _ => {}
    }
}

/// A place: local, field of a place, or deref of a place (SPEC «Memoria» / Rust).
fn is_place(e: &Expr) -> bool {
    match e {
        Expr::Ident { .. } => true,
        Expr::Field { base, .. } => is_place(base),
        Expr::Unary {
            op: UnOp::Deref,
            expr,
            ..
        } => is_place(expr),
        _ => false,
    }
}

/// A call to a user fn whose `String` result the caller owns (see `owned_return_fns`).
/// Argument `i` of the user fn `name` is a reference parameter (`REF_PARAMS`).
fn lends_to_user_fn(name: &str, i: usize) -> bool {
    REF_PARAMS.with(|r| r.borrow().get(name).and_then(|v| v.get(i)).copied().unwrap_or(false))
}

/// A user fn call that hands over a value the caller releases: a fresh enum box, an owned
/// `String`, or a container (`retk:`/`ownfn:` in selfhost/ir/drops.sal).
fn user_owned_temp(e: &Expr) -> bool {
    let Expr::Call { func, .. } = e else { return false };
    let Expr::Ident { name, .. } = func.as_ref() else { return false };
    is_owned_call(e) || matches!(user_call_kind(name, e), Some("enum_free" | "list_free" | "dict_free" | "bytes_free"))
}

/// A user fn call (or a struct constructor, `Response(raw)`) whose result is a non-generic
/// struct with drop glue (`drop.<S>`): the struct.
fn user_struct_temp(e: &Expr) -> Option<String> {
    let Expr::Call { func, .. } = e else { return None };
    let Expr::Ident { name, .. } = func.as_ref() else { return None };
    let ctor = GLUE_STRUCTS.with(|g| g.borrow().contains(name));
    if !ctor && !USER_FNS.with(|f| f.borrow().contains(name)) {
        return None;
    }
    match type_at(e)? {
        Type::Named { name: ty, args, .. } if args.is_empty() && GLUE_STRUCTS.with(|g| g.borrow().contains(&ty)) => Some(ty),
        _ => None,
    }
}

fn is_owned_call(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if OWNED_FNS.with(|f| f.borrow().contains(name))))
}

struct Hoist {
    n: u32,
    /// The function being hoisted: its temporaries get names unique across the program.
    fn_name: String,
    /// Local lists of the function (`xs`, a parameter or `xs = list_new[S]()`) -> the struct `S`.
    elems: HashMap<String, String>,
}

thread_local! {
    /// Struct type of each `list_get(..).f` temporary (`__tmp_<fn>_<n>`), for the lowering.
    static TMP_STRUCTS: std::cell::RefCell<HashMap<String, String>> = std::cell::RefCell::new(HashMap::new());
}

/// The struct type of each field-read temporary, for `StringEnv::struct_types`.
pub fn tmp_struct_types() -> HashMap<String, String> {
    TMP_STRUCTS.with(|t| t.borrow().clone())
}

thread_local! {
    /// Per user fn, per parameter: `true` when the whole value is stored or returned
    /// (a Copy field read does not count).
    static KEPT: std::cell::RefCell<ReadOnly> = std::cell::RefCell::new(HashMap::new());
}

/// The struct `S` of each local list of `f` of type `List[S]` (by a parameter or by
/// `xs = list_new[S]()`), for the field-read temporaries.
fn list_elem_structs(f: &FnDef) -> HashMap<String, String> {
    fn elem_of(t: &Type) -> Option<String> {
        match t {
            Type::Named { name, args, .. } if name == "List" => match args.first() {
                Some(Type::Named { name, args, .. }) if args.is_empty() && is_ownable_struct(name) => Some(name.clone()),
                _ => None,
            },
            _ => None,
        }
    }
    fn note(name: &str, init: &Expr, out: &mut HashMap<String, String>) {
        if let Expr::Call { func, type_args, .. } = init {
            if matches!(
                func.as_ref(),
                Expr::Ident { name, .. } if matches!(name.as_str(), "list_new" | "list_new_owned")
            ) {
                if let [TypeArg::Type(Type::Named { name: sn, args, .. })] = type_args.as_slice() {
                    if args.is_empty() && is_ownable_struct(sn) {
                        out.insert(name.to_string(), sn.clone());
                    }
                }
            }
        }
    }
    fn block(b: &Block, out: &mut HashMap<String, String>) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, init, .. } => note(name, init, out),
                Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } => note(name, value, out),
                Stmt::While { body, .. } => block(body, out),
                _ => {}
            }
        }
    }
    let mut out = HashMap::new();
    for p in &f.params {
        if let Some(sn) = elem_of(&p.ty) {
            out.insert(p.name.clone(), sn);
        }
    }
    block(&f.body, &mut out);
    out
}

/// `list_get(..)` or `list_pop(..)`: a read of an element of a list.
fn is_elem_read(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_get" || name == "list_pop"))
}

/// `dict_get(..)` or `chan_recv(..)`: the runtime hands out a fresh `Option` that owns a copy
/// of the value (or the value taken off the channel).
fn is_fresh_option(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_get" || name == "chan_recv"))
}

/// A call of a user fn that hands back a fresh enum box (`user_call_kind`): matched without a
/// local, nobody else releases it.
fn is_fresh_enum_call(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. }
        if matches!(func.as_ref(), Expr::Ident { name, .. } if user_call_kind(name, e) == Some("enum_free")))
        || any_call_kind(e) == Some("enum_free")
        // `match a.clone()`: the copy's box is a temporary nobody else releases.
        || matches!(e, Expr::Call { func, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "enum_copy"))
}

impl Hoist {
    /// Binds each fresh temporary passed to a reader builtin, and each non-place under
    /// `&` / `&mut` (`f(&g())`), to its own local ahead of the statement, so the scope-end
    /// release (or struct glue) frees it — same as Rust (SPEC «Liberación de locales»).
    fn expr(&mut self, e: Expr, out: &mut Vec<Stmt>) -> Expr {
        match e {
            Expr::Call { func, type_args, args, span } => {
                let callee = match func.as_ref() {
                    Expr::Ident { name, .. } => name.clone(),
                    _ => String::new(),
                };
                let reads = reads_string_arg(&callee);
                let args = args
                    .into_iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let a = self.expr(a, out);
                        // `enc(..).ciphertext.len()`: a field of a struct with glue a fn hands
                        // over, read by a builtin that only reads it; the struct is a temporary
                        // dropped after the statement (the field is not moved out).
                        let reader = reads || reads_key_arg(&callee, i) || reads_container_arg(&callee, i);
                        let a = match a {
                            Expr::Field { base, field, span: fsp } if reader && user_struct_temp(&base).is_some() => {
                                let sn = user_struct_temp(&base).expect("struct");
                                self.n += 1;
                                let name = format!("__tmp_{}_{}", self.fn_name, self.n);
                                let bsp = base.span();
                                TMP_STRUCTS.with(|t| t.borrow_mut().insert(name.clone(), sn));
                                let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
                                out.push(Stmt::Let { name: name.clone(), ty: None, init: *base, frozen: false, stack: false, span: fake });
                                Expr::Field { base: Box::new(Expr::Ident { name, span: bsp }), field, span: fsp }
                            }
                            a => a,
                        };
                        // `x.fields().len()`, `g().len()`: a container a call hands over and a
                        // reader builtin only reads (an `any` method or a user fn).
                        let any_temp = reads_container_arg(&callee, i)
                            && (any_call_kind(&a).is_some() || user_container_call(&a) || is_fresh_bytes(&a));
                        // `Opt.of(3).get()`: a value a user fn hands over, lent to another
                        // user fn's `&self` / `&T` parameter, is dropped after the statement.
                        let lent = lends_to_user_fn(&callee, i) && user_owned_temp(&a);
                        // `Path.new(s).parent()`: a struct with glue a user fn hands over, lent
                        // the same way, is bound to a typed temporary the struct tail releases.
                        if lends_to_user_fn(&callee, i) {
                            if let Some(sn) = user_struct_temp(&a) {
                                self.n += 1;
                                let name = format!("__tmp_{}_{}", self.fn_name, self.n);
                                let asp = a.span();
                                TMP_STRUCTS.with(|t| t.borrow_mut().insert(name.clone(), sn));
                                let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
                                out.push(Stmt::Let {
                                    name: name.clone(),
                                    ty: None,
                                    init: a,
                                    frozen: false,
                                    stack: false,
                                    span: fake,
                                });
                                return Expr::Ident { name, span: asp };
                            }
                        }
                        if ((reads || reads_key_arg(&callee, i)) && is_fresh_temp(&a)) || any_temp || lent {
                            self.n += 1;
                            let name = format!("__tmp{}", self.n);
                            let asp = a.span();
                            let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
                            out.push(Stmt::Let {
                                name: name.clone(),
                                ty: None,
                                init: a,
                                frozen: false,
                                stack: false,
                                span: fake,
                            });
                            Expr::Ident { name, span: asp }
                        } else {
                            a
                        }
                    })
                    .collect();
                Expr::Call { func, type_args, args, span }
            }
            Expr::Binary { op, left, right, span } => {
                let left = self.expr(*left, out);
                // The right operand of `&&` / `||` runs only when the left one lets it (`i < n &&
                // f(&xs.get(i))`): its temporaries are bound inside it, in a block that ends with
                // the operand, so they run (and are released) only when the operand does.
                let right = if matches!(op, BinOp::And | BinOp::Or) {
                    let mut inner = Vec::new();
                    let r = self.expr(*right, &mut inner);
                    if inner.is_empty() {
                        r
                    } else {
                        let rsp = expr_span_covering(&r);
                        Expr::Block(Block { stmts: inner, tail: Some(Box::new(r)), span: rsp })
                    }
                } else {
                    self.expr(*right, out)
                };
                // `f() + "x"`: the `String` a user fn (or an `any` method) hands over is an
                // operand the concatenation copies from; bound to a local, the scope end
                // releases it (Rust: the temporary is dropped after the statement).
                let (left, right) = if op == BinOp::Add {
                    (self.owned_operand(left, out), self.owned_operand(right, out))
                } else {
                    (left, right)
                };
                Expr::Binary { op, left: Box::new(left), right: Box::new(right), span }
            }
            // `&g()` / `&mut g()`: the rvalue is not a place, so bind it (Rust temporary).
            Expr::Unary { op, expr, span } => {
                let expr = self.expr(*expr, out);
                let expr = if matches!(op, UnOp::Ref | UnOp::RefMut) && !is_place(&expr) {
                    self.n += 1;
                    let name = format!("__tmp{}", self.n);
                    let esp = expr.span();
                    let fake = Span {
                        start: u32::MAX - self.n,
                        end: u32::MAX - self.n,
                        line: 0,
                        col: 0,
                    };
                    out.push(Stmt::Let {
                        name: name.clone(),
                        ty: None,
                        init: expr,
                        frozen: false,
                        stack: false,
                        span: fake,
                    });
                    Expr::Ident { name, span: esp }
                } else {
                    expr
                };
                Expr::Unary {
                    op,
                    expr: Box::new(expr),
                    span,
                }
            }
            // `list_get(xs, i).f`: the element copy is bound to a local first, so the scope-end
            // release frees it (`struct_copy_kind`).
            Expr::Field { base, field, span } => {
                let base = self.expr(*base, out);
                // Only the element of a list whose struct a copy can release is bound (the copy must
                // be typed for the lowering, which `struct_types` gives the temporary).
                let elem_struct = match &base {
                    Expr::Call { args, .. } if is_elem_read(&base) => match args.first() {
                        Some(Expr::Ident { name: xs, .. }) => self.elems.get(xs).cloned(),
                        _ => None,
                    },
                    _ => None,
                };
                let base = if let Some(sn) = elem_struct {
                    self.n += 1;
                    let name = format!("__tmp_{}_{}", self.fn_name, self.n);
                    let bsp = base.span();
                    TMP_STRUCTS.with(|t| t.borrow_mut().insert(name.clone(), sn));
                    let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
                    out.push(Stmt::Let { name: name.clone(), ty: None, init: base, frozen: false, stack: false, span: fake });
                    Expr::Ident { name, span: bsp }
                } else {
                    base
                };
                Expr::Field { base: Box::new(base), field, span }
            }
            // `match list_get(xs, i) { … }`, `match d.get(k) { … }`, `match ch.recv() { … }`: the
            // scrutinee is bound to a local first, so the scope-end release frees a copy that
            // owned lists hand out, or the fresh `Option` (`candidate`).
            Expr::Match { scrutinee, arms, span } => {
                let scrutinee = self.expr(*scrutinee, out);
                let scrutinee = if is_elem_read(&scrutinee) || is_fresh_option(&scrutinee) || is_fresh_enum_call(&scrutinee) {
                    self.n += 1;
                    let name = format!("__tmp{}", self.n);
                    let ssp = scrutinee.span();
                    let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
                    out.push(Stmt::Let { name: name.clone(), ty: None, init: scrutinee, frozen: false, stack: false, span: fake });
                    Expr::Ident { name, span: ssp }
                } else {
                    scrutinee
                };
                let arms = arms.into_iter().map(|a| MatchArm { body: self.arm_body(a.body), ..a }).collect();
                Expr::Match { scrutinee: Box::new(scrutinee), arms, span }
            }
            // The first `if` condition runs once, ahead of the statement: its fresh temporaries are
            // bound like any other call argument. An `elsif` condition runs only when the ones
            // before it fail: its temporaries are bound inside it, in a block that ends with the
            // condition (as the right operand of `&&`). `while` conditions re-run, so they are left
            // alone.
            Expr::If { cond, then_block, elsifs, else_block, span } => Expr::If {
                cond: Box::new(self.expr(*cond, out)),
                then_block: self.block(then_block),
                elsifs: elsifs
                    .into_iter()
                    .map(|a| {
                        let mut inner = Vec::new();
                        let c = self.expr(a.cond, &mut inner);
                        let cond = if inner.is_empty() {
                            c
                        } else {
                            let csp = expr_span_covering(&c);
                            Expr::Block(Block { stmts: inner, tail: Some(Box::new(c)), span: csp })
                        };
                        Elsif { cond, body: self.block(a.body), span: a.span }
                    })
                    .collect(),
                else_block: else_block.map(|b| self.block(b)),
                span,
            },
            other => other,
        }
    }

    /// The body of a `match` arm: its temporaries are bound inside the arm, where the pattern
    /// binders are in scope, and released at the arm's end (Rust: the temporary is dropped after
    /// the arm's expression). A block arm is a block; an expression arm becomes one only when it
    /// binds a temporary, so an arm without temporaries keeps its shape.
    fn arm_body(&mut self, body: Expr) -> Expr {
        match body {
            Expr::Block(b) => Expr::Block(self.block(b)),
            e => {
                let mut stmts = Vec::new();
                let e = self.expr(e, &mut stmts);
                if stmts.is_empty() {
                    e
                } else {
                    let span = expr_span_covering(&e);
                    Expr::Block(Block { stmts, tail: Some(Box::new(e)), span })
                }
            }
        }
    }

    /// A `String` operand of `+` that a call hands over (`is_owned_call`, or an `any` method
    /// returning one), bound to its own local ahead of the statement.
    fn owned_operand(&mut self, x: Expr, out: &mut Vec<Stmt>) -> Expr {
        if !expr_is_string(&x) || !(is_owned_call(&x) || any_call_kind(&x) == Some("free")) {
            return x;
        }
        self.n += 1;
        let name = format!("__tmp{}", self.n);
        let xsp = x.span();
        let fake = Span { start: u32::MAX - self.n, end: u32::MAX - self.n, line: 0, col: 0 };
        out.push(Stmt::Let { name: name.clone(), ty: None, init: x, frozen: false, stack: false, span: fake });
        Expr::Ident { name, span: xsp }
    }

    fn block(&mut self, b: Block) -> Block {
        let mut stmts = Vec::new();
        for st in b.stmts {
            match st {
                Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
                Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
                Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
                Stmt::Break { span } => stmts.push(Stmt::Break { span }),
                Stmt::Let { name, ty, init, frozen, stack, span } => {
                    let init = self.expr(init, &mut stmts);
                    stmts.push(Stmt::Let { name, ty, init, frozen, stack, span });
                }
                Stmt::Assign { target, value, span } => {
                    let value = self.expr(value, &mut stmts);
                    stmts.push(Stmt::Assign { target, value, span });
                }
                Stmt::Expr(e) => {
                    let e = self.expr(e, &mut stmts);
                    stmts.push(Stmt::Expr(e));
                }
                Stmt::While { cond, body, span } => {
                    let body = self.block(body);
                    stmts.push(Stmt::While { cond, body, span });
                }
                Stmt::Return { value, span } => {
                    let value = value.map(|v| self.expr(v, &mut stmts));
                    stmts.push(Stmt::Return { value, span });
                }
            }
        }
        let tail = b.tail.map(|t| Box::new(self.expr(*t, &mut stmts)));
        Block { stmts, tail, span: b.span }
    }
}

/// The span from the first token of `e` to its last. The parser gives `Binary` only the span of
/// its operator, and the borrow checker measures a scope end by `span.end`; the blocks the move
/// desugaring wraps expressions in need the whole span. Fake spans of the temporaries
/// (`u32::MAX - n`) are ignored.
fn expr_span_covering(e: &Expr) -> Span {
    fn add(sp: Span, lo: &mut u32, hi: &mut u32) {
        if sp.start >= u32::MAX - 1_000_000 {
            return;
        }
        *lo = (*lo).min(sp.start);
        *hi = (*hi).max(sp.end);
    }
    fn expr(e: &Expr, lo: &mut u32, hi: &mut u32) {
        add(e.span(), lo, hi);
        match e {
            Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. }
            | Expr::String { .. } | Expr::Ident { .. } | Expr::TensorLit { .. } => {}
            Expr::Call { func, args, .. } => {
                expr(func, lo, hi);
                for a in args {
                    expr(a, lo, hi);
                }
            }
            Expr::Lambda { body, .. } => expr(body, lo, hi),
            Expr::Binary { left, right, .. } => {
                expr(left, lo, hi);
                expr(right, lo, hi);
            }
            Expr::Unary { expr: x, .. } | Expr::Field { base: x, .. } | Expr::To { expr: x, .. } => expr(x, lo, hi),
            Expr::Try { expr: x, .. } => expr(x, lo, hi),
            Expr::Block(b) | Expr::On { body: b, .. } => block(b, lo, hi),
            Expr::Match { scrutinee, arms, .. } => {
                expr(scrutinee, lo, hi);
                for a in arms {
                    expr(&a.body, lo, hi);
                }
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                expr(cond, lo, hi);
                block(then_block, lo, hi);
                for el in elsifs {
                    expr(&el.cond, lo, hi);
                    block(&el.body, lo, hi);
                }
                if let Some(b) = else_block {
                    block(b, lo, hi);
                }
            }
        }
    }
    fn block(b: &Block, lo: &mut u32, hi: &mut u32) {
        add(b.span, lo, hi);
        for st in &b.stmts {
            stmt(st, lo, hi);
        }
        if let Some(t) = &b.tail {
            expr(t, lo, hi);
        }
    }
    fn stmt(st: &Stmt, lo: &mut u32, hi: &mut u32) {
        match st {
            Stmt::Let { init, span, .. } => {
                add(*span, lo, hi);
                expr(init, lo, hi);
            }
            Stmt::Expr(e) => expr(e, lo, hi),
            Stmt::Assign { target, value, span } => {
                add(*span, lo, hi);
                expr(target, lo, hi);
                expr(value, lo, hi);
            }
            Stmt::Return { value, span } => {
                add(*span, lo, hi);
                if let Some(v) = value {
                    expr(v, lo, hi);
                }
            }
            Stmt::Break { span } => add(*span, lo, hi),
            Stmt::While { cond, body, span } => {
                add(*span, lo, hi);
                expr(cond, lo, hi);
                block(body, lo, hi);
            }
            _ => {}
        }
    }
    let mut lo = u32::MAX;
    let mut hi = 0;
    expr(e, &mut lo, &mut hi);
    let base = e.span();
    let (start, end) = if hi == 0 { (base.start, base.end) } else { (lo, hi) };
    Span { start, end, line: base.line, col: base.col }
}

/// Sets the thread-local facts of a module that the move desugaring and the drops pass read
/// (types, structs, enums, fns). Returns the variants and their declared fields.
fn prepare_env(
    prog: &Program,
    types: &HashMap<(u32, u32), Type>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
    callees: &[&FnDef],
) -> (Variants, VariantDefs) {
    EXPR_TYPES.with(|t| *t.borrow_mut() = types.clone());
    collect_ownable(structs, enums);
    STRUCT_NAMES.with(|n| *n.borrow_mut() = structs.keys().cloned().collect());
    let frames: HashSet<String> = structs
        .values()
        .filter(|sd| sd.fields.iter().any(|f| matches!(f.ty, Type::Tensor { .. })))
        .map(|sd| sd.name.clone())
        .chain(prog.items.iter().filter_map(|i| if let Item::Frame(f) = i { Some(f.name.clone()) } else { None }))
        .collect();
    FRAMES.with(|f| *f.borrow_mut() = frames);
    collect_enum_types(enums);
    // Every enum the module sees, imported ones too: `None` of the prelude's `Option` is a
    // variant pattern (it reads the box), not a binding of the whole scrutinee.
    let mut variants = Variants::new();
    let mut defs: VariantDefs = HashMap::new();
    let local_enums = prog.items.iter().filter_map(|i| if let Item::Enum(e) = i { Some(e) } else { None });
    for e in enums.values().chain(local_enums) {
        for v in &e.variants {
            let owned = v.fields.iter().map(|t| !is_copy_scalar(t)).collect();
            variants.insert(v.name.clone(), owned);
            defs.entry(v.name.clone()).or_insert_with(|| (e.type_params.clone(), v.fields.clone()));
        }
    }
    let user_fns: HashSet<String> = prog
        .items
        .iter()
        .filter_map(|i| if let Item::Fn(f) = i { Some(f.name.clone()) } else { None })
        .chain(callees.iter().map(|f| f.name.clone()))
        .collect();
    USER_FNS.with(|f| *f.borrow_mut() = user_fns);
    FRESH_ENUM_FNS.with(|f| *f.borrow_mut() = fresh_enum_return_fns(prog, callees, enums));
    PASSTHRU_CALLS.with(|c| c.borrow_mut().clear());
    PASSTHRU_FNS.with(|m| {
        let mut out = crate::ir::returns_param_map(prog);
        for f in prog.items.iter().filter_map(|i| if let Item::Fn(f) = i { Some(f) } else { None }) {
            if let Some(idx) = out.get_mut(&f.name) {
                idx.retain(|&i| f.params.get(i).is_some_and(|p| !matches!(p.ty, Type::Ref { .. })));
            }
        }
        // The callees of other modules too (`ty_trim_go` of selfhost/ast/tshape.sal): a name that
        // this module does not define and only one callee has.
        let local: HashSet<&str> = prog.items.iter().filter_map(|i| if let Item::Fn(f) = i { Some(f.name.as_str()) } else { None }).collect();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for f in callees {
            *seen.entry(f.name.as_str()).or_default() += 1;
        }
        let others: Vec<&FnDef> = callees
            .iter()
            .copied()
            .filter(|f| !local.contains(f.name.as_str()) && seen[f.name.as_str()] == 1)
            .collect();
        for (name, mut idx) in crate::ir::returns_param_map_fns(&others) {
            let f = others.iter().find(|f| f.name == name).unwrap();
            idx.retain(|&i| f.params.get(i).is_some_and(|p| !matches!(p.ty, Type::Ref { .. })));
            out.entry(name).or_insert(idx);
        }
        out.retain(|_, v| !v.is_empty());
        *m.borrow_mut() = out;
    });
    OWNED_FNS.with(|f| *f.borrow_mut() = owned_return_fns(prog, callees));
    REF_PARAMS.with(|r| {
        *r.borrow_mut() = prog
            .items
            .iter()
            .filter_map(|i| if let Item::Fn(f) = i { Some(f) } else { None })
            .chain(callees.iter().copied())
            .map(|f| (f.name.clone(), f.params.iter().map(|p| matches!(p.ty, Type::Ref { .. })).collect()))
            .collect();
    });
    (variants, defs)
}

/// The move desugaring shared by `check_borrows` and the drops pass: hoists a borrowed temporary
/// to a local (`Hoist`) and rewrites a `match` that moves a payload out of an owned enum into
/// `enum_take(t, i)` (SPEC «Memoria», partial move). Nothing here releases a value. It runs
/// before `check_borrows`, so the moves published for the lowering cover the body it lowers;
/// running it twice would hoist again, so the program is desugared once, ahead of the checks.
pub fn desugar_moves(
    prog: &Program,
    types: &HashMap<(u32, u32), Type>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
    callees: &[&FnDef],
) -> Program {
    let (variants, defs) = prepare_env(prog, types, structs, enums, callees);
    let mut hoisted = prog.clone();
    for item in &mut hoisted.items {
        if let Item::Fn(f) = item {
            let elems = list_elem_structs(f);
            let span = f.body.span;
            let body = std::mem::replace(&mut f.body, Block { stmts: vec![], tail: None, span });
            let fresh: HashSet<String> = body.stmts
                .iter()
                .filter_map(|st| match st {
                    Stmt::Let { name, init, .. }
                    | Stmt::Assign { target: Expr::Ident { name, .. }, value: init, .. }
                        if (is_fresh_value(init) || is_owned_call(init)) && binds_once(&body.stmts, name) =>
                    {
                        Some(name.clone())
                    }
                    _ => None,
                })
                .collect();
            for st in &body.stmts {
                if let Stmt::Let { init, .. } | Stmt::Assign { value: init, .. } = st {
                    note_passthru_calls(init, &fresh);
                }
            }
            if let Some(t) = &body.tail {
                note_passthru_calls(t, &fresh);
            }
            f.body = Hoist { n: 0, fn_name: f.name.clone(), elems }.block(body);
        }
    }
    for item in &mut hoisted.items {
        if let Item::Fn(f) = item {
            take_moved_payloads(f, &variants, &defs);
        }
    }
    hoisted
}

/// Releases the owned locals of `prog` (already desugared by `desugar_moves`) at the end of
/// their scope, on `return` and on reassignment (SPEC «Liberación»). It reads the moves that
/// `check_borrows` published for the desugared body; it inserts no move of its own.
pub fn insert_drops(
    prog: &Program,
    types: &HashMap<(u32, u32), Type>,
    structs: &HashMap<String, StructDef>,
    enums: &HashMap<String, EnumDef>,
    callees: &[&FnDef],
) -> Program {
    let (variants, _defs) = prepare_env(prog, types, structs, enums, callees);
    let (ro, _kept) = param_modes(prog, &variants, callees);
    RELEASED.with(|r| r.borrow_mut().clear());
    let mut out = prog.clone();
    for item in &mut out.items {
        if let Item::Fn(f) = item {
            CUR_FN.with(|c| *c.borrow_mut() = f.name.clone());
            drop_fn(f, &variants, &ro);
        }
    }
    out
}

/// The locals of `fn_name` that the last `insert_drops` releases (on some path) or binds to hand
/// a value out: what is left for the struct tail of the lowering is the rest.
pub fn released_locals(fn_name: &str) -> HashSet<String> {
    RELEASED.with(|r| r.borrow().get(fn_name).cloned().unwrap_or_default())
}

fn note_released(name: &str) {
    let f = CUR_FN.with(|c| c.borrow().clone());
    RELEASED.with(|r| r.borrow_mut().entry(f).or_default().insert(name.to_string()));
}

/// The user fns that return a `String` the caller owns (SPEC «Expresiones»: «el `String` que
/// devuelve una función de usuario, que es del llamante»). The type decides: a `&String` is
/// never returned as `String`, so a `-> String` fn hands over a value of its own. The only
/// exception is the handle boundary (SPEC «Frontera de asas»): a fn whose body can hand out
/// `str_from_int`, `str_share` or `symbol_name` returns a second name for a block it does not
/// own, so nobody releases it. An `extern fn` has no body and returns an owned `String`.
fn owned_return_fns(prog: &Program, callees: &[&FnDef]) -> HashSet<String> {
    let fns: Vec<&FnDef> = prog
        .items
        .iter()
        .filter_map(|i| if let Item::Fn(f) = i { Some(f) } else { None })
        .chain(callees.iter().copied())
        .filter(|f| crate::string_expr::is_string_type(&f.ret))
        .collect();
    let mut set: HashSet<String> = fns.iter().map(|f| f.name.clone()).collect();
    // A fn that hands out an alias (`str_from_int`, `str_share`, `symbol_name`) is not owned,
    // and neither is one that returns the result of a fn that is not. Prune until stable.
    loop {
        let excluded: HashSet<String> = fns
            .iter()
            .filter(|f| !set.contains(&f.name))
            .map(|f| f.name.clone())
            .collect();
        let next: HashSet<String> = fns
            .iter()
            .filter(|f| set.contains(&f.name) && (f.is_extern() || !aliases_handle(&f.body, &excluded)))
            .map(|f| f.name.clone())
            .collect();
        if next == set {
            break;
        }
        set = next;
    }
    set
}

/// The block can hand out a `String` from a handle (`str_from_int`, `str_share`,
/// `symbol_name`) or from a `-> String` fn whose result is not owned: a second name for a
/// block the fn does not own (SPEC «Frontera de asas»). The scan is conservative: any call
/// anywhere in the body keeps the fn out.
fn aliases_handle(b: &Block, excluded: &HashSet<String>) -> bool {
    b.stmts.iter().any(|st| stmt_aliases_handle(st, excluded))
        || b.tail.as_ref().is_some_and(|t| expr_aliases_handle(t, excluded))
}

fn stmt_aliases_handle(st: &Stmt, excluded: &HashSet<String>) -> bool {
    match st {
        Stmt::Let { init, .. } | Stmt::Expr(init) => expr_aliases_handle(init, excluded),
        Stmt::Assign { target, value, .. } => {
            expr_aliases_handle(target, excluded) || expr_aliases_handle(value, excluded)
        }
        Stmt::Return { value, .. } => value.as_ref().is_some_and(|v| expr_aliases_handle(v, excluded)),
        Stmt::While { cond, body, .. } => {
            expr_aliases_handle(cond, excluded) || aliases_handle(body, excluded)
        }
        Stmt::Break { .. } => false,
        Stmt::For { .. } | Stmt::InlineFor { .. } | Stmt::Parallel { .. } => {
            unreachable!("the loops are rewritten before this pass")
        }
    }
}

fn expr_aliases_handle(e: &Expr, excluded: &HashSet<String>) -> bool {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } | Expr::Ident { .. } => false,
        Expr::Call { func, args, .. } => {
            matches!(func.as_ref(), Expr::Ident { name, .. }
                if matches!(name.as_str(), "str_from_int" | "str_share" | "symbol_name")
                    || excluded.contains(name))
                || expr_aliases_handle(func, excluded)
                || args.iter().any(|a| expr_aliases_handle(a, excluded))
        }
        Expr::Lambda { body, .. } => expr_aliases_handle(body, excluded),
        Expr::Binary { left, right, .. } => {
            expr_aliases_handle(left, excluded) || expr_aliases_handle(right, excluded)
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => {
            expr_aliases_handle(expr, excluded)
        }
        Expr::Block(b) | Expr::On { body: b, .. } => aliases_handle(b, excluded),
        Expr::TensorLit { rows, .. } => rows.iter().flatten().any(|x| expr_aliases_handle(x, excluded)),
        Expr::Field { base, .. } => expr_aliases_handle(base, excluded),
        Expr::Match { scrutinee, arms, .. } => {
            expr_aliases_handle(scrutinee, excluded)
                || arms.iter().any(|a| expr_aliases_handle(&a.body, excluded))
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr_aliases_handle(cond, excluded)
                || aliases_handle(then_block, excluded)
                || elsifs
                    .iter()
                    .any(|a| expr_aliases_handle(&a.cond, excluded) || aliases_handle(&a.body, excluded))
                || else_block.as_ref().is_some_and(|b| aliases_handle(b, excluded))
        }
    }
}

/// Every assignment to `name` inside a nested block of `stmts` (`nested`: these statements are
/// already inside one) is a fresh builtin value.
fn nested_assigns_fresh(stmts: &[Stmt], name: &str, nested: bool) -> bool {
    stmts.iter().all(|st| match st {
        Stmt::Let { name: n, init, .. } => (!nested || n != name || owned_fresh(init)) && expr_assigns_fresh(init, name),
        Stmt::Assign { target, value, .. } => {
            let own = matches!(target, Expr::Ident { name: n, .. } if n == name);
            (!nested || !own || owned_fresh(value)) && expr_assigns_fresh(value, name)
        }
        Stmt::Expr(e) => expr_assigns_fresh(e, name),
        Stmt::Return { value: Some(v), .. } => expr_assigns_fresh(v, name),
        Stmt::While { body, .. } => nested_assigns_fresh(&body.stmts, name, true),
        _ => true,
    })
}

/// The blocks inside `e` (`if` branches, `match` arms, blocks) assign `name` fresh values only.
fn expr_assigns_fresh(e: &Expr, name: &str) -> bool {
    let mut blocks = Vec::new();
    expr_blocks(e, &mut blocks);
    blocks.iter().all(|b| {
        nested_assigns_fresh(&b.stmts, name, true) && b.tail.as_ref().is_none_or(|t| expr_assigns_fresh(t, name))
    })
}

/// The `return` values of `stmts`, at any depth (not those of a lambda body).
fn stmts_returns<'a>(stmts: &'a [Stmt], out: &mut Vec<&'a Expr>) {
    for st in stmts {
        match st {
            Stmt::Return { value: Some(v), .. } => {
                out.push(v);
                expr_returns(v, out);
            }
            Stmt::Let { init: e, .. } | Stmt::Expr(e) | Stmt::Assign { value: e, .. } => expr_returns(e, out),
            Stmt::While { body, .. } => block_returns(body, out),
            _ => {}
        }
    }
}

fn block_returns<'a>(b: &'a Block, out: &mut Vec<&'a Expr>) {
    stmts_returns(&b.stmts, out);
    if let Some(t) = &b.tail {
        expr_returns(t, out);
    }
}

fn expr_returns<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    let mut blocks = Vec::new();
    expr_blocks(e, &mut blocks);
    for b in blocks {
        block_returns(b, out);
    }
}

/// The blocks directly inside `e`, through any subexpression but not into a lambda: the branches
/// of an `if`, the arms of a `match` (an arm body that is not a block is searched in turn), and
/// `Expr::Block` / `on` bodies.
fn expr_blocks<'a>(e: &'a Expr, out: &mut Vec<&'a Block>) {
    match e {
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr_blocks(cond, out);
            out.push(then_block);
            for a in elsifs {
                expr_blocks(&a.cond, out);
                out.push(&a.body);
            }
            if let Some(b) = else_block {
                out.push(b);
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            expr_blocks(scrutinee, out);
            for a in arms {
                match &a.body {
                    Expr::Block(b) => out.push(b),
                    other => expr_blocks(other, out),
                }
            }
        }
        Expr::Block(b) | Expr::On { body: b, .. } => out.push(b),
        Expr::Call { func, args, .. } => {
            expr_blocks(func, out);
            args.iter().for_each(|a| expr_blocks(a, out));
        }
        Expr::Binary { left, right, .. } => {
            expr_blocks(left, out);
            expr_blocks(right, out);
        }
        Expr::Unary { expr: x, .. } | Expr::To { expr: x, .. } | Expr::Try { expr: x, .. } => expr_blocks(x, out),
        Expr::Field { base, .. } => expr_blocks(base, out),
        Expr::TensorLit { rows, .. } => rows.iter().flatten().for_each(|x| expr_blocks(x, out)),
        Expr::Lambda { .. }
        | Expr::Ident { .. }
        | Expr::Unit { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::String { .. } => {}
    }
}

/// A fresh builtin value (see `fresh_kind`), without the user fns: those are owned by their type.
fn owned_fresh(e: &Expr) -> bool {
    matches!(fresh_kind_builtin(e), Some("free"))
}

fn fresh_kind_builtin(e: &Expr) -> Option<&'static str> {
    match e {
        Expr::String { .. } => Some("free"),
        Expr::Call { func, .. } => match func.as_ref() {
            Expr::Ident { name, .. } if returns_fresh(name) => Some("free"),
            Expr::Ident { name, .. } if name == "enum_take" => taken_kind(e),
            _ => None,
        },
        Expr::Binary { op: BinOp::Add, .. } if add_is_string_chain(e) => Some("free"),
        _ => None,
    }
}

/// `name` is bound by exactly one top-level statement, and that binding is the only one.
fn binds_once(stmts: &[Stmt], name: &str) -> bool {
    binds_count(stmts, name) == 1
}

/// A parameter the fn owns: declared or inferred `take`, or a by-value parameter whose mode
/// is not inferred yet (SPEC «Memoria»: passing by value moves).
fn takes_by_value(p: &Param) -> bool {
    p.mode == ParamMode::Take || (p.mode == ParamMode::Inferred && !matches!(p.ty, Type::Ref { .. }))
}

/// The callee parameter modes. The type decides (SPEC «Memoria»: `T` moves, `&T` borrows): a
/// by-value parameter belongs to the callee, a reference never does, so no body walk is needed.
/// `kept` is the one body fact the pass still publishes: the whole parameter is stored or
/// returned (a Copy field read does not count), which `ir.rs` reads as "a call to this fn may
/// keep the pointer alive".
fn param_modes(prog: &Program, variants: &Variants, callees: &[&FnDef]) -> (ReadOnly, ReadOnly) {
    let mut ro = ReadOnly::new();
    // The module's own functions, then callees defined in other modules of the graph.
    // A call such as `tp_free_shallow` lives in another file; without its body the
    // caller never learns that the struct was consumed and frees it again.
    let mut fns: Vec<&FnDef> = Vec::new();
    let mut seen = HashSet::new();
    for item in &prog.items {
        if let Item::Fn(f) = item {
            if seen.insert(f.name.clone()) {
                fns.push(f);
            }
        }
    }
    for f in callees {
        if seen.insert(f.name.clone()) {
            fns.push(f);
        }
    }
    for f in &fns {
        // A by-value parameter is owned by the fn (SPEC «Memoria»): the caller gave it up, so it
        // is never read-only. Only `&T` leaves the caller the release. A callee from another
        // module of the graph has not been through `infer_param_modes`: its by-value parameters
        // are still `Inferred`, and they move just the same.
        let read_only: Vec<bool> = f.params.iter().map(|p| !takes_by_value(p)).collect();
        ro.insert(f.name.clone(), read_only);
    }
    let mut kept: ReadOnly = fns
        .iter()
        .map(|f| (f.name.clone(), vec![false; f.params.len()]))
        .collect();
    for f in fns.iter().copied() {
        let keeps: Vec<bool> = {
            let facts = fn_facts(f, variants, &ro);
            f.params.iter().map(|p| facts.kept.contains(&p.name)).collect()
        };
        if let Some(flags) = kept.get_mut(&f.name) {
            for (i, &k) in keeps.iter().enumerate() {
                if k {
                    flags[i] = true;
                }
            }
        }
    }
    KEPT.with(|k| *k.borrow_mut() = kept.clone());
    (ro, kept)
}

fn fn_facts<'a>(f: &FnDef, variants: &'a Variants, ro: &'a ReadOnly) -> Facts<'a> {
    let mut facts = Facts {
        escaped: HashSet::new(),
        kept: HashSet::new(),
        bindings: HashMap::new(),
        variants,
        tainted: HashSet::new(),
        matches: Vec::new(),
        ro,
        soft: HashSet::new(),
        sites: HashMap::new(),
        cur: None,
        opaque: 0,
        loop_depth: 0,
        bind_depth: HashMap::new(),
        bind_branch: HashMap::new(),
        hard_move: 0,
        param_tys: HashMap::new(),
        box_shell: HashSet::new(),
        taken: HashSet::new(),
        pub_moves: crate::borrowck::published_moved_locals(&f.name).map(|_| {
            crate::borrowck::published_moves(&f.name)
                .into_iter()
                .filter(|m| !m.place.contains('.'))
                .map(|m| (m.place, m.start, m.end))
                .collect()
        }),
        moved: crate::borrowck::published_moved_locals(&f.name),
        branch_depth: 0,
        tail_move: false,
        returns: {
            let mut out = Vec::new();
            block_returns(&f.body, &mut out);
            !out.is_empty()
        },
        branch_moved: HashSet::new(),
        branch_matches: HashSet::new(),
    };
    for p in &f.params {
        facts.bind(&p.name);
        facts.param_tys.insert(p.name.clone(), p.ty.clone());
    }
    block(&f.body, &mut facts);
    propagate_payload_escapes(&mut facts);
    facts
}

/// Builtins whose `String` arguments are only read.
pub(crate) fn borrows_args(name: &str) -> bool {
    matches!(
        name,
        // `x.clone()` reads its receiver through `&self` (SPEC «Memoria»).
        "struct_clone" | "enum_copy" | "list_clone" | "dict_clone" | "bytes_clone" | "clone_copy"
            // SPEC «Hilos»: the receivers are `&self`.
            | "sem_acquire" | "sem_try_acquire" | "sem_release" | "chan_recv" | "chan_close"
            | "mutex_enter" | "mutex_leave"
            | "str_len"
            | "strdup"
            | "str_eq"
            | "str_char"
            | "str_contains"
            | "str_index_of"
            | "str_index_from"
            | "str_skip"
            | "str_hash"
            | "str_slice"
            | "str_concat"
            | "str_to_f64_bits"
            // `str_as_int(s)` / `s.to_int()` hands out the address of `s`'s bytes and only reads
            // `s`: the String is released in its scope, as `s.as_ptr() as usize` in Rust (SPEC
            // «Frontera de asas»).
            | "str_as_int"
            // `print(s)` reads `s` as `println!` does in Rust: `sal_print_str` does not free it.
            | "print"
            | "print_str"
            | "eprint_str"
            | "write_file"
            | "mkdir_p"
            | "path_readable"
            | "regex_valid"
            | "getenv"
            | "map_get"
            | "read_file"
            | "list_len"
            | "list_box_id"
            | "list_get"
            | "list_pop"
            | "list_reverse"
            | "desc_copy"
            | "dict_get"
            | "dict_has"
            | "dict_len"
            | "dict_remove"
            | "dict_keys"
            | "dict_values"
            | "enum_owns"
            | "enum_take"
            | "enum_box_id"
            | "list_push_share"
            | "str_share"
            | "bytes_len"
            // `b.ptr()` reads the buffer's address and `bytes_view(b, ..)` points into it; `b`
            // keeps owning its buffer (SPEC «Bytes»).
            | "bytes_ptr"
            | "bytes_view"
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
            // `b.to_str()` copies the bytes into a new String: it only reads `b` (SPEC «Bytes»).
            | "bytes_to_str"
            | "matmul"
            | "qmatmul"
            | "attention"
            | "relu"
            | "silu"
            | "rms_norm"
            | "rope"
            | "softmax"
            | "argmax"
            // `reduce` reads its input as `is_borrow_fn` in src/ownership.rs says.
            | "reduce"
            // `load(path)` reads the path, as `read_file` does.
            | "load"
    )
}

/// Builtins that return a fresh heap string nobody else owns.
fn returns_fresh(name: &str) -> bool {
    matches!(
        name,
        "int_to_str"
            | "char_to_str"
            | "str_slice"
            | "strdup"
            | "read_file"
            | "str_concat"
            // `Float.to_str` and `Bytes.to_str` build a new String too (SPEC «String», «Bytes»).
            | "f64_bits_to_str"
            | "bytes_to_str"
            // `argv(i)` and `getenv(name)` copy the text into a new String (SPEC «String»).
            | "argv"
            | "getenv"
    )
}

/// How a fresh local is released: `free` (String), `list_free`, `bytes_free`,
/// `dict_free`, or `enum_free` (the box of a variant with fields; `variants`
/// maps every variant name to whether it has fields).
///
/// The flag says the container owns its elements: it is only released when every
/// value stored in it is a fresh owned value (see `is_fresh_value`).
fn fresh_kind(init: &Expr, variants: &Variants) -> Option<(&'static str, bool)> {
    match init {
        Expr::String { .. } => Some(("free", false)),
        Expr::Call { func, type_args, .. } => {
            let Expr::Ident { name, .. } = func.as_ref() else {
                return any_call_kind(init).map(|k| (k, false));
            };
            if name == "enum_take" {
                // The payload `take_moved_payloads` moved out of a box the fn owns.
                taken_kind(init).map(|k| (k, false))
            } else if name == "enum_copy" {
                // `x.clone()` of an enum: a new box, not the receiver's (SPEC «Memoria»).
                Some(("enum_free", false))
            } else if returns_fresh(name) || OWNED_FNS.with(|f| f.borrow().contains(name)) || is_passthru_fresh(init) {
                Some(("free", false))
            } else if variants.get(name.as_str()).is_some_and(|f| !f.is_empty()) {
                Some(("enum_free", false))
            } else if name == "bytes_new" {
                Some(("bytes_free", false))
            } else if name == "list_new" {
                // A list local owns its block for any element type (SPEC «Memoria»): the
                // lowering sets the element release (`sal_list_set_drop`) and this pass frees
                // the block. The flag says whether every element is certainly owned, so the
                // local is released behind a liveness flag (a `List[String]`, an enum list or
                // a flat-struct list); a list of structs with glue or of another container
                // keeps no flag, as before.
                Some(("list_free", list_owns_elements(type_args)))
            } else if matches!(name.as_str(), "dict_keys" | "dict_values") {
                // A fresh list whose String elements are copies the list owns.
                Some(("list_free", true))
            } else if name == "dict_get" || name == "chan_recv" {
                Some(("enum_free", false))
            } else if name == "thread_spawn" {
                // SPEC «Hilos»: dropping a thread nobody joined joins it and releases its result.
                Some(("thread_free", false))
            } else if name == "sem_new" {
                Some(("sem_free", false))
            } else if name == "chan_new" {
                Some(("chan_free", false))
            } else if name == "mutex_new" {
                Some(("mutex_free", false))
            } else if name == "thread_join" {
                // The result of the thread is moved to the caller, who owns it.
                joined_kind(init).map(|k| (k, false))
            } else if name == "bytes_view" || name == "bytes_view_mem" {
                Some(("bytes_free", false))
            } else if name == "dict_new" {
                // A dict local owns its block and its `String` keys for any value type;
                // a container value is released with the element glue the lowering sets.
                Some(("dict_free", dict_owns_values(type_args)))
            } else if name == "list_clone" {
                // `xs.clone()` is a fresh container that owns a copy of every element.
                Some(("list_free", false))
            } else if name == "dict_clone" {
                Some(("dict_free", false))
            } else if name == "bytes_clone" {
                Some(("bytes_free", false))
            } else {
                user_call_kind(name, init).map(|k| (k, false))
            }
        }
        Expr::Binary { op: BinOp::Add, .. } if add_is_string_chain(init) => Some(("free", false)),
        // `try f()` on the `Option`/`Result` a user fn builds on every path: the IR releases the
        // box's shell and the payload moves out to whoever binds it.
        Expr::Try { expr: inner, .. } => try_payload_kind(init, inner),
        Expr::TensorLit { .. } => Some(("tensor_free", false)),
        // `r = match t { V(s) => s, W => d"x" }` (after `take_moved_payloads`) or
        // `match o { Some(s) => s.clone(), _ => d"?" }`: every arm hands over a fresh value of
        // one release kind, which whoever binds the `match` owns.
        Expr::Match { scrutinee, arms, .. }
            if !arms.is_empty() && !is_recv_call(scrutinee) && arms.iter().all(|a| fresh_kind(&a.body, variants).is_some()) =>
        {
            let mut kinds = arms.iter().map(|a| fresh_kind(&a.body, variants).map(|(k, _)| k));
            let first = kinds.next()??;
            kinds.all(|k| k == Some(first)).then_some((first, false))
        }
        Expr::Match { scrutinee, .. } => is_recv_call(scrutinee).then_some(("enum_free", false)),
        _ => None,
    }
}

/// A list whose elements are containers (`Dict[K, V]`, `Bytes`): the list owns each one and
/// releases and copies it with its glue, like a list of structs with glue.
fn list_dict_arg(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, args, .. })] if name == "Dict" && args.len() == 2)
}

fn list_bytes_arg(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, args, .. })] if name == "Bytes" && args.is_empty())
}

fn list_flat_arg(type_args: &[TypeArg]) -> bool {
    matches!(type_args, [TypeArg::Type(Type::Named { name, args, .. })] if args.is_empty() && is_ownable_struct(name))
}

/// The descriptor of a struct list's element (`list_new[P]()`), when the struct is describable.
fn list_flat_desc(type_args: &[TypeArg]) -> Option<String> {
    match type_args {
        [TypeArg::Type(Type::Named { name, args, .. })] if args.is_empty() && is_ownable_struct(name) => {
            STRUCT_DESC.with(|t| t.borrow().get(name).cloned())
        }
        _ => None,
    }
}

/// Whether every element is certainly owned by the list, so the local is released behind a
/// liveness flag. A `String` list, an enum list or a flat-struct list (`fresh_kind`).
fn list_owns_elements(type_args: &[TypeArg]) -> bool {
    list_string_arg(type_args) || list_enum_arg(type_args) || list_flat_arg(type_args)
}

fn dict_owns_values(type_args: &[TypeArg]) -> bool {
    match type_args {
        [_, TypeArg::Type(Type::Named { name, args, .. })] if args.is_empty() => {
            matches!(name.as_str(), "String")
                || is_ownable_enum(name)
                || is_ownable_struct(name)
                || name == "Bytes"
        }
        // A container value: the dict owns the copy it stores.
        [_, TypeArg::Type(Type::Named { name, .. })] => matches!(name.as_str(), "List" | "Dict"),
        _ => false,
    }
}

fn is_ownable_enum(name: &str) -> bool {
    is_enum_type(name)
}

/// A value whose ownership is certainly the container's once stored: a string
/// literal, a fresh-string call or a `+` string chain. A name or a call to a
/// user function may be someone else's value, so storing it taints the container.
/// A parameter of `String`, a describable struct or an enum. The caller has moved or copied
/// it, so a list that stores it owns that value.
fn is_owned_param(e: &Expr, f: &Facts) -> bool {
    let Expr::Ident { name, .. } = e else {
        return false;
    };
    let Some(Type::Named { name: ty, args, .. }) = f.param_tys.get(name) else {
        return false;
    };
    args.is_empty() && (ty == "String" || is_ownable_struct(ty) || is_ownable_enum(ty))
}

/// `desc_copy` builds a value the destination owns. Storing it does not alias the source.
pub(crate) fn is_desc_copy(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "desc_copy"))
}

pub(crate) fn is_fresh_value(e: &Expr) -> bool {
    match e {
        Expr::String { .. } => true,
        Expr::Call { func, .. } => {
            matches!(func.as_ref(), Expr::Ident { name, .. } if returns_fresh(name))
        }
        Expr::Binary { op: BinOp::Add, .. } => add_is_string_chain(e),
        _ => false,
    }
}

/// A `+` chain is a string concatenation, so its result is a new `String` the binding owns,
/// when infer typed its left operand `String` (SPEC «Expresiones»: the type decides, not the
/// syntax), or, without types, when some operand is a literal or a fresh-string call.
fn add_is_string_chain(e: &Expr) -> bool {
    match e {
        Expr::Binary { op: BinOp::Add, left, right, .. } => {
            expr_is_string(left) || add_is_string_chain(left) || is_string_operand(right)
        }
        other => is_string_operand(other),
    }
}

fn is_string_operand(e: &Expr) -> bool {
    match e {
        Expr::String { .. } => true,
        Expr::Call { func, .. } => matches!(func.as_ref(), Expr::Ident { name, .. }
            if returns_fresh(name)),
        _ => false,
    }
}

/// What one fn does with its names. `variants` and `ro` are borrowed: the pass builds one
/// `Facts` per fn and cloning those maps (one entry per fn of the program) each time made the
/// pass quadratic (seconds on `selfhost/main.sal`).
struct Facts<'a> {
    escaped: HashSet<String>,
    /// The whole value was stored or returned. A Copy field read is not here, so a function
    /// that only reads `p.n` does not keep `p`.
    kept: HashSet<String>,
    bindings: HashMap<String, u32>,
    variants: &'a Variants,
    /// Containers that received a value not known to be fresh.
    tainted: HashSet<String>,
    /// `match x` over a local: the names its variant patterns bind.
    matches: Vec<(String, Vec<String>)>,
    ro: &'a ReadOnly,
    /// Names that escape only at whole statements of their own loop depth: the local still
    /// drops, guarded by a flag cleared right after each such statement.
    soft: HashSet<String>,
    /// Statement (span) -> names escaping at it.
    sites: HashMap<(u32, u32), Vec<String>>,
    cur: Option<(u32, u32)>,
    /// Inside blocks `xform_block` does not visit: nothing there can clear a flag.
    opaque: u32,
    loop_depth: u32,
    /// Inside a branch of an `if` (and not in a loop under it): a tail that is a local moves it
    /// on that path only, behind its flag (SPEC «Memoria»: Rust's drop flags).
    branch_depth: u32,
    /// The fn has a `return`: some path may leave before its tail runs.
    returns: bool,
    /// In the tail of the fn or of a branch, which only some paths reach: what it moves keeps
    /// its flag for the others, structs apart (`block_with`).
    tail_move: bool,
    /// Locals moved as the tail of a branch (`branch_depth`): only some paths move them.
    branch_moved: HashSet<String>,
    /// `match`es whose arms were walked as branches (`walk_match_top`): `xform_expr` gives the
    /// block of each arm its own scope, as it does for the branches of an `if`.
    branch_matches: HashSet<(u32, u32)>,
    bind_depth: HashMap<String, u32>,
    /// The branch depth each name was first bound at: a move in a deeper branch moves it on
    /// that path only (`branch_moved`).
    bind_branch: HashMap<String, u32>,
    /// Inside a struct constructor call: value arguments move out fully (not soft).
    hard_move: u32,
    /// Parameter types. Storing one of these in a list moves a value this function owns.
    param_tys: HashMap<String, Type>,
    /// Struct copies (`list_get`) passed to a user fn: only the fields move; the malloc box stays.
    box_shell: HashSet<String>,
    /// Locals bound to a payload `enum_take` moved out of an enum (or moved from one): the box is
    /// theirs, and a move hands it on whole, never its shell apart.
    taken: HashSet<String>,
    /// The uses that move a whole local, as `check_borrows` publishes them: (name, span). `None`
    /// when no program was checked.
    pub_moves: Option<HashSet<(String, u32, u32)>>,
    /// The locals the borrow checker says this fn moves (`None`: no program was checked).
    moved: Option<HashSet<String>>,
}

impl Facts<'_> {
    fn bind(&mut self, name: &str) {
        *self.bindings.entry(name.to_string()).or_insert(0) += 1;
        let d = self.loop_depth;
        self.bind_depth.entry(name.to_string()).or_insert(d);
        let b = self.branch_depth;
        self.bind_branch.entry(name.to_string()).or_insert(b);

    }

    fn escapes(&self, name: &str) -> bool {
        self.escaped.contains(name) || self.soft.contains(name)
    }
}

fn stmt_key(sp: Span) -> (u32, u32) {
    (sp.start, sp.end)
}

/// The local behind a handle expression (`str_as_int(&s)`, also `s.to_int()`, desugared before
/// this pass): the address of `s`'s bytes as an `Int`.
fn str_handle_local(e: &Expr) -> Option<String> {
    let Expr::Call { func, args, .. } = e else { return None };
    if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == "str_as_int") {
        return None;
    }
    let mut cur = args.first()?;
    while let Expr::Unary { expr, .. } = cur {
        cur = expr;
    }
    match cur {
        Expr::Ident { name, .. } => Some(name.clone()),
        _ => None,
    }
}

fn arg(a: &Expr, mov: ArgMove, f: &mut Facts) {
    let safe = mov == ArgMove::Read;
    // A field read in a moving position (`return t.name`, `x = t.name`, an argument the callee
    // keeps) hands out a value that aliases the base: the base must not be released.
    if !safe {
        let mut root: &Expr = a;
        let mut is_field = false;
        while let Expr::Field { base, .. } = root {
            root = base;
            is_field = true;
        }
        // A Copy leaf (`return p.n`) aliases nothing on the heap: the base stays releasable. A
        // non-Copy field (`P(p.name, p.n)`) shares the caller's pointer: the base escapes so
        // this function does not release it, but it is not `kept`. Only the parameter ident
        // itself, stored or returned, makes the caller clone.
        if let (true, Expr::Ident { name, .. }) = (is_field && !expr_is_copy_scalar(a), root) {
            f.escaped.insert(name.clone());
        }
    }
    if let Expr::Ident { name, .. } = a {
        if !safe && !expr_is_copy_scalar(a) {
            f.kept.insert(name.clone());
            // A value moved into a struct inside a branch below the one that bound it is moved
            // on that path only: it takes a flag like any other move (Rust's drop flags).
            let branch_move = f.cur.is_some()
                && f.bind_depth.get(name).is_some_and(|d| *d == f.loop_depth)
                && f.bind_branch.get(name).is_some_and(|b| *b < f.branch_depth);
            if (f.hard_move > 0 && !f.tail_move && !branch_move) || f.tail_move && is_struct_value(a) {
                f.escaped.insert(name.clone());
                f.soft.remove(name);
            } else {
                let sp = a.span();
                let published = f.pub_moves.as_ref().is_none_or(|m| m.contains(&(name.clone(), sp.start, sp.end)));
                match f.cur {
                    // A use the borrow checker does not publish as a move does not move it.
                    Some(_) if !published && f.bind_depth.get(name).is_some_and(|d| *d == f.loop_depth) => {}
                    Some(key) if f.bind_depth.get(name).is_some_and(|d| *d == f.loop_depth) => {
                        f.soft.insert(name.clone());
                        // Moved in a branch below the one that bound it: on that path only.
                        if f.bind_branch.get(name).is_some_and(|b| *b < f.branch_depth) {
                            f.branch_moved.insert(name.clone());
                        }
                        if mov == ArgMove::TakeFields && !f.taken.contains(name) {
                            f.box_shell.insert(name.clone());
                        }
                        let v = f.sites.entry(key).or_default();
                        if !v.contains(name) {
                            v.push(name.clone());
                        }
                    }
                    _ => {
                        f.escaped.insert(name.clone());
                        if mov == ArgMove::TakeFields && !f.taken.contains(name) {
                            f.box_shell.insert(name.clone());
                        }
                    }
                }
            }
        }
    } else {
        expr(a, f);
    }
}

fn expr(e: &Expr, f: &mut Facts) {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => {}
        // A Copy scalar read aliases nothing on the heap, so it does not escape
        // (a payload `Some(v) => v` of an `Option[Int]` leaves the box releasable).
        Expr::Ident { name, .. } => {
            if !expr_is_copy_scalar(e) {
                f.escaped.insert(name.clone());
            }
        }
        Expr::Call { func, args, .. } => {
            // `Rows(v)` of a frame reads its columns: `v` stays the local's (SPEC «Memoria»).
            let borrow = matches!(func.as_ref(), Expr::Ident { name, .. } if borrows_args(name) || is_frame_ctor(name));
            // Constructor arguments are hard moves. Names of another module are qualified (`mod__P`).
            let hard = matches!(func.as_ref(), Expr::Ident { name, .. }
                if is_ownable_struct(name) || is_ownable_struct(name.rsplit("__").next().unwrap_or(name)));
            if hard {
                f.hard_move += 1;
            }
            if !matches!(func.as_ref(), Expr::Ident { .. }) {
                expr(func, f);
            }
            let ro = match func.as_ref() {
                Expr::Ident { name, .. } => f.ro.get(name).cloned(),
                _ => None,
            };
            let callee = match func.as_ref() {
                Expr::Ident { name, .. } => name.as_str(),
                _ => "",
            };
            if callee == "list_push_share" {
                if let Some(Expr::Ident { name: xs, .. }) = args.first() {
                    f.tainted.insert(xs.clone());
                }
            }
            for (i, a) in args.iter().enumerate() {
                let reads = ro.as_ref().and_then(|r| r.get(i)).copied().unwrap_or(false);
                // `enum_set(e, i, v)` borrows the box and moves `v` into a slot (runtime
                // stores the handle; freeing `v` afterwards is use-after-free).
                let enum_set_take = callee == "enum_set" && i == 2;
                let enum_set_borrow = callee == "enum_set" && i != 2;
                // `dict_put(d, k, v)` reads the key (the dict stores its own copy) and moves `v`.
                // `ch.send(v)` lends the channel and moves `v`.
                let dict_key = reads_key_arg(callee, i) || (callee == "chan_send" && i == 0);
                // A `Dict` value, a `List` element, a `vec_push`/`map_put` value or a variant
                // payload stores the handle as a plain `Int` and owns no text: the String is
                // released in its scope (SPEC «Frontera de asas»).
                let stores = ((callee == "dict_put" && i == 2)
                    || (callee == "list_push" && i == 1)
                    || (callee == "list_set" && i == 2)
                    || (callee == "vec_push" && i == 1)
                    || (callee == "map_put" && i == 2)
                    || f.variants.contains_key(callee))
                    && str_handle_local(a).is_some();
                let mov = if enum_set_take {
                    ArgMove::TransferBox
                } else if stores || enum_set_borrow || dict_key || borrow || reads {
                    ArgMove::Read
                } else if hard || callee_transfers_struct_box(callee) || f.variants.contains_key(callee) {
                    // A variant keeps the struct's whole box as its payload (`sal_enum_set_struct_glue`).
                    ArgMove::TransferBox
                } else {
                    ArgMove::TakeFields
                };
                arg(a, mov, f);
            }
            if hard {
                f.hard_move -= 1;
            }
        }
        Expr::Lambda { params, body, .. } => {
            for p in params {
                f.bind(p);
            }
            f.opaque += 1;
            expr(body, f);
            f.opaque -= 1;
        }
        Expr::Binary { left, right, .. } => {
            arg(left, ArgMove::Read, f);
            arg(right, ArgMove::Read, f);
        }
        Expr::Unary { expr: x, .. } => arg(x, ArgMove::Read, f),
        Expr::Block(b) => {
            f.opaque += 1;
            block(b, f);
            f.opaque -= 1;
        }
        Expr::On { body, kernel_index, .. } => {
            if let Some(k) = kernel_index {
                for n in &k.names {
                    f.bind(n);
                }
            }
            f.opaque += 1;
            block(body, f);
            f.opaque -= 1;
        }
        Expr::To { expr: x, .. } => arg(x, ArgMove::TakeFields, f),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    arg(c, ArgMove::TakeFields, f);
                }
            }
        }
        Expr::Field { base, .. } => arg(base, ArgMove::Read, f),
        Expr::Match { scrutinee, arms, .. } => {
            // Variant patterns only read the box; a bare binding aliases the whole value.
            let binds_whole = arms.iter().any(|a| {
                matches!(&a.pattern, Pattern::Ident(n, _) if !f.variants.contains_key(n))
            });
            if let Expr::Ident { name, .. } = scrutinee.as_ref() {
                let mut bound = Vec::new();
                for a in arms {
                    arm_bound_names(a, f.variants, &mut bound);
                }
                f.matches.push((name.clone(), bound));
            }
            arg(
                scrutinee,
                if binds_whole { ArgMove::TakeFields } else { ArgMove::Read },
                f,
            );
            f.opaque += 1;
            for a in arms {
                pattern(&a.pattern, f);
                expr(&a.body, f);
            }
            f.opaque -= 1;
        }
        Expr::If { .. } => {
            f.opaque += 1;
            walk_if(e, false, f);
            f.opaque -= 1;
        }
        Expr::Try { expr: x, .. } => arg(x, ArgMove::TakeFields, f),
    }
}

/// The branches of an `if`; `xform_block` visits them when the `if` is a whole statement
/// expression, a `let` or assignment value, or a block tail. With `discard` the `if` is a
/// statement whose value nobody reads, so each branch's tail is a statement too: the tail
/// `xs.push(v)` only borrows `xs`, as it does on a line of its own.
fn walk_if(e: &Expr, discard: bool, f: &mut Facts) {
    let Expr::If { cond, then_block, elsifs, else_block, .. } = e else {
        return;
    };
    arg(cond, ArgMove::Read, f);
    f.branch_depth += 1;
    let mut paths = PathBinds::start(f);
    block_with(then_block, discard, f);
    paths.next(f);
    for a in elsifs {
        arg(&a.cond, ArgMove::Read, f);
        block_with(&a.body, discard, f);
        paths.next(f);
    }
    if let Some(b) = else_block {
        block_with(b, discard, f);
        paths.next(f);
    }
    paths.finish(f);
    f.branch_depth -= 1;
}

/// Bindings counted per path through the branches of an `if` or a `match`: each branch starts
/// from the count before them, and afterwards a name has the most any one branch gave it. The
/// same name bound in two sibling branches is two locals, each bound once (SPEC «Memoria», as
/// two `let`s in the arms of a Rust `if`), not a rebinding of one.
struct PathBinds {
    base: HashMap<String, u32>,
    most: HashMap<String, u32>,
}

impl PathBinds {
    fn start(f: &Facts) -> Self {
        PathBinds { base: f.bindings.clone(), most: f.bindings.clone() }
    }

    /// Closes the branch just walked and starts the next one from the count before the branches.
    fn next(&mut self, f: &mut Facts) {
        for (n, c) in std::mem::replace(&mut f.bindings, self.base.clone()) {
            let m = self.most.entry(n).or_insert(0);
            *m = (*m).max(c);
        }
    }

    fn finish(self, f: &mut Facts) {
        f.bindings = self.most;
    }
}

/// The local a `match` arm hands out whole: its body is the name (`0 => a`), or a block whose
/// only content is that name, and the arm's pattern does not bind it (a payload is not a local
/// of the fn). `xform_expr` clears its flag there.
fn arm_moved_local(arm: &MatchArm) -> Option<&Expr> {
    let e = match &arm.body {
        e @ Expr::Ident { .. } => e,
        Expr::Block(b) if b.stmts.is_empty() => b.tail.as_deref().filter(|t| matches!(t, Expr::Ident { .. }))?,
        _ => return None,
    };
    let Expr::Ident { name, .. } = e else { return None };
    (!pattern_binds(&arm.pattern, name)).then_some(e)
}

/// The body of a `match` arm as a block: its own block, or one whose only content is the body.
fn arm_block(body: &Expr) -> Block {
    match body {
        Expr::Block(b) => b.clone(),
        e => Block { stmts: Vec::new(), tail: Some(Box::new(e.clone())), span: e.span() },
    }
}

fn pattern_binds(p: &Pattern, name: &str) -> bool {
    match p {
        Pattern::Ident(n, _) => n == name,
        Pattern::Variant { args, .. } => args.iter().any(|a| pattern_binds(a, name)),
        _ => false,
    }
}

/// A `match` in a position `xform_expr` rewrites: an arm that hands out a local moves it on that
/// path only, behind its flag, like the tail of an `if` branch. Any other arm stays opaque.
fn walk_match_top(e: &Expr, discard: bool, f: &mut Facts) {
    let Expr::Match { arms, .. } = e else { return };
    let block_arm = arms.iter().any(|a| matches!(a.body, Expr::Block(_)) && arm_moved_local(a).is_none());
    if (!block_arm && !arms.iter().any(|a| arm_moved_local(a).is_some())) || f.opaque > 0 {
        expr(e, f);
        return;
    }
    let Expr::Match { scrutinee, arms, span } = e else { return };
    if block_arm {
        f.branch_matches.insert(stmt_key(*span));
    }
    let binds_whole = arms
        .iter()
        .any(|a| matches!(&a.pattern, Pattern::Ident(n, _) if !f.variants.contains_key(n)));
    if let Expr::Ident { name, .. } = scrutinee.as_ref() {
        let mut bound = Vec::new();
        for a in arms {
            arm_bound_names(a, f.variants, &mut bound);
        }
        f.matches.push((name.clone(), bound));
    }
    arg(scrutinee, if binds_whole { ArgMove::TakeFields } else { ArgMove::Read }, f);
    let mut paths = block_arm.then(|| PathBinds::start(f));
    for a in arms {
        pattern(&a.pattern, f);
        if let Some(Expr::Ident { name, span }) = arm_moved_local(a) {
            let outer = f.cur;
            f.cur = Some(stmt_key(*span));
            arg(&Expr::Ident { name: name.clone(), span: *span }, ArgMove::TakeFields, f);
            f.branch_moved.insert(name.clone());
            f.cur = outer;
        } else if block_arm {
            // With an arm that has a block of its own, every arm is a branch, as the blocks of
            // an `if` are (`walk_if`): the locals its block binds are its own and go at its end
            // (SPEC «Memoria»). An arm without a block is a block with only a tail (`arm_block`).
            f.branch_depth += 1;
            block_with(&arm_block(&a.body), discard, f);
            f.branch_depth -= 1;
        } else {
            f.opaque += 1;
            expr(&a.body, f);
            f.opaque -= 1;
        }
        if let Some(p) = paths.as_mut() {
            p.next(f);
        }
    }
    if let Some(p) = paths {
        p.finish(f);
    }
}

/// An expression in a position `xform_expr` rewrites.
fn top(e: &Expr, mov: ArgMove, f: &mut Facts) {
    if matches!(e, Expr::If { .. }) {
        walk_if(e, false, f);
    } else if matches!(e, Expr::Match { .. }) {
        walk_match_top(e, false, f);
    } else {
        arg(e, mov, f);
    }
}

/// The names an arm's pattern binds to owned fields that its body moves out: only those alias
/// the box after the arm.
fn arm_bound_names(a: &MatchArm, variants: &Variants, out: &mut Vec<String>) {
    let mut bound = Vec::new();
    bound_names(&a.pattern, variants, &mut bound);
    out.extend(bound.into_iter().filter(|n| leaves(&a.body, n, true, variants)));
}

fn block_mentions(b: &Block, name: &str) -> bool {
    b.stmts.iter().any(|st| match st {
        Stmt::Let { init: e, .. } | Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => mentions(e, name),
        Stmt::Assign { target, value, .. } => mentions(target, name) || mentions(value, name),
        Stmt::While { cond, body, .. } => mentions(cond, name) || block_mentions(body, name),
        Stmt::Return { value: None, .. } | Stmt::Break { .. } => false,
        Stmt::For { .. } | Stmt::InlineFor { .. } | Stmt::Parallel { .. } => true,
    }) || b.tail.as_ref().is_some_and(|t| mentions(t, name))
}

/// `e` hands `name`, or a field of it that owns memory, to another place. A reference does not:
/// it cannot outlive the local it came from (`E_BORROW`). `moves`: the value of `e` is kept.
fn leaves(e: &Expr, name: &str, moves: bool, variants: &Variants) -> bool {
    let go = |e: &Expr, moves: bool| leaves(e, name, moves, variants);
    let block = |b: &Block, moves: bool| {
        b.stmts.iter().any(|st| match st {
            Stmt::Let { init: e, .. } | Stmt::Assign { value: e, .. } | Stmt::Return { value: Some(e), .. } => go(e, true),
            Stmt::Expr(e) => go(e, false),
            Stmt::While { cond, body, .. } => {
                go(cond, false) || go(&Expr::Block(body.clone()), false)
            }
            Stmt::Return { value: None, .. } | Stmt::Break { .. } => false,
            Stmt::For { .. } | Stmt::InlineFor { .. } | Stmt::Parallel { .. } => true,
        }) || b.tail.as_ref().is_some_and(|t| go(t, moves))
    };
    match e {
        Expr::Ident { name: n, .. } => moves && n == name && !expr_is_copy_scalar(e),
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => false,
        Expr::Field { base, .. } => go(base, moves && !expr_is_copy_scalar(e)),
        Expr::Unary { expr: x, .. } => go(x, false),
        Expr::To { expr: x, .. } | Expr::Try { expr: x, .. } => go(x, true),
        Expr::Binary { left, right, .. } => go(left, false) || go(right, false),
        Expr::Call { func, args, .. } => {
            go(func, false) || args.iter().enumerate().any(|(i, a)| go(a, !only_reads(func, i)))
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            go(cond, false)
                || block(then_block, moves)
                || elsifs.iter().any(|a| go(&a.cond, false) || block(&a.body, moves))
                || else_block.as_ref().is_some_and(|b| block(b, moves))
        }
        Expr::Match { scrutinee, arms, .. } => {
            let inner = matches!(scrutinee.as_ref(), Expr::Ident { name: n, .. } if n == name)
                && arms.iter().any(|a| {
                    let mut bound = Vec::new();
                    arm_bound_names(a, variants, &mut bound);
                    !bound.is_empty() || matches!(&a.pattern, Pattern::Ident(n, _) if !variants.contains_key(n))
                });
            inner || go(scrutinee, false) || arms.iter().any(|a| go(&a.body, moves))
        }
        Expr::Block(b) | Expr::On { body: b, .. } => block(b, moves),
        Expr::TensorLit { rows, .. } => rows.iter().flatten().any(|x| go(x, true)),
        Expr::Lambda { body, .. } => mentions(body, name),
    }
}

/// Argument `i` of a call to `func` is only read: a builtin that borrows, or a `&T` parameter of a
/// user fn (the receiver of a `&self` method is passed without the `&`).
fn only_reads(func: &Expr, i: usize) -> bool {
    matches!(func, Expr::Ident { name, .. } if borrows_args(name) || lends_to_user_fn(name, i))
}

/// `name` appears in `e`, at any depth.
fn mentions(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Ident { name: n, .. } => n == name,
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => false,
        Expr::Field { base: x, .. } | Expr::Unary { expr: x, .. } | Expr::To { expr: x, .. } | Expr::Try { expr: x, .. } => {
            mentions(x, name)
        }
        Expr::Binary { left, right, .. } => mentions(left, name) || mentions(right, name),
        Expr::Call { func, args, .. } => mentions(func, name) || args.iter().any(|a| mentions(a, name)),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            mentions(cond, name)
                || block_mentions(then_block, name)
                || elsifs.iter().any(|a| mentions(&a.cond, name) || block_mentions(&a.body, name))
                || else_block.as_ref().is_some_and(|b| block_mentions(b, name))
        }
        Expr::Match { scrutinee, arms, .. } => {
            mentions(scrutinee, name) || arms.iter().any(|a| mentions(&a.body, name))
        }
        Expr::Block(b) | Expr::On { body: b, .. } => block_mentions(b, name),
        Expr::TensorLit { rows, .. } => rows.iter().flatten().any(|x| mentions(x, name)),
        Expr::Lambda { body, .. } => mentions(body, name),
    }
}

fn bound_names(p: &Pattern, variants: &Variants, out: &mut Vec<String>) {
    if let Pattern::Variant { name, args, .. } = p {
        let owned = variants.get(name.as_str());
        for (i, a) in args.iter().enumerate() {
            match a {
                Pattern::Ident(n, _) => {
                    // A Copy field cannot alias heap memory; unknown variants stay conservative.
                    if owned.and_then(|o| o.get(i)).copied().unwrap_or(true) {
                        out.push(n.clone());
                    }
                }
                other => bound_names(other, variants, out),
            }
        }
    }
}

/// A payload bound by a pattern aliases a field of the box; if that name escapes,
/// the box can no longer be freed (nor the box of a scrutinee it came from). Only a payload the
/// borrow checker says this fn moves leaves the box: a `Copy` payload handed out as a block
/// arm's tail, or read through a field (`e.code`), is a copy, and the box is still released.
fn propagate_payload_escapes(f: &mut Facts) {
    loop {
        let mut changed = false;
        for (scrut, bound) in &f.matches {
            let moved = |b: &String| f.moved.as_ref().is_none_or(|m| m.contains(b));
            if !f.escaped.contains(scrut) && bound.iter().any(|b| f.escapes(b) && moved(b)) {
                f.escaped.insert(scrut.clone());
                changed = true;
            }
        }
        if !changed {
            return;
        }
    }
}

fn pattern(p: &Pattern, f: &mut Facts) {
    match p {
        Pattern::Wild(_) | Pattern::Int(_, _) | Pattern::Str(_, _) | Pattern::Regex(_, _) | Pattern::Symbol(_, _) => {}
        Pattern::Ident(n, _) => f.bind(n),
        Pattern::Variant { args, .. } => {
            for a in args {
                pattern(a, f);
            }
        }
    }
}

/// `list_push(xs, v)` (also `list_set`, `dict_put`) as a statement, or bound to a name, gives
/// `Unit` (SPEC «Tipos»), not an alias of `xs`: `xs` is only borrowed there.
fn push_stmt(e: &Expr, f: &mut Facts) -> bool {
    let Expr::Call { func, args, .. } = e else {
        return false;
    };
    if !matches!(func.as_ref(), Expr::Ident { name, .. } if matches!(name.as_str(), "list_push" | "list_set" | "dict_put"))
        || args.is_empty()
    {
        return false;
    }
    match &args[0] {
        Expr::Ident { .. } => {}
        inner => {
            if !push_stmt(inner, f) {
                expr(inner, f);
            }
        }
    }
    // The stored value is the last argument (`list_push(xs, v)`, `list_set(xs, i, v)`, `dict_put(d, k, v)`).
    if let (Expr::Ident { name: container, .. }, Some(v)) = (&args[0], args.last()) {
        if args.len() >= 2
            && !is_fresh_value(v)
            && !is_desc_copy(v)
            && !is_fresh_struct_ctor(v, &f.variants)
            && !is_fresh_variant_ctor(v, &f.variants)
            && !is_owned_param(v, f)
        {
            f.tainted.insert(container.clone());
        }
    }
    let callee = match func.as_ref() {
        Expr::Ident { name, .. } => name.as_str(),
        _ => "",
    };
    for (i, a) in args.iter().enumerate().skip(1) {
        // The key of `dict_put` is only read: the dict stores its own copy.
        // A container stores the handle as a plain `Int` and owns no text: the String is
        // released in its scope (SPEC «Frontera de asas»).
        let stores = ((callee == "dict_put" && i == 2)
            || (callee == "list_push" && i == 1)
            || (callee == "list_set" && i == 2)
            || (callee == "vec_push" && i == 1)
            || (callee == "map_put" && i == 2))
            && str_handle_local(a).is_some();
        let mov = if reads_key_arg(callee, i) || stores { ArgMove::Read } else { ArgMove::TransferBox };
        arg(a, mov, f);
    }
    true
}

/// An expression whose value is discarded (a statement of its own).
fn expr_stmt(e: &Expr, f: &mut Facts) {
    if !push_stmt(e, f) {
        if matches!(e, Expr::If { .. }) {
            walk_if(e, true, f);
        } else if matches!(e, Expr::Match { .. }) {
            walk_match_top(e, true, f);
        } else {
            expr(e, f);
        }
    }
}

fn block(b: &Block, f: &mut Facts) {
    block_with(b, false, f);
}

/// `discard_tail`: the block is a branch of an `if` statement, so its tail is a statement.
fn block_with(b: &Block, discard_tail: bool, f: &mut Facts) {
    for st in &b.stmts {
        let outer = f.cur;
        let live = f.opaque == 0;
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Break { .. } => {}
            Stmt::Let { name, init, span, .. } => {
                f.cur = live.then(|| stmt_key(*span));
                f.bind(name);
                note_taken(name, init, f);
                if !push_stmt(init, f) {
                    // A local keeps the handle as a plain `Int`: it owns no text (SPEC «Frontera
                    // de asas»), so the String is released in its scope.
                    let mov = if str_handle_local(init).is_some() { ArgMove::Read } else { ArgMove::TakeFields };
                    top(init, mov, f);
                }
            }
            Stmt::Expr(e) => {
                f.cur = live.then(|| stmt_key(e.span()));
                expr_stmt(e, f);
            }
            Stmt::Assign { target, value, span } => {
                f.cur = live.then(|| stmt_key(*span));
                if let Expr::Ident { name, .. } = target {
                    if !is_accumulate(name, value) {
                        f.bind(name);
                    }
                    note_taken(name, value, f);
                } else {
                    expr(target, f);
                }
                let bound = matches!(target, Expr::Ident { .. });
                if !(bound && push_stmt(value, f)) {
                    let mov = if bound && str_handle_local(value).is_some() { ArgMove::Read } else { ArgMove::TakeFields };
                    top(value, mov, f);
                }
            }
            Stmt::Return { value, span } => {
                f.cur = live.then(|| stmt_key(*span));
                if let Some(v) = value {
                    arg(v, ArgMove::TakeFields, f);
                }
            }
            Stmt::While { cond, body, .. } => {
                f.cur = None;
                arg(cond, ArgMove::Read, f);
                f.loop_depth += 1;
                let branches = std::mem::replace(&mut f.branch_depth, 0);
                block(body, f);
                f.branch_depth = branches;
                f.loop_depth -= 1;
            }
        }
        f.cur = outer;
    }
    if let (true, Some(t)) = (discard_tail, &b.tail) {
        let outer = f.cur;
        f.cur = (f.opaque == 0).then(|| stmt_key(t.span()));
        expr_stmt(t, f);
        f.cur = outer;
        return;
    }
    if let Some(t) = &b.tail {
        let outer = f.cur;
        // A plain tail is a statement of its own for the moves it makes (its flag is cleared
        // before it runs). A tail `if`/`match` keys its moves in its branches instead.
        let live = f.opaque == 0;
        // The tail of the fn moves a local out like `return x` does. When another path leaves
        // without moving it (an earlier `return`, a sibling branch), or the local is bound more
        // than once, it keeps its flag until then: that path, and each reassignment, releases it.
        // A struct is left to the glue of the lowering (`clear_moved` frees its box, which the
        // tail still has to read).
        let branch_local = f.branch_depth > 0 && matches!(t.as_ref(), Expr::Ident { .. });
        let keyed = is_moving_tail(t) || branch_local;
        let paths = f.branch_depth > 0 || f.loop_depth == 0 && f.returns;
        let moved_out = match t.as_ref() {
            Expr::Ident { name, .. } => {
                paths || f.loop_depth == 0 && f.bindings.get(name).is_some_and(|n| *n > 1)
            }
            Expr::Call { .. } => paths,
            _ => false,
        };
        f.cur = (live && (keyed || moved_out)).then(|| stmt_key(t.span()));
        let outer_tail = std::mem::replace(&mut f.tail_move, live && !keyed && moved_out);
        // A struct a branch hands over whole crosses the merge in its box, as Rust moves it: no
        // shell of it is released on that path (`box_shell` is for fields a call takes).
        let shell_before = match t.as_ref() {
            Expr::Ident { name, .. } => f.box_shell.contains(name),
            _ => true,
        };
        top(t, ArgMove::TakeFields, f);
        if let (true, Expr::Ident { name, .. }) = (branch_local && live, t.as_ref()) {
            f.branch_moved.insert(name.clone());
            if !shell_before {
                f.box_shell.remove(name);
            }
        }
        f.tail_move = outer_tail;
        f.cur = outer;
    }
}

/// `name = enum_take(t, i)`, or `name = s` with `s` such a local (`Facts::taken`).
fn note_taken(name: &str, init: &Expr, f: &mut Facts) {
    let taken = match init {
        Expr::Call { func, .. } => matches!(func.as_ref(), Expr::Ident { name, .. } if name == "enum_take"),
        Expr::Ident { name: src, .. } => f.taken.contains(src),
        _ => false,
    };
    if taken {
        f.taken.insert(name.to_string());
    }
}

fn is_control_expr(e: &Expr) -> bool {
    matches!(e, Expr::If { .. } | Expr::Match { .. })
}

/// `e` is a struct by its inferred type.
fn is_struct_value(e: &Expr) -> bool {
    matches!(type_at(e), Some(Type::Named { name, .. })
        if STRUCT_NAMES.with(|s| s.borrow().contains(&name)))
}

/// A tail whose moves are its own statement's moves: a call of a fn, or an operator over
/// operands that may call one (`keep(w) + 1`). Its flags are cleared before it runs, so a local
/// it moves on one branch is still released behind its flag on the others (SPEC «Memoria»).
fn is_moving_tail(e: &Expr) -> bool {
    is_call_tail(e) || matches!(e, Expr::Binary { .. } | Expr::Unary { .. })
}

/// A tail that calls a function: the arguments it moves are its own statement's moves.
fn is_call_tail(e: &Expr) -> bool {
    // Struct and variant constructors are calls too, but they build a value, not a call that
    // moves its arguments: their names start with an uppercase letter. A method or `static`
    // (`Type__name`) is a call although its type starts with one.
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. }
        if name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_') || name.contains("__")))
}

/// `x = x + …` with `x` the leftmost leaf: the same binding, which the `+` consumes and
/// replaces (an owned `String` accumulator, or a numeric update). Not when `x` holds a
/// reference: then the assignment binds `x` to a new value (SPEC «Expresiones»).
fn is_accumulate(name: &str, value: &Expr) -> bool {
    crate::string_expr::accumulates_into(name, value, expr_is_ref)
}

/// The expression's inferred type is a reference (`&T` / `&mut T`).
fn expr_is_ref(e: &Expr) -> bool {
    let sp = e.span();
    EXPR_TYPES.with(|t| matches!(t.borrow().get(&(sp.start, sp.end)), Some(Type::Ref { .. })))
}

/// The expression's inferred type is `String` (also behind a reference).
fn expr_is_string(e: &Expr) -> bool {
    let sp = e.span();
    EXPR_TYPES.with(|t| t.borrow().get(&(sp.start, sp.end)).is_some_and(crate::string_expr::is_string_type))
}

struct Ctx<'a> {
    facts: Facts<'a>,
    params: HashSet<String>,
    /// Names first bound to a reference (a `&` parameter, `t = xs.get(0)`) and then, once, to
    /// an owned value at the top level of the fn: that value is the fn's, released at the end.
    /// Their reference bindings do not count as bindings of an owned value.
    ref_then_owned: HashMap<String, u32>,
    live: Vec<(String, &'static str, bool)>,
    tmp: u32,
    /// Locals built as `list_new_owned[E]()`: enum lists the pass releases (see `own_enum_list`).
    owned_elems: HashMap<String, &'static str>,
    /// Struct copies whose box was freed right after a scalarizing call (`clear_moved`).
    shell_freed: HashSet<String>,
    /// Locals bound to `xs.pop()`: the box of the element is theirs, and the scalarizing call
    /// that moves one frees it (`slots_of_moved` in src/scalarize.rs), so `clear_moved` does not.
    popped: HashSet<String>,
    /// Locals bound more than once whose every binding is a fresh value of one kind: a
    /// reassignment releases the old value first (SPEC «Liberación»).
    rebound: HashSet<String>,
    /// Locals declared `let x: any[P] = …`: each binding is a box the local owns, and a
    /// reassignment (`x = T(..)`, boxed by the coercion) releases the old box first.
    any_locals: HashSet<String>,
    /// Locals bound to fresh values and to references (`mixed_locals`), with their release.
    mixed: HashMap<String, &'static str>,
    /// Struct values the fn owns (a by-value parameter, a local bound once to a constructor or
    /// to a user fn's result): `n = p.name` moves the field out, the struct tail of the lowering
    /// skips it (`FieldReads`), and `n` releases it (SPEC «Memoria»: partial move).
    owned_structs: HashSet<String>,
}

/// The struct values `f` owns whose fields can be moved out (`Ctx::owned_structs`).
fn owned_struct_locals(f: &FnDef) -> HashSet<String> {
    let is_struct = |t: &Type| {
        matches!(t, Type::Named { name, args, .. } if args.is_empty() && STRUCT_NAMES.with(|s| s.borrow().contains(name)))
    };
    let mut out: HashSet<String> = f.params.iter().filter(|p| is_struct(&p.ty)).map(|p| p.name.clone()).collect();
    let mut inits = HashMap::new();
    binding_inits(&f.body, &mut inits);
    for (name, es) in inits {
        let [init] = es.as_slice() else { continue };
        let Expr::Call { func, .. } = init else { continue };
        let Expr::Ident { name: callee, .. } = func.as_ref() else { continue };
        let maker = STRUCT_NAMES.with(|s| s.borrow().contains(callee)) || USER_FNS.with(|u| u.borrow().contains(callee));
        if maker && type_at(init).is_some_and(|t| is_struct(&t)) && !f.params.iter().any(|p| p.name == name) {
            out.insert(name);
        }
    }
    out
}

/// Names bound first to references and then exactly once to an owned value, every binding a
/// statement of the fn body itself (none nested, so the owned value lives to the end of the fn):
/// name -> how many of its bindings (the parameter's own included) are references.
fn ref_then_owned(f: &FnDef) -> HashMap<String, u32> {
    let mut all: HashMap<String, Vec<&Expr>> = HashMap::new();
    binding_inits(&f.body, &mut all);
    let mut refs: HashMap<String, u32> = HashMap::new();
    for p in &f.params {
        if matches!(p.ty, Type::Ref { .. }) {
            refs.insert(p.name.clone(), 1);
        }
    }
    let mut owned: HashMap<String, u32> = HashMap::new();
    let mut top: HashMap<String, usize> = HashMap::new();
    let mut bad: HashSet<String> = HashSet::new();
    for st in &f.body.stmts {
        let (name, init) = match st {
            Stmt::Let { name, init, .. } => (name, init),
            Stmt::Assign { target: Expr::Ident { name, .. }, value, .. } if !is_accumulate(name, value) => (name, value),
            _ => continue,
        };
        *top.entry(name.clone()).or_default() += 1;
        if expr_is_ref(init) {
            // A reference after the owned value would leave it unreleased or released twice.
            if owned.contains_key(name) {
                bad.insert(name.clone());
            }
            *refs.entry(name.clone()).or_default() += 1;
        } else {
            *owned.entry(name.clone()).or_default() += 1;
        }
    }
    refs.into_iter()
        .filter(|(n, _)| {
            !bad.contains(n)
                && owned.get(n) == Some(&1)
                && all.get(n).map_or(0, Vec::len) == top.get(n).copied().unwrap_or(0)
        })
        .collect()
}

/// Every `name = init` of `b` (declarations and reassignments, not the in-place `x = x + …`).
fn binding_inits<'a>(b: &'a Block, out: &mut HashMap<String, Vec<&'a Expr>>) {
    fn in_expr<'a>(e: &'a Expr, out: &mut HashMap<String, Vec<&'a Expr>>) {
        match e {
            Expr::Block(b) | Expr::On { body: b, .. } => binding_inits(b, out),
            Expr::If { then_block, elsifs, else_block, .. } => {
                binding_inits(then_block, out);
                for el in elsifs {
                    binding_inits(&el.body, out);
                }
                if let Some(b) = else_block {
                    binding_inits(b, out);
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms {
                    in_expr(&a.body, out);
                }
            }
            _ => {}
        }
    }
    for st in &b.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Let { name, init, .. } => {
                out.entry(name.clone()).or_default().push(init);
                in_expr(init, out);
            }
            Stmt::Assign { target, value, .. } => {
                if let Expr::Ident { name, .. } = target {
                    if !is_accumulate(name, value) {
                        out.entry(name.clone()).or_default().push(value);
                    }
                }
                in_expr(value, out);
            }
            Stmt::Expr(e) => in_expr(e, out),
            Stmt::While { body, .. } => binding_inits(body, out),
            Stmt::Return { value: Some(v), .. } => in_expr(v, out),
            Stmt::Return { .. } | Stmt::Break { .. } => {}
        }
    }
    if let Some(t) = &b.tail {
        in_expr(t, out);
    }
}

/// The locals declared with an `any[P]` type (`let b: any[P] = …`), at any depth.
fn any_locals(body: &Block) -> HashSet<String> {
    fn walk(b: &Block, out: &mut HashSet<String>) {
        for st in &b.stmts {
            if let Stmt::Let { name, ty: Some(Type::Named { name: t, .. }), .. } = st {
                if t == "any" {
                    out.insert(name.clone());
                }
            }
            let e = match st {
                Stmt::Let { init, .. } => Some(init),
                Stmt::Expr(e) => Some(e),
                Stmt::Assign { value, .. } => Some(value),
                Stmt::While { body, .. } => {
                    walk(body, out);
                    None
                }
                _ => None,
            };
            if let Some(e) = e {
                walk_expr(e, out);
            }
        }
        if let Some(t) = &b.tail {
            walk_expr(t, out);
        }
    }
    fn walk_expr(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::Block(b) | Expr::On { body: b, .. } => walk(b, out),
            Expr::If { then_block, elsifs, else_block, .. } => {
                walk(then_block, out);
                for el in elsifs {
                    walk(&el.body, out);
                }
                if let Some(b) = else_block {
                    walk(b, out);
                }
            }
            Expr::Match { arms, .. } => {
                for a in arms {
                    walk_expr(&a.body, out);
                }
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    walk(body, &mut out);
    out
}

fn rebound_locals(body: &Block, variants: &Variants) -> HashSet<String> {
    let mut inits = HashMap::new();
    binding_inits(body, &mut inits);
    inits
        .into_iter()
        .filter(|(name, es)| {
            if es.len() < 2 {
                return false;
            }
            let Some(k) = rebind_kind(es[0], variants) else { return false };
            matches!(k, "free" | "list_free" | "dict_free" | "bytes_free" | "tensor_free" | "enum_free")
                && es.iter().all(|e| {
                    struct_copy_kind(name, e).is_none()
                        && !matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop"))
                        && rebind_kind(e, variants) == Some(k)
                })
        })
        .map(|(n, _)| n)
        .collect()
}

/// The release of a value a rebound local takes: a fresh one (`fresh_kind`), or a variant
/// without payload (`x = Null`), a tag `sal_enum_free` ignores.
fn rebind_kind(e: &Expr, variants: &Variants) -> Option<&'static str> {
    match e {
        Expr::Ident { name, .. } if is_variant_ctor(name) => {
            matches!(type_at(e), Some(Type::Named { name: ty, .. }) if is_ownable_enum(&ty)).then_some("enum_free")
        }
        _ => fresh_kind(e, variants).map(|(k, _)| k),
    }
}

/// Locals bound both to fresh values of one kind and to references to the same type
/// (`v = x.clone()`, then `v = xs.get(0)` on some path): the local owns its value only while its
/// flag says so, and each binding releases the value it replaces (SPEC «Memoria»).
fn mixed_locals(f: &FnDef, variants: &Variants) -> HashMap<String, &'static str> {
    let mut inits = HashMap::new();
    binding_inits(&f.body, &mut inits);
    let mut out = HashMap::new();
    for (name, es) in inits {
        if f.params.iter().any(|p| p.name == name) {
            continue;
        }
        let (refs, owned): (Vec<&Expr>, Vec<&Expr>) = es.iter().copied().partition(|e| expr_is_ref(e));
        let Some(first) = owned.first() else { continue };
        let Some(k) = rebind_kind(first, variants) else { continue };
        let ty = type_at(first).map(|t| crate::fmt::type_text(&t));
        let same_type = |e: &Expr| matches!(type_at(e), Some(Type::Ref { inner, .. }) if Some(crate::fmt::type_text(&inner)) == ty);
        if !refs.is_empty()
            && ty.is_some()
            && matches!(k, "free" | "list_free" | "dict_free" | "bytes_free" | "enum_free")
            && owned.iter().all(|e| struct_copy_kind(&name, e).is_none() && rebind_kind(e, variants) == Some(k))
            && refs.iter().all(|e| same_type(e) && !mentions(e, &name))
        {
            out.insert(name, k);
        }
    }
    out
}

/// A `List[String]` is built owned (`+s`): a container owns its elements (SPEC «Memoria»), so
/// whoever frees the list frees its strings, also when this pass does not release the local
/// (one the fn returns). An enum list the pass releases is built as `list_new_owned` too, so the
/// lowering stores `E` and the list frees its boxes; other enum lists keep `list_new` (their
/// elements are borrowed, and `list_free` must not release them).
fn own_enum_list(name: &str, released: bool, init: &mut Expr, owned: &mut HashMap<String, &'static str>) {
    let Expr::Call { func, type_args, .. } = init else {
        return;
    };
    let Expr::Ident { name: callee, .. } = func.as_mut() else {
        return;
    };
    if callee != "list_new" {
        return;
    }
    if list_string_arg(type_args) {
        // What an owned list hands out (`list_pop`) is a fresh string of its own.
        *callee = "list_new_owned".into();
        owned.insert(name.to_string(), "free");
        return;
    }
    // A list of containers owns each element like the list of strings owns its strings: the
    // lowering sets the element glue, and a `list_pop` hands out a value of its own.
    if list_dict_arg(type_args) {
        owned.insert(name.to_string(), "dict_free");
        return;
    }
    if list_bytes_arg(type_args) {
        owned.insert(name.to_string(), "bytes_free");
        return;
    }
    if !released {
        return;
    }
    if list_enum_arg(type_args) || list_flat_arg(type_args) {
        *callee = "list_new_owned".into();
        // What an owned list hands out (`list_get`, `list_pop`) is a fresh value of its
        // element kind: a box (`enum_free`). Struct elements are tracked below.
        if list_enum_arg(type_args) {
            owned.insert(name.to_string(), "enum_free");
        } else if let Some(desc) = list_flat_desc(type_args) {
            // A struct element moved out by `list_pop`, or copied by `list_get`, is a
            // box the local releases with `struct_free` (see `struct_copy_kind`).
            owned.insert(name.to_string(), Box::leak(format!("struct:{desc}").into_boxed_str()));
        }
    }
}

/// A list that arrives owned keeps handing out owned elements (`list_pop`, SPEC «Memoria»): one
/// moved from a local whose elements the pass already tracks (`v = ks`, and the hidden local of
/// `for x in xs`), the `List[String]` that `d.keys()` / `d.values()` build (the runtime copies
/// each `String`; other values stay the dict's), and `xs.clone()`, which copies every element:
/// with the kind its source tracks, or `free` for a `List[String]`.
fn note_owned_list(name: &str, init: &Expr, owned: &mut HashMap<String, &'static str>) {
    let string_list = |span: &Span| {
        let ty = EXPR_TYPES.with(|t| t.borrow().get(&(span.start, span.end)).cloned());
        match ty {
            Some(Type::Named { name, args, .. }) if name == "List" && list_string_arg(&args.iter().cloned().map(TypeArg::Type).collect::<Vec<_>>()) => Some("free"),
            _ => None,
        }
    };
    let kind = match init {
        Expr::Ident { name: src, .. } => owned.get(src).copied(),
        Expr::Call { func, span, .. }
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_keys" || name == "dict_values") =>
        {
            string_list(span)
        }
        Expr::Call { func, args, span, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_clone") => {
            match args.first() {
                Some(Expr::Ident { name: src, .. }) if owned.contains_key(src) => owned.get(src).copied(),
                _ => string_list(span),
            }
        }
        _ => None,
    };
    if let Some(k) = kind {
        owned.insert(name.to_string(), k);
    }
}

impl Ctx<'_> {
    /// A local bound once, moved out of this scope (to a struct constructor, a callee that
    /// takes it, or by `return`), and only ever filled with fresh values or owned parameters:
    /// the new owner releases its elements (SPEC «Memoria»: a `List[String]` owns its strings),
    /// so the list is built owned (`own_inline_string_list`).
    fn moved_clean_list(&self, name: &str) -> bool {
        self.facts.moved.as_ref().is_some_and(|m| m.contains(name))
            && !self.facts.tainted.contains(name)
            && !self.params.contains(name)
            && self.facts.bindings.get(name) == Some(&1)
    }

    /// The release of a value an expression statement discards: a fresh value (see
    /// `fresh_kind`), a copy `list_get` hands out, or an element an owned list gives up
    /// (`list_pop`). `None` when the statement keeps nothing to release.
    fn discard_kind(&self, e: &Expr) -> Option<&'static str> {
        if let Expr::Call { func, args, .. } = e {
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop") {
                if let Some(Expr::Ident { name: xs, .. }) = args.first() {
                    if self.facts.bindings.get(xs) == Some(&1) {
                        if let Some(k) = self.owned_elems.get(xs) {
                            return Some(*k);
                        }
                    }
                }
            }
        }
        if let Some(k) = struct_copy_kind("", e) {
            return Some(k);
        }
        if let Expr::Match { scrutinee, .. } = e {
            if is_fresh_option(scrutinee) {
                return Some("enum_free");
            }
        }
        fresh_kind(e, &self.facts.variants).map(|(k, _)| k)
    }
}

impl Ctx<'_> {
    /// The release function for a droppable local, if `name = init` declares one.
    fn candidate(&self, name: &str, ty: &Option<Type>, init: &Expr) -> Option<(&'static str, bool)> {
        // `t = s` moves an owned local into `t`: `t` is the new owner of what `s` released (its
        // flag is cleared by that move, so `s` no longer releases it).
        if let Expr::Ident { name: src, .. } = init {
            if let Some((_, k, _)) = self.live.iter().rev().find(|(l, _, _)| l == src) {
                let ok = !self.params.contains(name)
                    && self.facts.bindings.get(name) == Some(&1)
                    && (!self.facts.escaped.contains(name) || self.facts.box_shell.contains(name));
                if !ok {
                    return None;
                }
                if self.facts.moved.as_ref().is_some_and(|m| m.contains(name)) && !self.facts.soft.contains(name) {
                    return None;
                }
                return Some((*k, self.facts.soft.contains(name)));
            }
        }
        // An `any[P]` local owns its box: annotated (`let b: any[P] = p`), or the result of a
        // call that hands one over (`k = keep(p)`).
        let any_ty = ty.clone().or_else(|| {
            let sp = init.span();
            if matches!(init, Expr::Call { .. }) {
                EXPR_TYPES.with(|m| m.borrow().get(&(sp.start, sp.end)).cloned())
            } else {
                None
            }
        });
        let any_local = self.any_locals.contains(name);
        if any_local || matches!(&any_ty, Some(Type::Named { name: n, args, .. }) if n == "any" && !args.is_empty()) {
            let flagged = (self.facts.bindings.get(name) == Some(&1) || self.rebound.contains(name))
                && (!self.facts.escaped.contains(name) || self.facts.box_shell.contains(name));
            if !self.params.contains(name) && flagged {
                return Some(("any_free", true));
            }
            if any_local {
                return None;
            }
        }
        // `list_pop(xs)` moves the element out of the list: a fresh value of the owned
        // list's element kind. `list_get` borrows and is not released here.
        let elem_release = match init {
            Expr::Call { func, args, .. }
                if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop") =>
            {
                match args.first() {
                    Some(Expr::Ident { name: xs, .. }) if self.facts.bindings.get(xs) == Some(&1) => {
                        self.owned_elems.get(xs).copied()
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(k) = self.mixed.get(name) {
            let lost = self.facts.moved.as_ref().is_some_and(|m| m.contains(name)) && !self.facts.soft.contains(name);
            let kept = !self.facts.escaped.contains(name) && !lost;
            return (ty.is_none() && kept).then_some((*k, true));
        }
        // `r = if … r0 … else f(..)`: every branch hands over an enum box the fn owns (a fresh one,
        // or a local released with `enum_free` whose flag that branch clears), so `r` owns it.
        let if_kind = if matches!(init, Expr::If { .. }) { self.hands_owned(init, &[]) } else { None };
        // `x = Null` of a rebound local: a tag its release ignores.
        let unit = if self.rebound.contains(name) && matches!(init, Expr::Ident { .. }) {
            rebind_kind(init, &self.facts.variants)
        } else {
            None
        };
        let (kind, owned) = match elem_release.or_else(|| struct_copy_kind(name, init)).or(if_kind).or(unit) {
            Some(k) => (k, false),
            None => match fresh_kind(init, &self.facts.variants)
                .or_else(|| self.moved_field_kind(init))
                .or_else(|| self.to_tensor_kind(init).then_some(("tensor_free", false)))
            {
                Some(k) => k,
                None => return self.struct_glue_candidate(name, ty, init),
            },
        };
        // SPEC «Memoria»: a moved local is never released at scope end (the new owner has it).
        // A taint from a non-fresh store only holds while the moves are not known.
        // A local moved on some path is released only where its liveness flag says it still owns
        // the value (`soft`, SPEC «Liberación de locales»: the move clears the flag).
        if self.facts.moved.as_ref().is_some_and(|m| m.contains(name)) && !self.facts.soft.contains(name) {
            return None;
        }
        if owned && self.facts.tainted.contains(name) && self.facts.moved.is_none() {
            return None;
        }
        // An annotation that names the type of the value released here (`let o: Option[P]`,
        // `let xs: List[T]`) does not change who owns it; any other one (a reference, an
        // `any[P]`) keeps the value out of this release.
        if let Some(t) = ty {
            if !annotation_matches_release(t, kind) {
                return None;
            }
        }
        let ok = !self.params.contains(name)
            && (self.binds_once(name) || self.rebound.contains(name))
            && (!self.facts.escaped.contains(name) || self.facts.box_shell.contains(name));
        ok.then_some((kind, self.facts.soft.contains(name)))
    }

    /// The release of the value `e` hands over when the fn owns it on every path: a fresh value
    /// (`fresh_kind`), a local the pass releases, or an `if` (with `else`) or block whose every
    /// branch ends in one of those. `inner` holds the locals of the enclosing branches that are
    /// bound once to a fresh value: the tail of the branch moves them out.
    fn hands_owned(&self, e: &Expr, inner: &[(String, &'static str)]) -> Option<&'static str> {
        let block = |b: &Block| {
            let mut inner = inner.to_vec();
            for st in &b.stmts {
                if let Stmt::Let { name, init, .. } | Stmt::Assign { target: Expr::Ident { name, .. }, value: init, .. } = st {
                    if self.facts.bindings.get(name) == Some(&1) {
                        if let Some((k, _)) = fresh_kind(init, &self.facts.variants) {
                            inner.push((name.clone(), k));
                        }
                    }
                }
            }
            b.tail.as_ref().and_then(|t| self.hands_owned(t, &inner))
        };
        let kind = match e {
            Expr::If { then_block, elsifs, else_block: Some(eb), .. } => {
                let k = block(then_block)?;
                (elsifs.iter().all(|a| block(&a.body) == Some(k)) && block(eb) == Some(k)).then_some(k)
            }
            Expr::Block(b) => block(b),
            Expr::Ident { name, .. } => inner
                .iter()
                .rev()
                .find(|(l, _)| l == name)
                .map(|(_, k)| *k)
                .or_else(|| self.live.iter().rev().find(|(l, _, _)| l == name).map(|(_, k, _)| *k)),
            _ => fresh_kind(e, &self.facts.variants).map(|(k, _)| k),
        };
        kind.filter(|k| matches!(*k, "free" | "list_free" | "dict_free" | "bytes_free" | "enum_free"))
    }

    /// `y = to p e` hands `y` a tensor it owns when `e` is one: a literal, a user fn's tensor
    /// result, or a local released with `tensor_free` (`to` moves it, SPEC «Memoria»).
    fn to_tensor_kind(&self, init: &Expr) -> bool {
        let Expr::To { expr, .. } = init else { return false };
        match expr.as_ref() {
            Expr::TensorLit { .. } => true,
            Expr::To { .. } => self.to_tensor_kind(expr),
            Expr::Call { func, .. } => {
                matches!(func.as_ref(), Expr::Ident { name, .. } if user_call_kind(name, expr) == Some("tensor_free"))
            }
            Expr::Ident { name: src, .. } => self.live.iter().rev().any(|(l, k, _)| l == src && *k == "tensor_free"),
            _ => false,
        }
    }

    /// `n = p.name` (`p.a.b`) on a struct the fn owns: the release of the field moved out.
    fn moved_field_kind(&self, init: &Expr) -> Option<(&'static str, bool)> {
        let Expr::Field { .. } = init else { return None };
        let mut root = init;
        while let Expr::Field { base, .. } = root {
            root = base;
        }
        let Expr::Ident { name: r, .. } = root else { return None };
        if !self.owned_structs.contains(r) {
            return None;
        }
        let kind = match type_at(init)? {
            Type::Named { name: ty, args, .. } => match ty.as_str() {
                "String" if args.is_empty() => "free",
                "List" => "list_free",
                "Dict" => "dict_free",
                "Bytes" => "bytes_free",
                _ if args.is_empty() && is_ownable_enum(&ty) => "enum_free",
                _ => return None,
            },
            _ => return None,
        };
        Some((kind, false))
    }

    /// A struct local with glue that only some paths move (a branch tail returns it): released by
    /// `drop.<S>` behind its flag on the others. One never moved stays
    /// with the struct tail of the lowering; one always moved has nothing to release.
    fn struct_glue_candidate(&self, name: &str, ty: &Option<Type>, init: &Expr) -> Option<(&'static str, bool)> {
        let sp = init.span();
        let t = ty.clone().or_else(|| EXPR_TYPES.with(|m| m.borrow().get(&(sp.start, sp.end)).cloned()))?;
        let kind = struct_glue_release(&t)?;
        let moved = self.facts.moved.as_ref().is_some_and(|m| m.contains(name));
        if is_drop_struct(&t) {
            // Moved on every path: the new owner releases it. Otherwise it is released here,
            // behind its flag only when some statement moves it (Rust's drop flags): each such
            // move is keyed (`soft`) and clears the flag.
            let soft = self.facts.soft.contains(name);
            let ok = (!moved || soft)
                && !self.facts.escaped.contains(name)
                && !self.params.contains(name)
                && self.binds_once(name);
            return ok.then_some((kind, soft));
        }
        // Every move is keyed (none `escaped`): each clears the flag, so the release behind it
        // never runs on a path that moved the value.
        let ok = moved
            && self.facts.soft.contains(name)
            && self.facts.branch_moved.contains(name)
            && !self.facts.escaped.contains(name)
            && !self.params.contains(name)
            && self.binds_once(name);
        ok.then_some((kind, true))
    }

    /// Bound once in the body (see `ref_then_owned` for names first bound to a reference).
    fn binds_once(&self, name: &str) -> bool {
        let refs = self.ref_then_owned.get(name).copied().unwrap_or(0);
        self.facts.bindings.get(name).copied() == Some(1 + refs)
    }
}

/// Whether a `let` annotated `t` holds the kind of value `kind` releases. Besides a `String`,
/// only a type that holds a `Drop` (subplan 20) for now: the selfhost keeps the others out.
fn annotation_matches_release(t: &Type, kind: &str) -> bool {
    if kind != "free" && !type_holds_drop(t) {
        return false;
    }
    match (t, kind) {
        (_, "free") => crate::string_expr::is_string_type(t),
        (Type::Named { name, .. }, "list_free") => name == "List",
        (Type::Named { name, .. }, "dict_free") => name == "Dict",
        (Type::Named { name, args, .. }, "bytes_free") => name == "Bytes" && args.is_empty(),
        (Type::Named { name, .. }, "enum_free") => is_ownable_enum(name),
        _ => false,
    }
}

fn is_copy_scalar(t: &Type) -> bool {
    matches!(t, Type::Named { name, args, .. } if args.is_empty() && matches!(name.as_str(), "Int" | "Float" | "Bool" | "Symbol"))
}

/// The expression's inferred type is `Int`, `Float`, or `Bool`. Unknown types are not Copy.
fn expr_is_copy_scalar(e: &Expr) -> bool {
    let sp = e.span();
    EXPR_TYPES.with(|t| {
        t.borrow()
            .get(&(sp.start, sp.end))
            .is_some_and(is_copy_scalar)
    })
}

/// Locals bound to a `list_get` copy of a describable struct (for box-shell release).
fn mark_box_shell_calls_expr(e: &Expr, copies: &HashMap<String, &'static str>, facts: &mut Facts) {
    match e {
        Expr::Call { func, args, .. } => {
            let user = matches!(func.as_ref(), Expr::Ident { name, .. }
                if !borrows_args(name) && !callee_transfers_struct_box(name));
            if user {
                for a in args {
                    if let Expr::Ident { name, .. } = a {
                        if copies.contains_key(name) {
                            facts.box_shell.insert(name.clone());
                        }
                    }
                }
            }
            if !matches!(func.as_ref(), Expr::Ident { .. }) {
                mark_box_shell_calls_expr(func, copies, facts);
            }
            for a in args {
                mark_box_shell_calls_expr(a, copies, facts);
            }
        }
        Expr::Binary { left, right, .. } => {
            mark_box_shell_calls_expr(left, copies, facts);
            mark_box_shell_calls_expr(right, copies, facts);
        }
        Expr::Unary { expr, .. } => mark_box_shell_calls_expr(expr, copies, facts),
        Expr::Field { base, .. } => mark_box_shell_calls_expr(base, copies, facts),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            mark_box_shell_calls_expr(cond, copies, facts);
            mark_box_shell_calls(then_block, copies, facts);
            for e in elsifs {
                mark_box_shell_calls_expr(&e.cond, copies, facts);
                mark_box_shell_calls(&e.body, copies, facts);
            }
            if let Some(b) = else_block {
                mark_box_shell_calls(b, copies, facts);
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            mark_box_shell_calls_expr(scrutinee, copies, facts);
            for a in arms {
                mark_box_shell_calls_expr(&a.body, copies, facts);
            }
        }
        Expr::Block(b) => mark_box_shell_calls(b, copies, facts),
        Expr::Lambda { body, .. } => mark_box_shell_calls_expr(body, copies, facts),
        Expr::On { body, .. } => mark_box_shell_calls(body, copies, facts),
        Expr::To { expr, .. } => mark_box_shell_calls_expr(expr, copies, facts),
        Expr::Try { expr, .. } => mark_box_shell_calls_expr(expr, copies, facts),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for el in row {
                    mark_box_shell_calls_expr(el, copies, facts);
                }
            }
        }
        _ => {}
    }
}

fn mark_box_shell_calls(b: &Block, copies: &HashMap<String, &'static str>, facts: &mut Facts) {
    for st in &b.stmts {
        match st {
            Stmt::Expr(e) => mark_box_shell_calls_expr(e, copies, facts),
            Stmt::While { body, .. } => mark_box_shell_calls(body, copies, facts),
            Stmt::Let { init, .. } | Stmt::Assign { value: init, .. } => {
                mark_box_shell_calls_expr(init, copies, facts);
            }
            _ => {}
        }
    }
    if let Some(t) = &b.tail {
        mark_box_shell_calls_expr(t, copies, facts);
    }
}

fn struct_copy_locals(b: &Block, elems: &HashMap<String, String>, out: &mut HashMap<String, &'static str>) {
    for st in &b.stmts {
        match st {
            Stmt::Let { name, init, .. } | Stmt::Assign { target: Expr::Ident { name, .. }, value: init, .. } => {
                if let Some(k) = struct_copy_kind(name, init)
                    .or_else(|| struct_copy_from_list(init, elems))
                    .or_else(|| struct_copy_from_types(init))
                {
                    out.insert(name.clone(), k);
                }
            }
            Stmt::While { body, .. } => struct_copy_locals(body, elems, out),
            _ => {}
        }
    }
    if let Some(t) = &b.tail {
        if let Expr::Block(b) = t.as_ref() {
            struct_copy_locals(b, elems, out);
        }
    }
}

fn struct_copy_from_types(init: &Expr) -> Option<&'static str> {
    let Expr::Call { func, span, .. } = init else {
        return None;
    };
    if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop") {
        return None;
    }
    let ty = EXPR_TYPES.with(|t| t.borrow().get(&(span.start, span.end)).cloned())?;
    let Type::Named { name: sn, args, .. } = ty else {
        return None;
    };
    if !args.is_empty() || !is_ownable_struct(&sn) {
        return None;
    }
    let desc = STRUCT_DESC.with(|t| t.borrow().get(&sn).cloned())?;
    Some(Box::leak(format!("struct:{desc}").into_boxed_str()))
}

fn struct_copy_from_list(init: &Expr, elems: &HashMap<String, String>) -> Option<&'static str> {
    let Expr::Call { func, args, .. } = init else {
        return None;
    };
    if !matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop") {
        return None;
    }
    let Expr::Ident { name: xs, .. } = args.first()? else {
        return None;
    };
    let sn = elems.get(xs)?;
    let desc = STRUCT_DESC.with(|t| t.borrow().get(sn).cloned())?;
    Some(Box::leak(format!("struct:{desc}").into_boxed_str()))
}

#[derive(Clone)]
struct Borr {
    desc: String,
    /// Struct name when the borrowed value is a struct; empty for `String` and enum.
    sn: String,
}

fn desc_of_type(t: &Type) -> Option<Borr> {
    // `list_get` types its element as `&T`: the descriptor is the one of `T`.
    let mut t = t;
    while let Type::Ref { inner, .. } = t {
        t = inner;
    }
    let Type::Named { name, args, .. } = t else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    match name.as_str() {
        "String" => Some(Borr { desc: "s".into(), sn: String::new() }),
        "Int" | "Float" | "Bool" | "Unit" | "Symbol" => None,
        n if is_ownable_struct(n) => {
            let desc = STRUCT_DESC.with(|t| t.borrow().get(n).cloned())?;
            Some(Borr { desc, sn: n.to_string() })
        }
        n if is_enum_type(n) => Some(Borr { desc: "E".into(), sn: String::new() }),
        _ => None,
    }
}

fn type_at(e: &Expr) -> Option<Type> {
    let sp = e.span();
    EXPR_TYPES.with(|t| t.borrow().get(&(sp.start, sp.end)).cloned())
}

fn field_borr(sn: &str, field: &str) -> Option<Borr> {
    FIELDS.with(|f| {
        let fields = f.borrow().get(sn)?.clone();
        let ty = fields.into_iter().find(|(n, _)| n == field)?.1;
        desc_of_type(&ty)
    })
}

/// A field of a borrowed struct, including a Copy leaf the descriptor does not name.
fn field_of_borrow(e: &Expr, borrows: &HashMap<String, Borr>) -> bool {
    let Expr::Field { base, .. } = e else {
        return false;
    };
    borrow_of(base, borrows).is_some_and(|b| !b.sn.is_empty())
}

/// An argument a struct constructor may share: a borrow, a Copy field of one, or a Copy literal.
fn arg_shares(e: &Expr, borrows: &HashMap<String, Borr>) -> bool {
    borrow_of(e, borrows).is_some() || expr_is_copy_scalar(e) || field_of_borrow(e, borrows)
}

/// `Nombre(…)` built only from borrowed fields. The result aliases those pointers.
fn ctor_is_alias(name: &str, args: &[Expr], borrows: &HashMap<String, Borr>) -> bool {
    is_ownable_struct(name)
        && args.iter().all(|a| arg_shares(a, borrows))
        && args.iter().any(|a| borrow_of(a, borrows).is_some() || field_of_borrow(a, borrows))
}

/// A `list_get`, a local bound to one, a field of such a struct, a constructor of those
/// fields, or a call that returns them without taking the struct.
fn borrow_of(e: &Expr, borrows: &HashMap<String, Borr>) -> Option<Borr> {
    match e {
        Expr::Call { func, args, .. } => {
            let Expr::Ident { name, .. } = func.as_ref() else {
                return None;
            };
            if name == "list_get" {
                if let Some(Expr::Ident { name: xs, .. }) = args.first() {
                    if SHARED_LISTS.with(|s| s.borrow().contains(xs)) {
                        return None;
                    }
                }
                return desc_of_type(&type_at(e)?);
            }
            if ctor_is_alias(name, args, borrows) {
                let desc = STRUCT_DESC.with(|t| t.borrow().get(name).cloned())?;
                return Some(Borr { desc, sn: name.clone() });
            }
            if borrows_args(name) || is_ownable_struct(name) || is_variant_ctor(name) {
                return None;
            }
            // An explicit copy is a fresh value: it owns everything it holds.
            if matches!(name.as_str(), "strdup" | "struct_clone" | "enum_copy" | "list_clone" | "dict_clone" | "bytes_clone" | "clone_copy" | "desc_copy") {
                return None;
            }
            let shares = args.iter().enumerate().any(|(i, a)| {
                !user_param_owns(name, i) && (borrow_of(a, borrows).is_some() || field_of_borrow(a, borrows))
            });
            if shares {
                desc_of_type(&type_at(e)?)
            } else {
                None
            }
        }
        Expr::Ident { name, .. } => borrows.get(name).cloned(),
        Expr::Field { base, field, .. } => {
            let b = borrow_of(base, borrows)?;
            if b.sn.is_empty() {
                None
            } else {
                field_borr(&b.sn, field)
            }
        }
        _ => None,
    }
}

/// A user parameter stored or returned as a whole (`list_push(ys, p)`, `return p`).
/// Reading or recomposing its fields does not. Unknown callees are not user functions.
pub(crate) fn user_param_owns(callee: &str, index: usize) -> bool {
    KEPT.with(|k| k.borrow().get(callee).and_then(|v| v.get(index).copied()).unwrap_or(false))
}

fn claim_expr(e: Expr, borrows: &mut HashMap<String, Borr>) -> Expr {
    // SPEC «Memoria»: no implicit copy. A borrowed value an owner takes is `E_TYPE`/`E_BORROW`
    // upstream; the source says `x.clone()`.
    match e {
        Expr::Call { func, type_args, args, span } => {
            let func = if matches!(func.as_ref(), Expr::Ident { .. }) {
                func
            } else {
                Box::new(claim_expr(*func, borrows))
            };
            let args = args.into_iter().map(|a| claim_expr(a, borrows)).collect();
            Expr::Call { func, type_args, args, span }
        }
        Expr::Binary { op, left, right, span } => Expr::Binary {
            op,
            left: Box::new(claim_expr(*left, borrows)),
            right: Box::new(claim_expr(*right, borrows)),
            span,
        },
        Expr::Unary { op, expr, span } => Expr::Unary {
            op,
            expr: Box::new(claim_expr(*expr, borrows)),
            span,
        },
        Expr::Field { base, field, span } => Expr::Field {
            base: Box::new(claim_expr(*base, borrows)),
            field,
            span,
        },
        Expr::If { cond, mut then_block, elsifs, else_block, span } => {
            let cond = Box::new(claim_expr(*cond, borrows));
            claim_block(&mut then_block, borrows);
            let elsifs = elsifs
                .into_iter()
                .map(|mut a| {
                    a.cond = claim_expr(a.cond, borrows);
                    claim_block(&mut a.body, borrows);
                    a
                })
                .collect();
            let else_block = else_block.map(|mut b| {
                claim_block(&mut b, borrows);
                b
            });
            Expr::If { cond, then_block, elsifs, else_block, span }
        }
        Expr::Match { scrutinee, arms, span } => Expr::Match {
            scrutinee: Box::new(claim_expr(*scrutinee, borrows)),
            arms: arms
                .into_iter()
                .map(|a| MatchArm {
                    body: claim_expr(a.body, borrows),
                    pattern: a.pattern,
                    span: a.span,
                })
                .collect(),
            span,
        },
        Expr::Block(mut b) => {
            let mut inner = borrows.clone();
            claim_block(&mut b, &mut inner);
            Expr::Block(b)
        }
        Expr::Lambda { params, body, span } => {
            let mut inner = borrows.clone();
            for p in &params {
                inner.remove(p);
            }
            Expr::Lambda {
                body: Box::new(claim_expr(*body, &mut inner)),
                params,
                span,
            }
        }
        Expr::On { place, kernel, kernel_index, mut body, span } => {
            claim_block(&mut body, borrows);
            Expr::On { place, kernel, kernel_index, body, span }
        }
        Expr::To { place, expr, span } => Expr::To {
            place,
            expr: Box::new(claim_expr(*expr, borrows)),
            span,
        },
        Expr::Try { expr, on_err, span } => Expr::Try {
            expr: Box::new(claim_expr(*expr, borrows)),
            on_err,
            span,
        },
        Expr::TensorLit { rows, span } => Expr::TensorLit {
            rows: rows
                .into_iter()
                .map(|row| row.into_iter().map(|c| claim_expr(c, borrows)).collect())
                .collect(),
            span,
        },
        other => other,
    }
}

fn note_borrow(name: &str, init: &Expr, borrows: &mut HashMap<String, Borr>) {
    if let Some(b) = borrow_of(init, borrows) {
        borrows.insert(name.to_string(), b);
    } else {
        borrows.remove(name);
    }
}

fn claim_stmt(st: Stmt, borrows: &mut HashMap<String, Borr>) -> Stmt {
    match st {
        Stmt::Let { name, ty, init, frozen, stack, span } => {
            let init = claim_expr(init, borrows);
            note_borrow(&name, &init, borrows);
            Stmt::Let { name, ty, init, frozen, stack, span }
        }
        Stmt::Assign { target, value, span } => match target {
            Expr::Ident { name, span: ns } => {
                let value = claim_expr(value, borrows);
                note_borrow(&name, &value, borrows);
                Stmt::Assign {
                    target: Expr::Ident { name, span: ns },
                    value,
                    span,
                }
            }
            target => Stmt::Assign {
                target,
                value: claim_expr(value, borrows),
                span,
            },
        },
        Stmt::Return { value, span } => Stmt::Return {
            value: value.map(|v| claim_expr(v, borrows)),
            span,
        },
        Stmt::While { cond, mut body, span } => {
            let cond = claim_expr(cond, borrows);
            claim_block(&mut body, borrows);
            Stmt::While { cond, body, span }
        }
        Stmt::Expr(e) => Stmt::Expr(claim_expr(e, borrows)),
        other => other,
    }
}

fn claim_block(b: &mut Block, borrows: &mut HashMap<String, Borr>) {
    let mut inner = borrows.clone();
    let stmts = std::mem::take(&mut b.stmts);
    b.stmts = stmts.into_iter().map(|st| claim_stmt(st, &mut inner)).collect();
    if let Some(t) = b.tail.take() {
        b.tail = Some(Box::new(claim_expr(*t, &mut inner)));
    }
}

fn shared_list_names(f: &FnDef) -> HashSet<String> {
    let mut out = HashSet::new();
    collect_shared_block(&f.body, &mut out);
    out
}

fn collect_shared_block(b: &Block, out: &mut HashSet<String>) {
    for st in &b.stmts {
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Let { init, .. } => collect_shared_expr(init, out),
            Stmt::Expr(e) => collect_shared_expr(e, out),
            Stmt::Assign { target, value, .. } => {
                collect_shared_expr(target, out);
                collect_shared_expr(value, out);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_shared_expr(v, out);
                }
            }
            Stmt::While { cond, body, .. } => {
                collect_shared_expr(cond, out);
                collect_shared_block(body, out);
            }
            Stmt::Break { .. } => {}
        }
    }
    if let Some(t) = &b.tail {
        collect_shared_expr(t, out);
    }
}

fn collect_shared_expr(e: &Expr, out: &mut HashSet<String>) {
    match e {
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } | Expr::Ident { .. } => {}
        Expr::Call { func, args, .. } => {
            if let (Expr::Ident { name, .. }, Some(Expr::Ident { name: xs, .. })) = (func.as_ref(), args.first()) {
                if name == "list_push_share" {
                    out.insert(xs.clone());
                }
            }
            collect_shared_expr(func, out);
            for a in args {
                collect_shared_expr(a, out);
            }
        }
        Expr::Lambda { body, .. } => collect_shared_expr(body, out),
        Expr::Binary { left, right, .. } => {
            collect_shared_expr(left, out);
            collect_shared_expr(right, out);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } | Expr::Field { base: expr, .. } => {
            collect_shared_expr(expr, out);
        }
        Expr::Block(b) => collect_shared_block(b, out),
        Expr::On { body, .. } => collect_shared_block(body, out),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    collect_shared_expr(c, out);
                }
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            collect_shared_expr(scrutinee, out);
            for a in arms {
                collect_shared_expr(&a.body, out);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            collect_shared_expr(cond, out);
            collect_shared_block(then_block, out);
            for a in elsifs {
                collect_shared_expr(&a.cond, out);
                collect_shared_block(&a.body, out);
            }
            if let Some(b) = else_block {
                collect_shared_block(b, out);
            }
        }
    }
}

fn drop_fn(f: &mut FnDef, variants: &Variants, ro: &ReadOnly) {
    SHARED_LISTS.with(|s| *s.borrow_mut() = shared_list_names(f));
    let mut borrows = HashMap::new();
    claim_block(&mut f.body, &mut borrows);
    let mut facts = fn_facts(f, variants, ro);
    let elems = list_elem_structs(f);
    let mut copy_locals = HashMap::new();
    struct_copy_locals(&f.body, &elems, &mut copy_locals);
    mark_box_shell_calls(&f.body, &copy_locals, &mut facts);
    let mut cx = Ctx {
        facts,
        // A reference parameter owns nothing: `s = s + "x"` with `s: &String` binds `s` to a new
        // String the fn owns and releases, like any local (SPEC «Memoria»).
        params: f
            .params
            .iter()
            .filter(|p| !matches!(p.ty, Type::Ref { .. }))
            .map(|p| p.name.clone())
            .collect(),
        ref_then_owned: ref_then_owned(f),
        live: Vec::new(),
        tmp: 0,
        owned_elems: HashMap::new(),
        popped: HashSet::new(),
        shell_freed: HashSet::new(),
        rebound: rebound_locals(&f.body, variants),
        any_locals: any_locals(&f.body),
        mixed: HashMap::new(),
        owned_structs: owned_struct_locals(f),
    };
    // A name bound first to references and then once to its owned value has its own rule.
    let mixed = mixed_locals(f, variants);
    cx.mixed = mixed.into_iter().filter(|(n, _)| !cx.binds_once(n)).collect();
    cx.rebound.extend(cx.mixed.keys().cloned());
    {
        let mut inits = HashMap::new();
        binding_inits(&f.body, &mut inits);
        for n in &cx.any_locals {
            if inits.get(n).map_or(0, Vec::len) >= 2 {
                cx.rebound.insert(n.clone());
            }
        }
    }
    // A by-value `String`/`List`/`Dict`/`Bytes`/tensor parameter moves into the fn: the fn releases it at
    // scope end unless it moved it. Without the moved set there is nothing to decide by.
    let mark = cx.live.len();
    // A parameter moved on some path is released behind its flag, set on entry (see `soft`).
    let mut flags: Vec<String> = Vec::new();
    if let Some(moved) = cx.facts.moved.clone() {
        for p in &f.params {
            if p.mode != ParamMode::Take {
                continue;
            }
            let tracked = cx.facts.soft.contains(&p.name);
            if moved.contains(&p.name) && !tracked {
                continue;
            }
            // An escaped parameter leaves `live` at the first `drop_escaped_from_live`; pushing
            // it would let that happen inside a nested block, below the block's mark.
            let escaped = cx.facts.escaped.contains(&p.name) && !cx.facts.box_shell.contains(&p.name);
            if let Some(k) = owned_param_release(&p.ty).filter(|_| !escaped) {
                cx.live.push((p.name.clone(), k, tracked));
                if tracked {
                    flags.push(p.name.clone());
                }
            } else if let Some(k) =
                struct_glue_release(&p.ty).filter(|_| {
                    tracked && cx.facts.branch_moved.contains(&p.name) && !cx.facts.escaped.contains(&p.name)
                })
            {
                cx.live.push((p.name.clone(), k, true));
                flags.push(p.name.clone());
            }
        }
    }
    let span = f.body.span;
    let body = std::mem::replace(&mut f.body, Block { stmts: vec![], tail: None, span });
    let mut body = xform_block_scope(body, &mut cx, mark);
    if !flags.is_empty() {
        let mut init: Vec<Stmt> = flags.iter().map(|n| flag_init(n, span)).collect();
        init.append(&mut body.stmts);
        body.stmts = init;
    }
    f.body = body;
}

/// The structs whose values `drop.<S>` releases (the lowering knows which have glue).
pub fn set_glue_structs(names: HashSet<String>) {
    GLUE_STRUCTS.with(|g| *g.borrow_mut() = names);
}

pub fn set_drop_structs(names: HashSet<String>, holders: HashSet<String>) {
    DROP_STRUCTS.with(|g| *g.borrow_mut() = names);
    DROP_HOLDERS.with(|g| *g.borrow_mut() = holders);
}

/// Whether `ty` holds a struct with `Drop`: itself, or as a type argument (`Option[F]`).
fn type_holds_drop(ty: &Type) -> bool {
    match ty {
        Type::Named { name, args, .. } => {
            DROP_HOLDERS.with(|g| g.borrow().contains(name)) || args.iter().any(type_holds_drop)
        }
        _ => false,
    }
}

/// Whether `ty` is a struct with `Drop` (subplan 20).
pub fn is_drop_struct(ty: &Type) -> bool {
    matches!(ty, Type::Named { name, args, .. } if args.is_empty() && DROP_STRUCTS.with(|g| g.borrow().contains(name)))
}

/// `drop.<S>` for a struct with glue: a value moved on some paths only is released behind its
/// flag on the others (SPEC «Memoria»: Rust's drop flags). The struct tail of the lowering
/// releases the ones never moved.
fn struct_glue_release(ty: &Type) -> Option<&'static str> {
    let Type::Named { name, args, .. } = ty else { return None };
    if !args.is_empty() || !GLUE_STRUCTS.with(|g| g.borrow().contains(name)) {
        return None;
    }
    Some(Box::leak(format!("drop.{name}").into_boxed_str()))
}

/// The release of a by-value parameter of this type, if the drops pass owns one.
fn owned_param_release(ty: &Type) -> Option<&'static str> {
    match ty {
        Type::Named { name, args, .. } if args.is_empty() && name == "String" => Some("free"),
        Type::Named { name, args, .. } if name == "List" && args.len() == 1 => Some("list_free"),
        Type::Named { name, args, .. } if name == "Dict" && args.len() == 2 => Some("dict_free"),
        Type::Named { name, args, .. } if args.is_empty() && name == "Bytes" => Some("bytes_free"),
        // A generic enum (`Option[String]`, `Tree[T]` instantiated) has one representation for
        // every type argument: its box is released alike.
        Type::Named { name, .. } if is_ownable_enum(name) => Some("enum_free"),
        // A tensor is an owned buffer: given by value, the callee releases it (SPEC «Memoria»).
        Type::Tensor { .. } => Some("tensor_free"),
        _ => None,
    }
}

fn free_call(name: &str, release: &str, span: Span) -> Stmt {
    note_released(name);
    if let Some(desc) = release.strip_prefix("struct:") {
        // `struct_free(copy, desc)`: the copy's fields and its box.
        return Stmt::Expr(Expr::Call {
            func: Box::new(Expr::Ident { name: "struct_free".into(), span }),
            type_args: vec![],
            args: vec![
                Expr::Ident { name: name.into(), span },
                Expr::String { value: desc.into(), parts: vec![], span },
            ],
            span,
        });
    }
    Stmt::Expr(Expr::Call {
        func: Box::new(Expr::Ident { name: release.into(), span }),
        type_args: vec![],
        args: vec![Expr::Ident { name: name.into(), span }],
        span,
    })
}

/// Frees only the malloc block of a struct copy after its fields were scalarized into a call.
fn struct_box_free_call(name: &str, span: Span) -> Stmt {
    note_released(name);
    Stmt::Expr(Expr::Call {
        func: Box::new(Expr::Ident { name: "struct_free_box".into(), span }),
        type_args: vec![],
        args: vec![Expr::Ident { name: name.into(), span }],
        span,
    })
}

fn flag_name(name: &str) -> String {
    format!("__live_{name}")
}

fn int_expr(value: i64, span: Span) -> Expr {
    Expr::Int { value, span }
}

/// `__live_x = 1` after the declaration of a flagged local.
fn flag_init(name: &str, span: Span) -> Stmt {
    Stmt::Let {
        name: flag_name(name),
        ty: None,
        init: int_expr(1, span),
        frozen: false,
        stack: false,
        span,
    }
}

/// `__live_x = 1` after a reassignment of a flagged local (the flag is already declared).
fn flag_set(name: &str, span: Span) -> Stmt {
    Stmt::Assign {
        target: Expr::Ident { name: flag_name(name), span },
        value: int_expr(1, span),
        span,
    }
}

/// `name = value` over a live owned local: the new value is computed first (it may read the
/// old one), then the old value is released, then the name takes the new one.
fn rebind(name: &str, value: Expr, span: Span, cx: &mut Ctx, stmts: &mut Vec<Stmt>) -> bool {
    let Some((_, k, fl)) = cx.live.iter().rev().find(|(l, _, _)| l == name).cloned() else {
        return false;
    };
    cx.tmp += 1;
    let t = format!("__new{}", cx.tmp);
    let borrowed = cx.mixed.contains_key(name) && expr_is_ref(&value);
    note_released(&t);
    let value = xform_expr(value, cx);
    stmts.push(Stmt::Let { name: t.clone(), ty: None, init: value, frozen: false, stack: false, span });
    clear_moved(cx, stmt_key(span), span, stmts);
    if !cx.facts.escaped.contains(name) && !cx.shell_freed.contains(name) {
        stmts.push(release(name, k, fl, shell_box(cx, name), span));
    }
    stmts.push(Stmt::Assign {
        target: Expr::Ident { name: name.to_string(), span },
        value: Expr::Ident { name: t, span },
        span,
    });
    if fl {
        stmts.push(if borrowed { flag_clear(name, span) } else { flag_set(name, span) });
    }
    drop_escaped_from_live(cx);
    true
}

fn flag_clear(name: &str, span: Span) -> Stmt {
    Stmt::Assign {
        target: Expr::Ident { name: flag_name(name), span },
        value: int_expr(0, span),
        span,
    }
}

/// The release of a live local: guarded by its flag when a statement may have moved it.
fn release(name: &str, kind: &str, flagged: bool, box_shell: bool, span: Span) -> Stmt {
    let call = free_call(name, kind, span);
    if !flagged {
        return call;
    }
    let else_block = if kind.starts_with("struct:") && box_shell {
        Some(Block {
            stmts: vec![struct_box_free_call(name, span)],
            tail: None,
            span,
        })
    } else {
        None
    };
    Stmt::Expr(Expr::If {
        cond: Box::new(Expr::Binary {
            op: BinOp::Eq,
            left: Box::new(Expr::Ident { name: flag_name(name), span }),
            right: Box::new(int_expr(1, span)),
            span,
        }),
        then_block: Block { stmts: vec![call], tail: None, span },
        elsifs: vec![],
        else_block,
        span,
    })
}

/// A local whose struct box goes apart from its fields (`box_shell`): not one bound to `xs.pop()`,
/// whose box the callee that takes it releases with the fields (`drop.<S>`).
fn shell_box(cx: &Ctx, name: &str) -> bool {
    cx.facts.box_shell.contains(name) && !cx.popped.contains(name)
}

/// `name = xs.pop()`: the local owns the element's box (`Ctx::popped`).
fn note_popped(name: &str, init: &Expr, cx: &mut Ctx) {
    if matches!(init, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop")) {
        cx.popped.insert(name.to_string());
    }
}

/// Clears the flag of every flagged live local the statement at `key` moved.
/// What a failing `try` in the statement `key` releases before it returns: what a `return` there
/// would, except the locals that statement moves (the call may already own them).
fn try_releases(cx: &Ctx, key: (u32, u32), span: Span) -> Vec<Stmt> {
    // For now only in a program with `Drop`, where a skipped release is observable; the selfhost
    // lowers the others without it (subplan 20).
    if DROP_STRUCTS.with(|g| g.borrow().is_empty()) {
        return Vec::new();
    }
    let moved = cx.facts.sites.get(&key);
    cx.live
        .iter()
        .rev()
        .filter(|(n, _, _)| !cx.facts.escaped.contains(n) && !cx.shell_freed.contains(n) && !moved.is_some_and(|m| m.contains(n)))
        .map(|(n, k, fl)| release(n, k, *fl, shell_box(cx, n), span))
        .collect()
}

/// Gives each `try` of `e` that runs as part of this statement (not inside a nested block, whose
/// statements get their own) the releases of its failing path.
fn fill_try(e: &mut Expr, rel: &[Stmt]) {
    if rel.is_empty() {
        return;
    }
    match e {
        Expr::Try { expr, on_err, .. } => {
            fill_try(expr, rel);
            if on_err.is_empty() {
                *on_err = rel.to_vec();
            }
        }
        Expr::Call { func, args, .. } => {
            fill_try(func, rel);
            for a in args {
                fill_try(a, rel);
            }
        }
        Expr::Binary { left, right, .. } => {
            fill_try(left, rel);
            fill_try(right, rel);
        }
        Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Field { base: expr, .. } => fill_try(expr, rel),
        Expr::Match { scrutinee, .. } => fill_try(scrutinee, rel),
        Expr::If { cond, .. } => fill_try(cond, rel),
        _ => {}
    }
}

fn clear_moved(cx: &mut Ctx, key: (u32, u32), span: Span, out: &mut Vec<Stmt>) {
    if let Some(names) = cx.facts.sites.get(&key) {
        for n in names {
            if cx.live.iter().any(|(l, _, fl)| l == n && *fl) {
                out.push(flag_clear(n, span));
                if shell_box(cx, n)
                    && cx.live.iter().any(|(l, k, _)| l == n && k.starts_with("struct:"))
                {
                    out.push(struct_box_free_call(n, span));
                    cx.shell_freed.insert(n.clone());
                }
            }
        }
    }
}

/// A local that fully escaped is released elsewhere; drop it from the pending list.
fn drop_escaped_from_live(cx: &mut Ctx) {
    cx.live.retain(|(n, _, _)| {
        !cx.facts.escaped.contains(n) || cx.facts.box_shell.contains(n)
    });
}

/// The branch tails of an `if` statement that hold something to release become the last
/// statement of their branch: nobody reads the value of the `if`. A nested `if` tail stays where
/// it is and gets the same treatment.
/// `xs.pop()` as a statement of its own, from a list this fn does not own (a `&mut List`
/// parameter, a field): the popped element is dropped where it is discarded, as in Rust. The
/// runtime releases it only when the list owns its elements (`sal_list_pop_drop`).
fn pop_drop(e: Expr) -> Expr {
    match e {
        Expr::Call { func, type_args, args, span } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "list_pop") && args.len() == 1 => {
            let fspan = func.span();
            Expr::Call { func: Box::new(Expr::Ident { name: "list_pop_drop".into(), span: fspan }), type_args, args, span }
        }
        e => e,
    }
}

fn discard_branch_tails(e: &mut Expr, cx: &Ctx) {
    let Expr::If { then_block, elsifs, else_block, .. } = e else {
        return;
    };
    let blocks = std::iter::once(then_block)
        .chain(elsifs.iter_mut().map(|a| &mut a.body))
        .chain(else_block.iter_mut());
    for b in blocks {
        if let Some(t) = &mut b.tail {
            if matches!(t.as_ref(), Expr::If { .. }) {
                discard_branch_tails(t, cx);
            } else if cx.discard_kind(t).is_some() {
                let t = b.tail.take().expect("tail");
                b.stmts.push(Stmt::Expr(*t));
            }
        }
    }
}

fn xform_expr(e: Expr, cx: &mut Ctx) -> Expr {
    match e {
        Expr::If { cond, then_block, elsifs, else_block, span } => Expr::If {
            cond: Box::new(xform_logic(*cond, cx)),
            then_block: xform_block(then_block, cx),
            // The block `Hoist` makes of an `elsif` condition (its temporaries) gets its own
            // scope, so they are released inside the condition, which runs only when the ones
            // before it fail.
            elsifs: elsifs
                .into_iter()
                .map(|a| {
                    let cond = match a.cond {
                        Expr::Block(b) => Expr::Block(xform_block(b, cx)),
                        c => xform_logic(c, cx),
                    };
                    Elsif { cond, body: xform_block(a.body, cx), span: a.span }
                })
                .collect(),
            else_block: else_block.map(|b| xform_block(b, cx)),
            span,
        },
        // An arm that hands out a local clears that local's flag first (`walk_match_top`), and
        // the block of an arm walked as a branch gets its own scope.
        Expr::Match { scrutinee, arms, span } => Expr::Match {
            scrutinee: Box::new(xform_logic(*scrutinee, cx)),
            arms: arms
                .into_iter()
                .map(|a| {
                    let Some(Expr::Ident { name, span: isp }) = arm_moved_local(&a).cloned() else {
                        if !cx.facts.branch_matches.contains(&stmt_key(span)) {
                            return a;
                        }
                        let MatchArm { pattern, body, span: aspan } = a;
                        let was_block = matches!(body, Expr::Block(_));
                        let b = xform_block(arm_block(&body), cx);
                        // An arm without a block keeps its shape when its scope adds nothing.
                        let body = match (was_block, b.stmts.is_empty(), b.tail) {
                            (false, true, Some(t)) => *t,
                            (_, _, tail) => Expr::Block(Block { stmts: b.stmts, tail, span: b.span }),
                        };
                        return MatchArm { pattern, body, span: aspan };
                    };
                    let mut stmts = Vec::new();
                    clear_moved(cx, stmt_key(isp), isp, &mut stmts);
                    if stmts.is_empty() {
                        return a;
                    }
                    let body = Expr::Block(Block {
                        stmts,
                        tail: Some(Box::new(Expr::Ident { name, span: isp })),
                        span: a.body.span(),
                    });
                    MatchArm { pattern: a.pattern, body, span: a.span }
                })
                .collect(),
            span,
        },
        other => xform_logic(other, cx),
    }
}

/// The block `Hoist` makes of the right operand of `&&` / `||` (its temporaries) gets its own
/// scope, so they are released inside the operand, which runs only when the left one lets it.
/// Only those blocks change: the walk goes through operators, calls and unary operands to reach
/// them and leaves every other node as it is.
fn xform_logic(e: Expr, cx: &mut Ctx) -> Expr {
    match e {
        Expr::Binary { op, left, right, span } => {
            let left = xform_logic(*left, cx);
            let right = match *right {
                Expr::Block(b) if matches!(op, BinOp::And | BinOp::Or) => Expr::Block(xform_block(b, cx)),
                r => xform_logic(r, cx),
            };
            Expr::Binary { op, left: Box::new(left), right: Box::new(right), span }
        }
        Expr::Unary { op, expr, span } => Expr::Unary { op, expr: Box::new(xform_logic(*expr, cx)), span },
        Expr::Call { func, type_args, args, span } => Expr::Call {
            func,
            type_args,
            args: args.into_iter().map(|a| xform_logic(a, cx)).collect(),
            span,
        },
        other => other,
    }
}

fn xform_block(b: Block, cx: &mut Ctx) -> Block {
    let mark = cx.live.len();
    xform_block_scope(b, cx, mark)
}

/// `xform_block` with the scope starting at `mark`: a function body also owns the by-value
/// parameters seeded below it (SPEC «Memoria»: the callee releases what it took).
fn xform_block_scope(b: Block, cx: &mut Ctx, mark: usize) -> Block {
    let mut stmts = Vec::new();
    let mut diverged = false;
    for st in b.stmts {
        if diverged {
            stmts.push(st);
            continue;
        }
        match st {
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
            Stmt::Break { span } => stmts.push(Stmt::Break { span }),
            Stmt::Let { name, ty, init, frozen, stack, span } => {
                let cand = cx.candidate(&name, &ty, &init);
                note_popped(&name, &init, cx);
                if cand.is_some() && cx.rebound.contains(&name) && cx.live.iter().any(|(l, _, _)| l == &name) {
                    rebind(&name, init, span, cx, &mut stmts);
                    continue;
                }
                let mut init = init;
                own_enum_list(&name, matches!(cand, Some((k, _)) if k == "list_free"), &mut init, &mut cx.owned_elems);
                note_owned_list(&name, &init, &mut cx.owned_elems);
                if cand.is_none() && cx.moved_clean_list(&name) {
                    if let Some(o) = own_inline_string_list(&init) {
                        init = o;
                    }
                }
                let borrowed = cx.mixed.contains_key(&name) && expr_is_ref(&init);
                let mut init = xform_expr(init, cx);
                fill_try(&mut init, &try_releases(cx, stmt_key(span), span));
                stmts.push(Stmt::Let { name: name.clone(), ty, init, frozen, stack, span });
                clear_moved(cx, stmt_key(span), span, &mut stmts);
                drop_escaped_from_live(cx);
                if let Some((k, flagged)) = cand {
                    if flagged {
                        stmts.push(flag_init(&name, span));
                    }
                    if borrowed {
                        stmts.push(flag_clear(&name, span));
                    }
                    cx.live.push((name, k, flagged));
                }
            }
            Stmt::Assign { target, value, span } => {
                if let Expr::Ident { name, .. } = &target {
                    note_popped(name, &value, cx);
                }
                let decl = match &target {
                    Expr::Ident { name, .. } if !is_accumulate(name, &value) => {
                        cx.candidate(name, &None, &value).map(|(k, fl)| (name.clone(), k, fl))
                    }
                    _ => None,
                };
                if let Some((n, _, _)) = &decl {
                    if cx.rebound.contains(n) && cx.live.iter().any(|(l, _, _)| l == n) {
                        let n = n.clone();
                        rebind(&n, value, span, cx, &mut stmts);
                        continue;
                    }
                }
                let mut value = value;
                // A `List[String]` is built owned whether or not this pass releases the local
                // (the assignment may be its only binding and it may escape).
                if let Expr::Ident { name: n, .. } = &target {
                    let released = matches!(&decl, Some((_, k, _)) if *k == "list_free");
                    own_enum_list(n, released, &mut value, &mut cx.owned_elems);
                }
                if let Expr::Ident { name: n, .. } = &target {
                    note_owned_list(n, &value, &mut cx.owned_elems);
                }
                if let (None, Expr::Ident { name: n, .. }) = (&decl, &target) {
                    if cx.moved_clean_list(n) {
                        if let Some(o) = own_inline_string_list(&value) {
                            value = o;
                        }
                    }
                }
                let borrowed = decl.as_ref().is_some_and(|(n, _, _)| cx.mixed.contains_key(n)) && expr_is_ref(&value);
                let mut value = xform_expr(value, cx);
                fill_try(&mut value, &try_releases(cx, stmt_key(span), span));
                stmts.push(Stmt::Assign { target, value, span });
                clear_moved(cx, stmt_key(span), span, &mut stmts);
                drop_escaped_from_live(cx);
                if let Some(d) = decl {
                    if d.2 {
                        stmts.push(flag_init(&d.0, span));
                    }
                    if borrowed {
                        stmts.push(flag_clear(&d.0, span));
                    }
                    cx.live.push(d);
                }
            }
            Stmt::Expr(mut e) => {
                let span = e.span();
                // An `if` statement discards the tail of each branch too (`walk_if` with
                // `discard`): it becomes a statement of the branch, released like any other.
                discard_branch_tails(&mut e, cx);
                // A fresh value discarded as a statement (`xs.pop()`, `int_to_str(n)`) has no name
                // to be released by: bind it to a temporary and release it.
                match cx.discard_kind(&e) {
                    Some(k) => {
                        cx.tmp += 1;
                        let t = format!("__dis{}", cx.tmp);
                        let mut init = xform_expr(e, cx);
                        fill_try(&mut init, &try_releases(cx, stmt_key(span), span));
                        stmts.push(Stmt::Let { name: t.clone(), ty: None, init, frozen: false, stack: false, span });
                        stmts.push(release(&t, k, false, false, span));
                    }
                    None => {
                        let mut e = xform_expr(pop_drop(e), cx);
                        fill_try(&mut e, &try_releases(cx, stmt_key(span), span));
                        stmts.push(Stmt::Expr(e));
                    }
                }
                clear_moved(cx, stmt_key(span), span, &mut stmts);
                drop_escaped_from_live(cx);
            }
            Stmt::While { cond, body, span } => {
                let body = xform_block(body, cx);
                stmts.push(Stmt::While { cond, body, span });
            }
            Stmt::Return { value, span } => {
                if cx.live.is_empty() {
                    stmts.push(Stmt::Return { value, span });
                } else {
                    let value = match value {
                        Some(mut v) => {
                            fill_try(&mut v, &try_releases(cx, stmt_key(span), span));
                            cx.tmp += 1;
                            let t = format!("__ret{}", cx.tmp);
                            note_released(&t);
                            stmts.push(Stmt::Let {
                                name: t.clone(),
                                ty: None,
                                init: v,
                                frozen: false,
                                stack: false,
                                span,
                            });
                            Some(Expr::Ident { name: t, span })
                        }
                        None => None,
                    };
                    clear_moved(cx, stmt_key(span), span, &mut stmts);
                    for (n, k, fl) in cx.live.iter().rev() {
                        if !cx.facts.escaped.contains(n) && !cx.shell_freed.contains(n) {
                            stmts.push(release(n, k, *fl, shell_box(cx, n), span));
                        }
                    }
                    stmts.push(Stmt::Return { value, span });
                }
                diverged = true;
            }
        }
    }
    if let Some(t) = &b.tail {
        // A call tail, or a local moved as the tail of a branch (the facts keyed only those).
        if is_moving_tail(t) || matches!(t.as_ref(), Expr::Ident { .. } | Expr::Call { .. }) {
            clear_moved(cx, stmt_key(t.span()), t.span(), &mut stmts);
        }
    }
    let mut tail = b.tail.map(|t| {
        let key = stmt_key(t.span());
        let sp = t.span();
        let mut t = xform_expr(*t, cx);
        fill_try(&mut t, &try_releases(cx, key, sp));
        Box::new(t)
    });
    if !diverged {
        let own: Vec<(String, &'static str, bool)> = cx.live[mark..].to_vec();
        if !own.is_empty() {
            if let Some(t) = tail.take() {
                cx.tmp += 1;
                let name = format!("__ret{}", cx.tmp);
                note_released(&name);
                let span = b.span;
                stmts.push(Stmt::Let {
                    name: name.clone(),
                    ty: None,
                    init: *t,
                    frozen: false,
                    stack: false,
                    span,
                });
                for (n, k, fl) in own.iter().rev() {
                    if !cx.facts.escaped.contains(n) && !cx.shell_freed.contains(n) {
                        stmts.push(release(n, k, *fl, shell_box(cx, n), span));
                    }
                }
                tail = Some(Box::new(Expr::Ident { name, span }));
            } else {
                for (n, k, fl) in own.iter().rev() {
                    if shell_box(cx, n)
                        && k.starts_with("struct:")
                        && !cx.shell_freed.contains(n)
                    {
                        stmts.push(struct_box_free_call(n, b.span));
                        cx.shell_freed.insert(n.clone());
                    }
                    if !cx.facts.escaped.contains(n) && !cx.shell_freed.contains(n) {
                        stmts.push(release(n, k, *fl, shell_box(cx, n), b.span));
                    }
                }
            }
        }
    }
    cx.live.truncate(mark);
    Block { stmts, tail, span: b.span }
}


/// The release of what `enum_take(t, i)` moves out: by the payload's type.
fn taken_kind(e: &Expr) -> Option<&'static str> {
    match type_at(e)? {
        Type::Named { name, args, .. } => match name.as_str() {
            "String" if args.is_empty() => Some("free"),
            "List" => Some("list_free"),
            "Dict" => Some("dict_free"),
            "Bytes" => Some("bytes_free"),
            _ if is_ownable_enum(&name) => Some("enum_free"),
            // A struct payload leaves the box with its fields (`Err(e) => Err(e)`), as Rust's
            // partial move: the binder releases it with the struct's glue, as a `clone` does.
            // Only a struct that owns a `String` or an enum (`s`, `E` in its descriptor): a
            // `Copy` struct is not moved (the borrow checker publishes no move of it).
            _ if args.is_empty() && is_ownable_struct(&name) => {
                let desc = STRUCT_DESC.with(|t| t.borrow().get(&name).cloned())?;
                (desc.contains('s') || desc.contains('E')).then(|| &*Box::leak(format!("struct:{desc}").into_boxed_str()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Enum values the fn owns whose payload a `match` can move out: a by-value parameter of an enum
/// type, or a local bound once to a variant with fields or to a user fn that builds the enum.
/// The value is `Some(true)` when its type arguments are known from a signature (the parameter's
/// type, the fn's result), which a generic payload (`Some(s)` of `Option[String]`) needs.
fn owned_enum_locals(f: &FnDef, variants: &Variants) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for p in &f.params {
        if let Type::Named { name, .. } = &p.ty {
            if is_ownable_enum(name) {
                out.insert(p.name.clone(), true);
            }
        }
    }
    let mut inits = HashMap::new();
    binding_inits(&f.body, &mut inits);
    for (name, es) in inits {
        if f.params.iter().any(|p| p.name == name) {
            continue;
        }
        // Each binding hands over a box: bound more than once (sibling branches, a loop), the
        // local owns the last one.
        let hands = |e: &&Expr| -> Option<bool> {
            let Expr::Call { func, .. } = e else { return None };
            let Expr::Ident { name: callee, .. } = func.as_ref() else { return None };
            if variants.get(callee.as_str()).is_some_and(|v| !v.is_empty()) {
                Some(false)
            } else {
                let fresh = FRESH_ENUM_FNS.with(|s| s.borrow().contains(callee)) && USER_FNS.with(|u| u.borrow().contains(callee));
                fresh.then_some(true)
            }
        };
        if let Some(known) = es.iter().map(hands).collect::<Option<Vec<bool>>>() {
            out.insert(name, known.iter().all(|k| *k));
        }
    }
    out
}

/// Variant name -> (type parameters of its enum, declared field types).
type VariantDefs = HashMap<String, (Vec<String>, Vec<Type>)>;

/// `match t { V(s, ..) => s, … }` on an enum value the fn owns: the arm moves the payload out
/// (`enum_take(t, i)` clears the box's ownership of that field), so the scope end releases `t`
/// with what it still owns and whoever binds the result owns the payload (SPEC «Memoria»). A
/// generic field needs the type arguments of `t` from a signature (`owned_enum_locals`).
fn take_moved_payloads(f: &mut FnDef, variants: &Variants, defs: &VariantDefs) {
    let owned = owned_enum_locals(f, variants);
    if !owned.is_empty() {
        take_block(&mut f.body, &owned, variants, defs);
    }
}

fn take_block(b: &mut Block, owned: &HashMap<String, bool>, variants: &Variants, defs: &VariantDefs) {
    for st in &mut b.stmts {
        match st {
            Stmt::Let { init: e, .. } | Stmt::Expr(e) | Stmt::Assign { value: e, .. } => take_expr(e, owned, variants, defs),
            Stmt::Return { value: Some(e), .. } => take_expr(e, owned, variants, defs),
            Stmt::While { cond, body, .. } => {
                take_expr(cond, owned, variants, defs);
                take_block(body, owned, variants, defs);
            }
            _ => {}
        }
    }
    if let Some(t) = &mut b.tail {
        take_expr(t, owned, variants, defs);
    }
}

fn take_expr(e: &mut Expr, owned: &HashMap<String, bool>, variants: &Variants, defs: &VariantDefs) {
    match e {
        Expr::Match { scrutinee, arms, .. } => {
            take_expr(scrutinee, owned, variants, defs);
            let scrut = match scrutinee.as_ref() {
                Expr::Ident { name, span } => owned.get(name).map(|known| (name.clone(), *span, *known)),
                _ => None,
            };
            for a in arms.iter_mut() {
                if let Some((t, tsp, known)) = &scrut {
                    if let Some(i) = taken_field(a, variants, defs, *known) {
                        let sp = a.body.span();
                        a.body = Expr::Call {
                            func: Box::new(Expr::Ident { name: "enum_take".into(), span: sp }),
                            type_args: vec![],
                            args: vec![Expr::Ident { name: t.clone(), span: *tsp }, Expr::Int { value: i as i64, span: sp }],
                            span: sp,
                        };
                        continue;
                    }
                    take_moved_binder(a, t, *tsp, variants, defs, *known);
                    take_moved_structs(a, t, *tsp, variants, defs, *known);
                }
                take_expr(&mut a.body, owned, variants, defs);
            }
        }
        Expr::Block(b) | Expr::On { body: b, .. } => take_block(b, owned, variants, defs),
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            take_expr(cond, owned, variants, defs);
            take_block(then_block, owned, variants, defs);
            for el in elsifs {
                take_block(&mut el.body, owned, variants, defs);
            }
            if let Some(b) = else_block {
                take_block(b, owned, variants, defs);
            }
        }
        _ => {}
    }
}

/// The arm is `V(.., s, ..) => s` with `s` an owned field the release kinds cover: its index.
fn taken_field(a: &MatchArm, variants: &Variants, defs: &VariantDefs, known: bool) -> Option<usize> {
    // An arm whose block holds only the name is the same arm (`arm_block`).
    let body = match &a.body {
        Expr::Block(b) if b.stmts.is_empty() => b.tail.as_deref()?,
        e => e,
    };
    let Expr::Ident { name: s, .. } = body else { return None };
    let Pattern::Variant { name: v, args, .. } = &a.pattern else { return None };
    let i = args.iter().position(|p| matches!(p, Pattern::Ident(n, _) if n == s))?;
    if !variants.get(v.as_str()).and_then(|o| o.get(i)).copied().unwrap_or(false) {
        return None;
    }
    let (tparams, fields) = defs.get(v)?;
    let generic = matches!(fields.get(i)?, Type::Named { name, args, .. } if args.is_empty() && tparams.contains(name));
    if generic && !known {
        return None;
    }
    taken_kind(body)?;
    Some(i)
}

/// `V(.., s, ..) => body` where the body moves the binder `s` of an owned field to another
/// place (`u = s` at any depth, an argument of a call that does not only read it, or `s` as the
/// tail of the arm's block): `s` is moved out of `t`, as in Rust. The arm starts with
/// `s = enum_take(t, i)` and the pattern leaves that field as `_`, so `s` is a local the arm owns
/// (released or moved like any other) and the scope end releases `t` with what it still owns
/// (SPEC «Memoria»). The binder must not be bound again in
/// the arm; a generic field needs the type arguments of `t` from a signature, as `taken_field`.
fn take_moved_binder(a: &mut MatchArm, t: &str, tsp: Span, variants: &Variants, defs: &VariantDefs, known: bool) {
    let Pattern::Variant { name: v, args, .. } = &a.pattern else { return };
    let Some((tparams, fields)) = defs.get(v) else { return };
    let owned = variants.get(v.as_str());
    let mut found = None;
    for (i, p) in args.iter().enumerate() {
        let Pattern::Ident(s, psp) = p else { continue };
        if !owned.and_then(|o| o.get(i)).copied().unwrap_or(false) {
            continue;
        }
        let generic = matches!(fields.get(i), Some(Type::Named { name, args, .. }) if args.is_empty() && tparams.contains(name));
        if generic && !known {
            continue;
        }
        let body = arm_block(&a.body);
        let mut scan = BinderScan { name: s, moved: None, rebound: false };
        scan.block(&body, true);
        let Some(occ) = scan.moved.filter(|_| !scan.rebound) else { continue };
        // A struct goes out of the box where it moves (`take_moved_structs`): taken here, a call
        // that takes it would get the box while this binder still answers for it. Only one bound
        // to another local (`u = e`) is taken here.
        match taken_kind(&occ) {
            None => continue,
            Some(k) if k.starts_with("struct:") && !block_rebinds_to(&body, s) => continue,
            _ => {}
        }
        found = Some((i, s.clone(), *psp, occ.span()));
        break;
    }
    let Some((i, s, psp, osp)) = found else { return };
    if let Pattern::Variant { args, .. } = &mut a.pattern {
        args[i] = Pattern::Wild(psp);
    }
    let take = Stmt::Let {
        name: s,
        ty: None,
        init: Expr::Call {
            func: Box::new(Expr::Ident { name: "enum_take".into(), span: osp }),
            type_args: vec![],
            args: vec![Expr::Ident { name: t.to_string(), span: tsp }, Expr::Int { value: i as i64, span: osp }],
            span: osp,
        },
        frozen: false,
        stack: false,
        span: psp,
    };
    let mut body = arm_block(&a.body);
    body.stmts.insert(0, take);
    a.body = Expr::Block(body);
}

/// `V(.., e, ..) => … F(e) …` with `e` a struct the box owns: each place the arm moves it from (an
/// argument of a call that does not only read it, a `return`, the arm's tail) takes it out of `t`
/// there (`enum_take(t, i)`). On a path that does not move it the box still owns it, and the scope
/// end releases it with `t` (SPEC «Memoria»). A binder moved to another local keeps the old rule.
fn take_moved_structs(a: &mut MatchArm, t: &str, tsp: Span, variants: &Variants, defs: &VariantDefs, known: bool) {
    let Pattern::Variant { name: v, args, .. } = &a.pattern else { return };
    let Some((tparams, fields)) = defs.get(v) else { return };
    let owned = variants.get(v.as_str());
    for (i, p) in args.clone().iter().enumerate() {
        let Pattern::Ident(s, _) = p else { continue };
        if !owned.and_then(|o| o.get(i)).copied().unwrap_or(false) {
            continue;
        }
        let Some(Type::Named { name: ty, args: targs, .. }) = fields.get(i) else { continue };
        let generic = targs.is_empty() && tparams.contains(ty);
        if generic && !known || !generic && !STRUCT_NAMES.with(|n| n.borrow().contains(ty)) {
            continue;
        }
        let body = arm_block(&a.body);
        let mut scan = BinderScan { name: s, moved: None, rebound: false };
        scan.block(&body, true);
        if scan.rebound || block_rebinds_to(&body, s) {
            continue;
        }
        let take = TakeStruct { name: s, t, tsp, i };
        take.tail(&mut a.body);
    }
}

/// `u = name` (or `u = name.f`) anywhere in `b`.
fn block_rebinds_to(b: &Block, name: &str) -> bool {
    let mut inits = HashMap::new();
    binding_inits(b, &mut inits);
    inits.values().flatten().any(|e| matches!(e, Expr::Ident { name: n, .. } if n == name))
}

/// Rewrites the moves of the struct binder `name` to `enum_take(t, i)` (`take_moved_structs`).
struct TakeStruct<'a> {
    name: &'a str,
    t: &'a str,
    tsp: Span,
    i: usize,
}

impl TakeStruct<'_> {
    /// `e` is where a value moves out: the name itself is taken.
    fn mv(&self, e: &mut Expr) {
        match e {
            Expr::Ident { name, span } if name == self.name && is_struct_value(&Expr::Ident { name: name.clone(), span: *span }) => {
                let sp = *span;
                *e = Expr::Call {
                    func: Box::new(Expr::Ident { name: "enum_take".into(), span: sp }),
                    type_args: vec![],
                    args: vec![Expr::Ident { name: self.t.into(), span: self.tsp }, Expr::Int { value: self.i as i64, span: sp }],
                    span: sp,
                };
            }
            _ => self.expr(e),
        }
    }

    /// The value of the arm: a name there is moved to whoever reads the `match`.
    fn tail(&self, e: &mut Expr) {
        match e {
            Expr::Block(b) => self.block(b, true),
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                self.block(then_block, true);
                for a in elsifs {
                    self.expr(&mut a.cond);
                    self.block(&mut a.body, true);
                }
                if let Some(b) = else_block {
                    self.block(b, true);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                self.expr(scrutinee);
                arms.iter_mut().for_each(|a| self.tail(&mut a.body));
            }
            _ => self.mv(e),
        }
    }

    fn block(&self, b: &mut Block, tail: bool) {
        for st in &mut b.stmts {
            match st {
                Stmt::Let { init: e, .. } | Stmt::Assign { value: e, .. } | Stmt::Expr(e) => self.expr(e),
                Stmt::Return { value: Some(e), .. } => self.tail(e),
                Stmt::While { cond, body, .. } => {
                    self.expr(cond);
                    self.block(body, false);
                }
                _ => {}
            }
        }
        if let Some(t) = &mut b.tail {
            if tail {
                self.tail(t);
            } else {
                self.expr(t);
            }
        }
    }

    fn expr(&self, e: &mut Expr) {
        match e {
            Expr::Call { func, args, .. } => {
                for (i, a) in args.iter_mut().enumerate() {
                    if only_reads(func, i) {
                        self.expr(a);
                    } else {
                        self.mv(a);
                    }
                }
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                self.block(then_block, false);
                for a in elsifs {
                    self.expr(&mut a.cond);
                    self.block(&mut a.body, false);
                }
                if let Some(b) = else_block {
                    self.block(b, false);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                self.expr(scrutinee);
                arms.iter_mut().for_each(|a| self.expr(&mut a.body));
            }
            Expr::Block(b) | Expr::On { body: b, .. } => self.block(b, false),
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => self.expr(expr),
            _ => {}
        }
    }
}

/// Where an arm moves the name `name` (`take_moved_binder`): the first `u = name` or call argument
/// outside `borrows_args` at any depth, or `name` as the tail of the arm's block. `rebound` is set when the arm binds `name` again (a
/// `name = …`, or a pattern of a nested `match`).
struct BinderScan<'a> {
    name: &'a str,
    moved: Option<Expr>,
    rebound: bool,
}

impl BinderScan<'_> {
    fn is_name(&self, e: &Expr) -> bool {
        matches!(e, Expr::Ident { name, .. } if name == self.name)
    }

    fn mv(&mut self, e: &Expr) {
        if self.moved.is_none() && self.is_name(e) {
            self.moved = Some(e.clone());
        }
    }

    fn block(&mut self, b: &Block, arm: bool) {
        for st in &b.stmts {
            match st {
                Stmt::Let { name, init, .. } => {
                    self.mv(init);
                    self.expr(init);
                    if name == self.name {
                        self.rebound = true;
                    }
                }
                Stmt::Assign { target, value, .. } => {
                    self.mv(value);
                    self.expr(value);
                    if self.is_name(target) {
                        self.rebound = true;
                    }
                }
                Stmt::Expr(e) | Stmt::Return { value: Some(e), .. } => self.expr(e),
                Stmt::While { cond, body, .. } => {
                    self.expr(cond);
                    self.block(body, false);
                }
                _ => {}
            }
        }
        if let Some(t) = &b.tail {
            if arm {
                self.mv(t);
            }
            self.expr(t);
        }
    }

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Block(b) | Expr::On { body: b, .. } => self.block(b, false),
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                self.block(then_block, false);
                for el in elsifs {
                    self.expr(&el.cond);
                    self.block(&el.body, false);
                }
                if let Some(b) = else_block {
                    self.block(b, false);
                }
            }
            Expr::Match { scrutinee, arms, .. } => {
                self.expr(scrutinee);
                for a in arms {
                    if pattern_binds(&a.pattern, self.name) {
                        self.rebound = true;
                    }
                    self.block(&arm_block(&a.body), false);
                }
            }
            // An argument of a call that does not only read it (`eat(s)`, `xs.push(s)`, `Some(s)`).
            Expr::Call { func, args, .. } => {
                for (i, a) in args.iter().enumerate() {
                    if !only_reads(func, i) {
                        self.mv(a);
                    }
                    self.expr(a);
                }
            }
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => self.expr(expr),
            Expr::Field { base, .. } => self.expr(base),
            _ => {}
        }
    }
}

/// `dict_get(..)` / `chan_recv(..)`: a fresh `Option` box.
fn is_recv_call(e: &Expr) -> bool {
    matches!(e, Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "dict_get" || name == "chan_recv"))
}
