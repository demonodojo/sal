//! Conservative source-level inventory, NOT resolved semantic enforcement.
use crate::ast::{Block, Expr, ForIter, Item, Program, Stmt};
use crate::capabilities::{Capability, CapabilitySet};
use crate::security_scopes::{ScopedCapability, ScopedSet};
use crate::security_intrinsics::known_builtin_capabilities;

pub fn source_capabilities(program: &Program) -> CapabilitySet {
    source_requests(program).iter().map(ScopedCapability::capability).collect()
}

pub fn function_capabilities(f: &crate::ast::FnDef) -> CapabilitySet {
    function_requests(f).iter().map(ScopedCapability::capability).collect()
}

fn literal_request(func: &Expr, args: &[Expr]) -> Option<ScopedCapability> {
    let Expr::Ident { name, .. } = func else { return None };
    literal_builtin_request(name, args)
}

fn literal_builtin_request(name: &str, args: &[Expr]) -> Option<ScopedCapability> {
    let (cap, arity) = match name {
        "read_file" | "file_len" => (Capability::FsRead, 1),
        "file_byte" => (Capability::FsRead, 2),
        "path_readable" | "realpath" => (Capability::FsMetadata, 1),
        "write_file" | "file_create" => (Capability::FsWrite, 2),
        "getenv" | "env_len" => (Capability::EnvRead, 1),
        "env_byte" => (Capability::EnvRead, 2),
        "tcp_probe" | "tcp_open" => (Capability::NetConnect, 2),
        "tcp_recv_byte" | "tcp_close" => (Capability::NetConnect, 3),
        "tcp_send_byte" => (Capability::NetConnect, 4),
        "tcp_listen" => (Capability::NetListen, 2),
        "tcp_accept" | "tcp_server_recv_byte" | "tcp_server_close" | "tcp_listener_close" => (Capability::NetListen, 3),
        "tcp_server_send_byte" => (Capability::NetListen, 4),
        _ => return None,
    };
    if args.len() != arity { return None; }
    let Expr::String { value, parts, .. } = &args[0] else { return None };
    if !parts.is_empty() { return None; }
    match cap {
        Capability::EnvRead => ScopedCapability::environment(cap, value).ok(),
        Capability::NetConnect | Capability::NetListen => {
            let Expr::Int { value: port, .. } = &args[1] else { return None };
            ScopedCapability::endpoint(cap, value, u16::try_from(*port).ok()?).ok()
        },
        _ => ScopedCapability::path(cap, value).ok(),
    }
}

/// Requests for a builtin already identified by the type checker. The
/// conservative source scanner also uses the same descriptor rules.
pub(crate) fn resolved_builtin_requests(name: &str, args: &[Expr]) -> Option<ScopedSet> {
    let caps = known_builtin_capabilities(name)?;
    let mut requests = ScopedSet::default();
    if let Some(request) = literal_builtin_request(name, args) {
        requests.insert(request);
    } else {
        for cap in caps.iter() { requests.insert(ScopedCapability::unrestricted(cap)); }
    }
    Some(requests)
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
    fn literal_requests_are_precise_and_dynamic_requests_are_global() {
        let p = crate::parser::parse("fn sample() -> String ! io, alloc\n    read_file(\"/data/a\")\n").unwrap();
        let requests = source_requests(&p);
        assert!(requests.covers(&ScopedCapability::path(Capability::FsRead, "/data/a").unwrap()));
        assert!(!requests.covers(&ScopedCapability::path(Capability::FsRead, "/data/b").unwrap()));
        assert!(!requests.covers(&ScopedCapability::unrestricted(Capability::FsRead)));
        assert!(source_capabilities(&p).contains(Capability::FsRead));

        let p = crate::parser::parse("fn sample(path: String) -> String ! io, alloc\n    read_file(path)\n").unwrap();
        assert!(source_requests(&p).covers(&ScopedCapability::unrestricted(Capability::FsRead)));

        let p = crate::parser::parse("fn sample() -> String ! io, alloc\n    getenv(\"SAL_TEST_TOKEN\")\n").unwrap();
        let requests = source_requests(&p);
        assert!(requests.covers(&ScopedCapability::environment(Capability::EnvRead, "SAL_TEST_TOKEN").unwrap()));
        assert!(!requests.covers(&ScopedCapability::environment(Capability::EnvRead, "PATH").unwrap()));
    }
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
