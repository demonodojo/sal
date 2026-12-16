//! Preliminary declaration parser. Not wired into code generation: until
//! module provenance and operation checking are implemented, accepting these
//! declarations in the main parser would misleadingly imply enforcement.
use crate::capabilities::{Capability, CapabilitySet};
use crate::diag::{Diagnostic, ErrorCode};
use crate::lexer::{lex, TokenKind};
use crate::span::Span;

#[derive(Debug, Clone, Default)]
pub struct Requirements {
    pub entries: Vec<(Capability, Span)>,
}

impl Requirements {
    pub fn capabilities(&self) -> CapabilitySet {
        self.entries.iter().map(|(cap, _)| *cap).collect()
    }
}

/// Parse the optional leading declaration using the real SAL lexer.
/// Returns the token index at which the remainder of the module begins.
pub fn parse_requirements(source: &str) -> Result<(Requirements, usize), Diagnostic> {
    let tokens = lex(source)?;
    parse_requirement_tokens(&tokens)
}

fn parse_requirement_tokens(tokens: &[crate::lexer::Token]) -> Result<(Requirements, usize), Diagnostic> {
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
        if !seen.insert(cap) {
            return Err(error(start, "duplicate capability"));
        }
        if !matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Newline | TokenKind::Dedent)) {
            return Err(error(i, "expected one capability per line"));
        }
        result.entries.push((cap, tokens[start].span));
    }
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
    if requirements.entries.is_empty() {
        return Ok((requirements, source.to_owned()));
    }
    let start = tokens.iter().find(|t| matches!(&t.kind, TokenKind::Ident(s) if s == "requires"))
        .expect("parsed declaration").span.start as usize;
    let stop = tokens[end].span.start as usize;
    let mut bytes = source.as_bytes().to_vec();
    for byte in &mut bytes[start..stop] {
        if *byte != b'\n' && *byte != b'\r' {
            *byte = b' ';
        }
    }
    Ok((requirements, String::from_utf8(bytes).expect("blanked UTF-8 bytes")))
}
