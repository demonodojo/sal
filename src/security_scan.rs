//! Conservative source-level inventory, NOT resolved semantic enforcement.
use crate::ast::{Block, Expr, ForIter, Item, Program, Stmt};
use crate::capabilities::{Capability, CapabilitySet};
use crate::security_scopes::{ScopedCapability, ScopedSet};
use crate::security_intrinsics::{known_builtin_capabilities, extern_capabilities};

pub fn source_capabilities(program: &Program) -> CapabilitySet {
    let mut used = CapabilitySet::empty();
    for item in &program.items {
        match item {
            Item::Fn(f) => {
                used = used.union(function_capabilities(f));
            }
            Item::Const(c) => expr(&c.value, &mut used),
            Item::Protocol(p) => {
                for method in &p.methods {
                    if let Some(body) = &method.body { block(body, &mut used); }
                }
            }
            _ => {}
        }
    }
    used
}

/// Conservative operation inventory for a single transformed function.
/// This is deliberately not a substitute for resolved call/effect checking.
pub fn function_capabilities(f: &crate::ast::FnDef) -> CapabilitySet {
    let mut used = CapabilitySet::empty();
    if f.is_extern() { used = used.union(extern_capabilities()); }
    block(&f.body, &mut used);
    used
}

fn block(b: &Block, used: &mut CapabilitySet) {
    for s in &b.stmts { stmt(s, used); }
    if let Some(t) = &b.tail { expr(t, used); }
}

fn stmt(s: &Stmt, used: &mut CapabilitySet) {
    match s {
        Stmt::Let { init, .. } => expr(init, used),
        Stmt::Expr(e) => expr(e, used),
        Stmt::Assign { target, value, .. } => {
            expr(target, used);
            expr(value, used);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value { expr(v, used); }
        }
        Stmt::While { cond, body, .. } => {
            expr(cond, used);
            block(body, used);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => block(body, used),
        Stmt::For { iter, body, .. } => {
            match iter {
                ForIter::Range { start, end } => {
                    expr(start, used);
                    expr(end, used);
                }
                ForIter::Ref(e) | ForIter::Value(e) => expr(e, used),
            }
            block(body, used);
        }
        Stmt::Break { .. } => {}
    }
}

fn expr(e: &Expr, used: &mut CapabilitySet) {
    match e {
        // Count references as well as direct calls to catch obvious function-value
        // uses. Shadowed names may over-report; resolution is future work.
        Expr::Ident { name, .. } => {
            if let Some(caps) = known_builtin_capabilities(name) {
                *used = used.union(caps);
            }
        }
        Expr::Call { func, args, .. } => {
            expr(func, used);
            for a in args { expr(a, used); }
        }
        Expr::Lambda { body, .. } => expr(body, used),
        Expr::Binary { left, right, .. } => {
            expr(left, used);
            expr(right, used);
        }
        Expr::Unary { expr: e, .. } | Expr::To { expr: e, .. } => expr(e, used),
        Expr::Try { expr: e, on_err, .. } => {
            expr(e, used);
            for s in on_err { stmt(s, used); }
        }
        Expr::Block(b) | Expr::On { body: b, .. } => block(b, used),
        Expr::TensorLit { rows, .. } => {
            for row in rows { for cell in row { expr(cell, used); } }
        }
        Expr::Field { base, .. } => expr(base, used),
        Expr::Match { scrutinee, arms, .. } => {
            expr(scrutinee, used);
            for arm in arms { expr(&arm.body, used); }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr(cond, used);
            block(then_block, used);
            for arm in elsifs {
                expr(&arm.cond, used);
                block(&arm.body, used);
            }
            if let Some(b) = else_block { block(b, used); }
        }
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. }
        | Expr::Bool { .. } | Expr::String { .. } => {}
    }
}


fn literal_request(func: &Expr, args: &[Expr]) -> Option<ScopedCapability> {
    let Expr::Ident { name, .. } = func else { return None };
    let (cap, arity) = match name.as_str() {
        "read_file" => (Capability::FsRead, 1),
        "path_readable" | "realpath" => (Capability::FsMetadata, 1),
        "write_file" => (Capability::FsWrite, 2),
        "getenv" => (Capability::EnvRead, 1),
        _ => return None,
    };
    if args.len() != arity { return None; }
    let Expr::String { value, parts, .. } = &args[0] else { return None };
    if !parts.is_empty() { return None; }
    match cap {
        Capability::EnvRead => ScopedCapability::environment(cap, value).ok(),
        _ => ScopedCapability::path(cap, value).ok(),
    }
}

/// Literal descriptors are an audit refinement, not runtime authorization.
/// Any dynamic, ambiguous or malformed resource retains the global request.
pub fn function_requests(f: &crate::ast::FnDef) -> ScopedSet {
    let mut used = ScopedSet::default();
    if f.is_extern() { used.insert(ScopedCapability::unrestricted(Capability::Ffi)); }
    scoped_block(&f.body, &mut used);
    used
}

pub fn source_requests(program: &Program) -> ScopedSet {
    let mut used = ScopedSet::default();
    for item in &program.items {
        match item {
            Item::Fn(f) => for cap in function_requests(f).iter() { used.insert(cap.clone()); },
            Item::Const(c) => scoped_expr(&c.value, &mut used),
            Item::Protocol(p) => for method in &p.methods {
                if let Some(body) = &method.body { scoped_block(body, &mut used); }
            },
            _ => {}
        }
    }
    used
}

fn scoped_block(b: &Block, used: &mut ScopedSet) {
    for s in &b.stmts { scoped_stmt(s, used); }
    if let Some(t) = &b.tail { scoped_expr(t, used); }
}

fn scoped_stmt(s: &Stmt, used: &mut ScopedSet) {
    match s {
        Stmt::Let { init, .. } => scoped_expr(init, used),
        Stmt::Expr(e) => scoped_expr(e, used),
        Stmt::Assign { target, value, .. } => {
            scoped_expr(target, used);
            scoped_expr(value, used);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value { scoped_expr(v, used); }
        }
        Stmt::While { cond, body, .. } => {
            scoped_expr(cond, used);
            scoped_block(body, used);
        }
        Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => scoped_block(body, used),
        Stmt::For { iter, body, .. } => {
            match iter {
                ForIter::Range { start, end } => {
                    scoped_expr(start, used);
                    scoped_expr(end, used);
                }
                ForIter::Ref(e) | ForIter::Value(e) => scoped_expr(e, used),
            }
            scoped_block(body, used);
        }
        Stmt::Break { .. } => {}
    }
}

fn scoped_expr(e: &Expr, used: &mut ScopedSet) {
    match e {
        // Count references as well as direct calls to catch obvious function-value
        // uses. Shadowed names may over-report; resolution is future work.
        Expr::Ident { name, .. } => {
            if let Some(caps) = known_builtin_capabilities(name) {
                for cap in caps.iter() { used.insert(ScopedCapability::unrestricted(cap)); }
            }
        }
        Expr::Call { func, args, .. } => {
            if let Some(request) = literal_request(func, args) {
                used.insert(request);
            } else {
                scoped_expr(func, used);
            }
            for a in args { scoped_expr(a, used); }
        }
        Expr::Lambda { body, .. } => scoped_expr(body, used),
        Expr::Binary { left, right, .. } => {
            scoped_expr(left, used);
            scoped_expr(right, used);
        }
        Expr::Unary { expr: e, .. } | Expr::To { expr: e, .. } => scoped_expr(e, used),
        Expr::Try { expr: e, on_err, .. } => {
            scoped_expr(e, used);
            for s in on_err { scoped_stmt(s, used); }
        }
        Expr::Block(b) | Expr::On { body: b, .. } => scoped_block(b, used),
        Expr::TensorLit { rows, .. } => {
            for row in rows { for cell in row { scoped_expr(cell, used); } }
        }
        Expr::Field { base, .. } => scoped_expr(base, used),
        Expr::Match { scrutinee, arms, .. } => {
            scoped_expr(scrutinee, used);
            for arm in arms { scoped_expr(&arm.body, used); }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            scoped_expr(cond, used);
            scoped_block(then_block, used);
            for arm in elsifs {
                scoped_expr(&arm.cond, used);
                scoped_block(&arm.body, used);
            }
            if let Some(b) = else_block { scoped_block(b, used); }
        }
        Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. }
        | Expr::Bool { .. } => {}
        Expr::String { parts, .. } => {
            for part in parts {
                if let crate::ast::StringPart::Interp(name) = part {
                    if let Some(caps) = known_builtin_capabilities(name) {
                        for cap in caps.iter() { used.insert(ScopedCapability::unrestricted(cap)); }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::Capability;
    #[test]
    fn pure_and_sensitive_source() {
        let p = crate::parser::parse("fn main() -> Int\n    42\n").unwrap();
        assert_eq!(source_capabilities(&p), CapabilitySet::empty());
        let p = crate::parser::parse("fn main() -> Int ! io, alloc\n    s = read_file(\"test\")\n    print_str(s)\n    0\n").unwrap();
        let used = source_capabilities(&p);
        assert!(used.contains(Capability::FsRead));
        assert!(used.contains(Capability::StdioWrite));
        assert!(!used.contains(Capability::FsWrite));
    }
}

/// Inventory runtime entry points without a security classification.
/// A name appearing here must be reviewed before mandatory enforcement.
/// This is intentionally not an allowlist of pure operations.
pub fn unclassified_runtime_references(program: &Program) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let mut note = |e: &mut Expr| {
        if let Expr::Ident { name, .. } = e {
            if crate::infer::is_runtime_builtin(name)
                && known_builtin_capabilities(name).is_none()
            {
                names.insert(name.clone());
            }
        }
    };
    for item in &program.items {
        match item {
            Item::Fn(f) => {
                let mut b = f.body.clone();
                crate::specialize::walk_block(&mut b, &mut note, &mut |_| {});
            }
            Item::Protocol(p) => {
                for m in &p.methods {
                    if let Some(b) = &m.body {
                        let mut b = b.clone();
                        crate::specialize::walk_block(&mut b, &mut note, &mut |_| {});
                    }
                }
            }
            Item::Const(c) => {
                let mut e = c.value.clone();
                crate::specialize::walk_expr(&mut e, &mut note, &mut |_| {});
            }
            _ => {}
        }
    }
    names
}
