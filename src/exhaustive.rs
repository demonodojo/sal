// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! A `match` covers every value of its scrutinee, as in Rust (SPEC «match»). The arms are a matrix
//! of patterns, one column per value still to look at: a column of an enum is split by variant,
//! any other type needs an arm that always matches. Mirror: `selfhost/sem/exhaustive.sal`.

use crate::ast::{MatchArm, Pattern, Type};
use crate::diag::{DiagResult, Diagnostic, ErrorCode};
use crate::infer::{subst_type_params, TypeEnv};
use crate::span::Span;

/// `E_TYPE` when some value of type `ty` matches no arm.
pub(crate) fn check(arms: &[MatchArm], ty: &Type, types: &TypeEnv, span: Span) -> DiagResult<()> {
    let rows = arms.iter().map(|a| vec![Some(&a.pattern)]).collect();
    match missing(rows, vec![Some(ty.clone())], types, span) {
        Some(values) => Err(vec![Diagnostic::new(
            ErrorCode::EType,
            match values[0].as_str() {
                "_" => "`match` does not cover every value: add a `_` arm".to_string(),
                v => format!("`match` does not cover `{v}`: add that arm or `_`"),
            },
            span,
        )]),
        None => Ok(()),
    }
}

/// `None` in a row is a position that takes any value.
type Row<'a> = Vec<Option<&'a Pattern>>;

/// One value per column, as text, that no row matches. A column of type `None` is not known.
fn missing(rows: Vec<Row<'_>>, cols: Vec<Option<Type>>, types: &TypeEnv, span: Span) -> Option<Vec<String>> {
    let Some((ty, rest)) = cols.split_first() else {
        return rows.is_empty().then(Vec::new);
    };
    let enum_of = ty.as_ref().map(crate::infer::peel_refs).and_then(|t| match t {
        Type::Named { name, args, .. } => types.enum_named(name, true).map(|e| (e, args.as_slice())),
        _ => None,
    });
    // The variant a pattern names, and the patterns of its payload.
    let head = |p: Option<&'_ Pattern>| -> Head {
        match p {
            None | Some(Pattern::Wild(_)) => Head::Any,
            Some(Pattern::Ident(n, _)) => match enum_of {
                Some((e, _)) if e.variants.iter().any(|v| v.name == *n) => Head::Variant(n.clone()),
                _ => Head::Any,
            },
            Some(Pattern::Variant { name, .. }) => {
                Head::Variant(name.rsplit_once("__").map_or(name.as_str(), |(_, short)| short).to_string())
            }
            Some(_) => Head::Literal,
        }
    };
    let split = rows.iter().any(|r| matches!(head(r[0]), Head::Variant(_)));
    if !split {
        // No arm looks at the variant here: what is left are the rows that take any value.
        let any = rows.into_iter().filter(|r| matches!(head(r[0]), Head::Any)).map(|r| r[1..].to_vec()).collect();
        let mut out = missing(any, rest.to_vec(), types, span)?;
        out.insert(0, "_".into());
        return Some(out);
    }
    // A variant of a type the inference does not know: nothing to compare with.
    let (edef, targs) = enum_of?;
    for v in &edef.variants {
        let n = v.fields.len();
        let mut sub: Vec<Row<'_>> = Vec::new();
        for r in &rows {
            let mut row: Row<'_> = match (head(r[0]), r[0]) {
                (Head::Any, _) => vec![None; n],
                (Head::Variant(name), p) if name == v.name => match p {
                    Some(Pattern::Variant { args, .. }) => args.iter().map(Some).collect(),
                    _ => vec![None; n],
                },
                _ => continue,
            };
            row.extend_from_slice(&r[1..]);
            sub.push(row);
        }
        let mut cols: Vec<Option<Type>> =
            v.fields.iter().map(|f| Some(subst_type_params(f, &edef.type_params, targs, span))).collect();
        cols.extend_from_slice(rest);
        if let Some(mut out) = missing(sub, cols, types, span) {
            let tail = out.split_off(n);
            let value = if n == 0 { v.name.clone() } else { format!("{}({})", v.name, out.join(", ")) };
            return Some(std::iter::once(value).chain(tail).collect());
        }
    }
    None
}

enum Head {
    Any,
    Variant(String),
    Literal,
}
