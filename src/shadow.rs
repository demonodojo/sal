// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! `let` that shadows (SPEC «Bloque»): each one gets a name of its own.
//!
//! The passes after this one know a local by its name in the function: what is moved, what is
//! released, the struct it holds. A `let q` (or a `match` binder) in a block where another `q` is
//! visible is another variable, so mixing them released the outer value with the inner scope.
//! This pass renames the inner one to `q$N` (no identifier of the source holds a `$`), up to the
//! end of its block, right after the parse and its rewrites (`for` binds its variable with `let`),
//! before any type is known. `Diagnostic::new` writes the source name again (`plain`).
//!
//! A name bound by a first assignment is a binding of the block that holds it. The parameters of a
//! lambda keep their names. A call `f(x)` names a local only when that local holds a lambda:
//! `let size = size(x)` calls the function.
use crate::ast::*;

/// A visible binding: its name in the source, its name here and whether it holds a lambda.
struct Bind {
    name: String,
    link: String,
    lambda: bool,
}

struct Shadow {
    scope: Vec<Bind>,
    next: u32,
}

pub fn rename_shadowed(prog: &mut Program) {
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            let mut sh = Shadow { scope: Vec::new(), next: 0 };
            for p in &f.params {
                sh.bind(&p.name, p.name.clone(), false);
            }
            sh.block(&mut f.body);
        }
    }
}

/// `text` with each `q$N` as the source writes it, `q`.
pub fn plain(text: String) -> String {
    if !text.contains('$') {
        return text;
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut prev = ' ';
    while let Some(c) = chars.next() {
        if c == '$' && (prev.is_alphanumeric() || prev == '_') && chars.peek().is_some_and(char::is_ascii_digit) {
            while chars.peek().is_some_and(char::is_ascii_digit) {
                chars.next();
            }
            continue;
        }
        out.push(c);
        prev = c;
    }
    out
}

impl Shadow {
    fn bind(&mut self, name: &str, link: String, lambda: bool) {
        self.scope.push(Bind { name: name.to_string(), link, lambda });
    }

    fn find(&self, name: &str) -> Option<&Bind> {
        self.scope.iter().rev().find(|b| b.name == name)
    }

    /// Binds a new variable `name`, renamed when it hides a visible one.
    fn declare(&mut self, name: &mut String, lambda: bool) {
        let source = name.clone();
        if self.find(&source).is_some() {
            self.next += 1;
            *name = format!("{source}${}", self.next);
        }
        self.bind(&source, name.clone(), lambda);
    }

    fn block(&mut self, b: &mut Block) {
        let open = self.scope.len();
        for st in &mut b.stmts {
            self.stmt(st);
        }
        if let Some(t) = &mut b.tail {
            self.expr(t);
        }
        self.scope.truncate(open);
    }

    fn stmt(&mut self, st: &mut Stmt) {
        match st {
            Stmt::Let { name, init, .. } => {
                self.expr(init);
                let lambda = matches!(init, Expr::Lambda { .. });
                self.declare(name, lambda);
            }
            Stmt::Assign { target, value, .. } => {
                self.expr(value);
                match target {
                    Expr::Ident { name, .. } if self.find(name).is_none() => {
                        let lambda = matches!(value, Expr::Lambda { .. });
                        self.bind(name, name.clone(), lambda);
                    }
                    _ => self.expr(target),
                }
            }
            Stmt::Expr(e) => self.expr(e),
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.expr(v);
                }
            }
            Stmt::While { cond, body, .. } => {
                self.expr(cond);
                self.block(body);
            }
            Stmt::Break { .. } => {}
            Stmt::InlineFor { .. } => unreachable!("`inline for` is unrolled before this pass"),
            Stmt::For { .. } => unreachable!("`for` is rewritten before this pass"),
            Stmt::Parallel { .. } => unreachable!("`parallel` is rewritten before this pass"),
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        match e {
            Expr::Unit { .. } | Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::String { .. } => {}
            Expr::Ident { name, .. } => {
                if let Some(b) = self.find(name) {
                    *name = b.link.clone();
                }
            }
            Expr::Call { func, args, .. } => {
                match func.as_mut() {
                    Expr::Ident { name, .. } => {
                        if let Some(b) = self.find(name).filter(|b| b.lambda) {
                            *name = b.link.clone();
                        }
                    }
                    f => self.expr(f),
                }
                for a in args {
                    self.expr(a);
                }
            }
            Expr::Lambda { params, body, .. } => {
                let open = self.scope.len();
                for p in params.iter() {
                    self.bind(p, p.clone(), false);
                }
                self.expr(body);
                self.scope.truncate(open);
            }
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Unary { expr, .. } | Expr::To { expr, .. } | Expr::Try { expr, .. } => self.expr(expr),
            Expr::Block(b) => self.block(b),
            Expr::On { kernel_index, body, .. } => {
                let open = self.scope.len();
                if let Some(k) = kernel_index {
                    if let KernelShape::Binding(n) = &mut k.shape {
                        if let Some(b) = self.find(n) {
                            *n = b.link.clone();
                        }
                    }
                    for n in &k.names {
                        self.bind(n, n.clone(), false);
                    }
                }
                self.block(body);
                self.scope.truncate(open);
            }
            Expr::TensorLit { rows, .. } => {
                for c in rows.iter_mut().flatten() {
                    self.expr(c);
                }
            }
            Expr::Field { base, .. } => self.expr(base),
            Expr::Match { scrutinee, arms, .. } => {
                self.expr(scrutinee);
                for a in arms {
                    let open = self.scope.len();
                    self.pattern(&mut a.pattern);
                    self.expr(&mut a.body);
                    self.scope.truncate(open);
                }
            }
            Expr::If { cond, then_block, elsifs, else_block, .. } => {
                self.expr(cond);
                self.block(then_block);
                for x in elsifs {
                    self.expr(&mut x.cond);
                    self.block(&mut x.body);
                }
                if let Some(b) = else_block {
                    self.block(b);
                }
            }
        }
    }

    /// The binders of a pattern. A variant without payload parses as `Pattern::Ident` too, and is
    /// never the name of a visible local (`None`).
    fn pattern(&mut self, p: &mut Pattern) {
        match p {
            Pattern::Ident(name, _) if !name.starts_with(char::is_uppercase) => self.declare(name, false),
            Pattern::Variant { args, .. } => {
                for a in args {
                    self.pattern(a);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::plain;

    #[test]
    fn plain_gives_back_the_source_name() {
        assert_eq!(plain("use of moved value `q$12.a` ($map_3, d$x)".into()), "use of moved value `q.a` ($map_3, d$x)");
    }
}
