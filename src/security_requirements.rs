//! Preliminary declaration parser. Not wired into code generation: until
//! module provenance and operation checking are implemented, accepting these
//! declarations in the main parser would misleadingly imply enforcement.
use crate::capabilities::{Capability, CapabilitySet};
use crate::diag::{Diagnostic, ErrorCode};
use crate::lexer::{lex, TokenKind};
use crate::span::Span;
use crate::security_scopes::{ScopedCapability, ScopedSet};

#[derive(Debug, Clone, Default)]
pub struct Requirements {
    pub entries: Vec<(Capability, Span)>,
    pub scoped: ScopedSet,
    pub has_restricted: bool,
}

impl Requirements {
    pub fn capabilities(&self) -> CapabilitySet {
        // Restricted requests must never become unrestricted grants.
        self.entries.iter().filter_map(|(cap, _)| {
            self.scoped.covers(&ScopedCapability::unrestricted(*cap)).then_some(*cap)
        }).collect()
    }
}

/// Parse the optional leading declaration using the real SAL lexer.
/// Returns the token index at which the remainder of the module begins.
pub fn parse_requirements(source: &str) -> Result<(Requirements, usize), Diagnostic> {
    let tokens = lex(source)?;
    parse_requirement_tokens(&tokens)
}

pub(crate) fn parse_requirement_tokens(tokens: &[crate::lexer::Token]) -> Result<(Requirements, usize), Diagnostic> {
    let mut i = 0;
    let mut result = Requirements::default();
    let mut seen = CapabilitySet::empty();
    let error = |i: usize, msg: &str| {
        Diagnostic::new(ErrorCode::EParse, msg, tokens[i.min(tokens.len() - 1)].span)
    };
    while matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) {
        i += 1;
    }
    if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(s)) if s == "requires") {
        return Ok((result, i));
    }
    i += 1;
    if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) {
        return Err(error(i, "expected newline after requires"));
    }
    while matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) {
        i += 1;
    }
    if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Indent)) {
        return Err(error(i, "expected indented capability list"));
    }
    i += 1;
    loop {
        while matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline)) {
            i += 1;
        }
        if matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dedent)) {
            if result.entries.is_empty() {
                return Err(error(i, "empty requires block"));
            }
            return Ok((result, i + 1));
        }
        let start = i;
        let (scope, next, restricted) = parse_descriptor_tokens(tokens, i)?;
        i = next;
        let cap = scope.capability();
        if restricted { result.has_restricted = true; }
        else if !seen.insert(cap) { return Err(error(start, "duplicate capability")); }
        if !result.scoped.insert(scope) {
            return Err(error(start, "duplicate scoped capability"));
        }
        if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline | TokenKind::Dedent)) {
            return Err(error(i, "expected one capability per line"));
        }
        result.entries.push((cap, tokens[start].span));
    }
}

/// Parse a single capability descriptor using the same token grammar in
/// requires and import allow clauses. Returns its end without consuming a
/// list separator.
pub(crate) fn parse_descriptor_tokens(tokens: &[crate::lexer::Token], mut i: usize)
    -> Result<(ScopedCapability, usize, bool), Diagnostic>
{
    let error = |i: usize, msg: &str| Diagnostic::new(ErrorCode::EParse, msg,
        tokens[i.min(tokens.len() - 1)].span);
    let start = i;
    let Some(TokenKind::Ident(first)) = tokens.get(i).map(|t| &t.kind) else {
        return Err(error(i, "expected capability name"));
    };
    let mut name = first.clone();
    i += 1;
    while matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Dot)) {
        i += 1;
        let Some(TokenKind::Ident(part)) = tokens.get(i).map(|t| &t.kind) else {
            return Err(error(i, "expected capability name component"));
        };
        name.push('.');
        name.push_str(part);
        i += 1;
    }
    let cap = name.parse::<Capability>().map_err(|e| {
        Diagnostic::new(ErrorCode::EParse, e.to_string(), tokens[start].span)
    })?;
    let restricted = matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::LParen));
    let scope = if restricted {
        i += 1;
        let Some(TokenKind::String(value)) = tokens.get(i).map(|t| &t.kind) else {
            return Err(error(i, "expected literal resource string"));
        };
        i += 1;
        let parsed = match cap {
            Capability::NetConnect | Capability::NetListen => {
                if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Comma)) {
                    return Err(error(i, "expected endpoint port"));
                }
                i += 1;
                let Some(TokenKind::Int(port)) = tokens.get(i).map(|t| &t.kind) else {
                    return Err(error(i, "expected literal port"));
                };
                let port = u16::try_from(*port).map_err(|_| error(i, "port out of range"))?;
                i += 1;
                ScopedCapability::endpoint(cap, value, port)
            }
            Capability::EnvRead | Capability::EnvWrite => ScopedCapability::environment(cap, value),
            _ => ScopedCapability::path(cap, value),
        }.map_err(|message| error(start, &message))?;
        if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::RParen)) {
            return Err(error(i, "expected closing parenthesis"));
        }
        i += 1;
        parsed
    } else {
        ScopedCapability::unrestricted(cap)
    };
    Ok((scope, i, restricted))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omitted_means_empty() {
        let (r, _) = parse_requirements("fn main() -> Int\n    0\n").unwrap();
        assert_eq!(r.capabilities(), CapabilitySet::empty());
    }
    #[test]
    fn indented_declaration() {
        let (r, _) = parse_requirements("requires\n    fs.read\n    net.connect\n\nfn main() -> Int\n    0\n").unwrap();
        assert!(r.capabilities().contains(Capability::FsRead));
        assert!(r.capabilities().contains(Capability::NetConnect));
        assert_eq!(r.entries.len(), 2);
    }
    #[test]
    fn restricted_declarations_do_not_grant_coarse_authority() {
        let source = "requires\n    fs.read(\"/tmp/\")\n    fs.read(\"/var/\")\n    net.connect(\"example.com\", 443)\nfn main() -> Int\n    0\n";
        let (r, _) = parse_requirements(source).unwrap();
        assert!(r.has_restricted);
        assert!(r.capabilities().is_subset(CapabilitySet::empty()));
        assert!(r.scoped.covers(&ScopedCapability::path(Capability::FsRead, "/tmp/a").unwrap()));
        assert!(audit_source(source).is_ok());
    }
    #[test]
    fn malformed_or_unknown_rejected() {
        for source in ["requires\n", "requires\nfs.read\n", "requires\n    fs.nope\n",
                       "requires\n    fs.read\n    fs.read\n", "requires\n    fs.read, net.connect\n",
                       "requires { fs.read }\n"] {
            assert!(parse_requirements(source).is_err(), "{source}");
        }
    }
}

/// Blank the declaration without moving source offsets. For audit only:
/// this must never be used to bypass enforcement in a compilation path.
pub(crate) fn audit_source(source: &str) -> Result<(Requirements, String), Diagnostic> {
    let tokens = lex(source)?;
    let (requirements, end) = parse_requirement_tokens(&tokens)?;
    let mut bytes = source.as_bytes().to_vec();
    let mut blank = |start: usize, stop: usize| {
        for byte in &mut bytes[start..stop] {
            if *byte != b'\n' && *byte != b'\r' { *byte = b' '; }
        }
    };
    if !requirements.entries.is_empty() {
        let start = tokens.iter().find(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "requires"))
            .expect("parsed declaration").span.start as usize;
        blank(start, tokens[end].span.start as usize);
    }
    // Parse in reviewed mode before stripping security syntax. The original
    // reviewed AST remains available to the edge checker.
    let reviewed = crate::parser::parse_source_module(source)?;
    for allowance in reviewed.import_allowances {
        blank(allowance.span.start as usize, allowance.span.end as usize);
    }
    Ok((requirements, String::from_utf8(bytes).expect("blanked UTF-8 bytes")))
}

/// Parse exactly one policy descriptor using the same grammar as source declarations.
/// Reject layout and comments so a manifest entry cannot smuggle another declaration.
pub fn parse_policy_scope(text: &str) -> Result<ScopedCapability, String> {
    if text.contains('\n') || text.contains('\r') || text.contains('#') {
        return Err("expected one capability descriptor".into());
    }
    let source = format!("requires\n    {text}\n");
    let (requirements, end) = parse_requirements(&source).map_err(|d| d.message)?;
    let tokens = lex(&source).map_err(|d| d.message)?;
    if requirements.entries.len() != 1 || !matches!(tokens.get(end).map(|t| &t.kind), Some(TokenKind::Eof)) {
        return Err("expected exactly one capability descriptor".into());
    }
    let cap = requirements.scoped.iter().next().cloned().ok_or_else(|| "missing descriptor".to_owned())?;
    Ok(cap)
}

/// Parse the declaration separately but preserve its exact source prefix for
/// tools that cannot yet represent it in their AST (including selfhost).
pub fn split_for_formatting(source: &str) -> Result<Option<(&str, &str)>, Diagnostic> {
    let tokens = lex(source)?;
    // The legacy formatter cannot represent inline import grants. Refuse to
    // rewrite these files until it can preserve the reviewed source syntax.
    if tokens.iter().any(|t| matches!(&t.kind, TokenKind::Import)) {
        if let Ok(reviewed) = crate::parser::parse_source_module(source) {
            if let Some(clause) = reviewed.import_allowances.first() {
                return Err(Diagnostic::new(ErrorCode::EParse,
                    "formatting import allow clauses is not supported yet", clause.span));
            }
        }
    }
    let (requirements, end) = parse_requirement_tokens(&tokens)?;
    if requirements.entries.is_empty() { return Ok(None); }
    let stop = tokens[end].span.start as usize;
    Ok(Some(source.split_at(stop)))
}


/// Return the exact explicit grant associated with this source import.
/// Omission is deny-all, not the parent's entire requirements set.
pub(crate) fn import_grant(module: &crate::ast::SourceModule, import: &crate::ast::Import)
    -> Result<ScopedSet, Diagnostic>
{
    let mut grant = ScopedSet::default();
    for clause in module.import_allowances.iter().filter(|a| a.import_span == import.span) {
        for entry in &clause.capabilities {
            let cap = parse_policy_scope(&entry.descriptor)
                .map_err(|message| Diagnostic::new(ErrorCode::EParse, message, entry.span))?;
            if !grant.insert(cap) {
                return Err(Diagnostic::new(ErrorCode::EParse, "duplicate import capability", entry.span));
            }
        }
    }
    Ok(grant)
}
