//! String interpolation: `f"a#{x}b"` is `"a" + x + "b"`.
//!
//! The parser keeps the structured `parts` on the literal (formatters need
//! them); this pass, run before type checking, replaces each interpolated
//! literal with a left-associated `+` chain that starts with a string literal.
//! That chain concatenates (copying `x`) and so needs the `alloc` effect, and
//! `x` has to be a `String` like any other right operand of `+`.
use crate::ast::*;
use crate::span::Span;

pub fn expand_interpolation(prog: &mut Program) {
    for item in &mut prog.items {
        if let Item::Fn(f) = item {
            block(&mut f.body);
        }
    }
}

fn block(b: &mut Block) {
    for st in &mut b.stmts {
        match st {
            Stmt::InlineFor { body, .. } | Stmt::Parallel { body, .. } => block(body),
            Stmt::For { iter, body, .. } => {
                match &mut **iter {
                    ForIter::Range { start, end } => {
                        expr(start);
                        expr(end);
                    }
                    ForIter::Ref(e) | ForIter::Value(e) => expr(e),
                }
                block(body);
            }
            Stmt::Break { .. } => {}
            Stmt::Let { init, .. } => expr(init),
            Stmt::Expr(e) => expr(e),
            Stmt::Assign { target, value, .. } => {
                expr(target);
                expr(value);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    expr(v);
                }
            }
            Stmt::While { cond, body, .. } => {
                expr(cond);
                block(body);
            }
        }
    }
    if let Some(t) = &mut b.tail {
        expr(t);
    }
}

fn expr(e: &mut Expr) {
    match e {
        Expr::String { parts, span, .. } if !parts.is_empty() => {
            let parts = std::mem::take(parts);
            *e = chain(parts, *span);
        }
        Expr::Call { func, args, .. } => {
            expr(func);
            for a in args {
                expr(a);
            }
        }
        Expr::Field { base, .. } => expr(base),
        Expr::Binary { left, right, .. } => {
            expr(left);
            expr(right);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::To { expr: inner, .. }
        | Expr::Try { expr: inner, .. } => expr(inner),
        Expr::Block(b) => block(b),
        Expr::On { body, .. } => block(body),
        Expr::TensorLit { rows, .. } => {
            for row in rows {
                for c in row {
                    expr(c);
                }
            }
        }
        Expr::Match { scrutinee, arms, .. } => {
            expr(scrutinee);
            for arm in arms {
                expr(&mut arm.body);
            }
        }
        Expr::If { cond, then_block, elsifs, else_block, .. } => {
            expr(cond);
            block(then_block);
            for arm in elsifs {
                expr(&mut arm.cond);
                block(&mut arm.body);
            }
            if let Some(b) = else_block {
                block(b);
            }
        }
        Expr::Lambda { body, .. } => expr(body),
        _ => {}
    }
}

fn chain(parts: Vec<StringPart>, sp: Span) -> Expr {
    let lit = |value: String| Expr::String { value, parts: Vec::new(), span: sp };
    let add = |left: Expr, right: Expr| Expr::Binary {
        op: BinOp::Add,
        left: Box::new(left),
        right: Box::new(right),
        span: sp,
    };
    let mut acc: Option<Expr> = None;
    for part in parts {
        let next = match part {
            StringPart::Lit(t) => lit(t),
            StringPart::Interp(name) => Expr::Ident { name, span: sp },
        };
        acc = Some(match acc {
            Some(left) => add(left, next),
            // A chain must start with a literal so `+` is a concatenation
            // that copies, not an alias of the interpolated variable.
            None => match next {
                s @ Expr::String { .. } => s,
                other => add(lit(String::new()), other),
            },
        });
    }
    acc.expect("non-empty parts")
}

/// `e` is the type table's `Option[T]` (`None`, `Some(T)`) or `Result[T, E]` (`Ok(T)`, `Err(E)`),
/// whether `with_prelude_enums` injected it or a module (the prelude) wrote it out. Every copy
/// in a module graph is the same type (SPEC «Módulos»): they neither clash nor get renamed.
pub fn is_table_enum(e: &EnumDef) -> bool {
    let param = |t: &Type, p: &str| matches!(t, Type::Named { name, args, .. } if name == p && args.is_empty());
    let shape: &[(&str, Option<&str>)] = match (e.name.as_str(), e.type_params.as_slice()) {
        ("Option", [t]) if t == "T" => &[("None", None), ("Some", Some("T"))],
        ("Result", [t, x]) if t == "T" && x == "E" => &[("Ok", Some("T")), ("Err", Some("E"))],
        _ => return false,
    };
    e.protocols.is_empty()
        && e.variants.len() == shape.len()
        && e.variants.iter().zip(shape).all(|(v, (name, field))| {
            v.name == *name
                && match field {
                    None => v.fields.is_empty(),
                    Some(p) => v.fields.len() == 1 && param(&v.fields[0], p),
                }
        })
}

/// `Option` and `Result` are part of the language: a file without any `import` that uses them
/// without declaring them gets the type table's definitions appended (at the end, so spans
/// of the user's code do not move). A file with an `import` gets nothing: they reach it from
/// the prelude or through what it imports (SPEC «Módulos»). Only code counts: `Result[` or
/// `enum Result` inside a comment or a string neither injects nor holds back the enum.
pub fn with_prelude_enums(src: &str) -> std::borrow::Cow<'_, str> {
    // A file with an `import` gets `Option` and `Result` from the prelude, directly or through
    // what it imports: a second `Option` in the graph would rename the prelude's, and its
    // `dict_get` would no longer find it (SPEC «Módulos»).
    if src.starts_with("import ") || src.contains("\nimport ") {
        return std::borrow::Cow::Borrowed(src);
    }
    let code = code_only(src);
    let mut extra = String::new();
    for (name, def) in [
        ("Result", "\nenum Result[T, E]\n    Ok(T)\n    Err(E)\n"),
        ("Option", "\nenum Option[T]\n    None\n    Some(T)\n"),
    ] {
        let uses = has_word_then(&code, name, |rest| rest.starts_with('['));
        let declares = has_word_then(&code, "enum", |rest| {
            let rest = rest.trim_start_matches(' ');
            rest.strip_prefix(name)
                .is_some_and(|r| !r.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        });
        if uses && !declares {
            extra.push_str(def);
        }
    }
    if extra.is_empty() {
        std::borrow::Cow::Borrowed(src)
    } else {
        let mut out = src.trim_end_matches('\n').to_string();
        out.push('\n');
        out.push_str(&extra);
        std::borrow::Cow::Owned(out)
    }
}

/// `src` with every comment and string literal blanked to spaces (newlines kept), as the lexer
/// reads them: `#` to the end of the line, and `"…"` with `\` escaping the next byte.
fn code_only(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'"' => {
                out[i] = b' ';
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                    let step = if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] != b'\n' { 2 } else { 1 };
                    for k in i..i + step {
                        out[k] = b' ';
                    }
                    i += step;
                }
                if i < bytes.len() && bytes[i] == b'"' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    // Only ASCII bytes were replaced, by ASCII: still UTF-8.
    String::from_utf8(out).expect("utf-8")
}

/// `code` holds `word` as a whole word (no identifier byte right before or after it) followed
/// by text that `then` accepts.
fn has_word_then(code: &str, word: &str, then: impl Fn(&str) -> bool) -> bool {
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    code.match_indices(word).any(|(at, _)| {
        let rest = &code[at + word.len()..];
        let before_ok = at == 0 || !ident(code.as_bytes()[at - 1]);
        let after_ok = !rest.bytes().next().is_some_and(ident);
        before_ok && after_ok && then(rest)
    })
}
