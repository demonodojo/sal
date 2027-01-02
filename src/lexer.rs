use crate::diag::{Diagnostic, ErrorCode};
use crate::span::Span;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    /// `@name`, an attribute marker; the parser decides where it may appear.
    Attr(String),
    Int(i64),
    Float(f64),
    String(String),
    /// `d"…"` — azúcar de `strdup("…")`; el parser desazucara a `Call`.
    DupString(String),
    /// `f"…"` — cadena con interpolación `#{IDENT}`.
    FString(String),
    /// `r"…"` — patrón regex en `match` (solo válido en `parse_pattern`).
    RegexString(String),
    Fn,
    Let,
    If,
    Elsif,
    Else,
    Match,
    On,
    To,
    Kernel,
    In,
    Return,
    Break,
    True,
    False,
    Import,
    Try,
    While,
    Struct,
    Enum,
    Frame,
    /// Reservada. El parser la rechaza: no está en el arranque.
    Parallel,
    Cpu,
    Gpu,
    Tpu,
    Arrow,    // ->
    Bang,     // !
    Comma,
    Colon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Question,
    Dot,
    Eq,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    Plus,
    Minus,
    Star,
    Slash,
    EqEq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Percent,
    Amp,
    /// `'` of a lifetime `'a`. The name is the following `IDENT`.
    Tick,
    /// `:nombre` or `:"texto"` (subplan 19): the symbol's name, without the colon.
    Symbol(String),
    Pipe,
    Caret,
    Shl,
    Shr,
    AmpAmp,
    PipePipe,
    FatArrow, // =>
    /// `..` of a range; only the header of a `for` takes it (`for i in a..b`).
    DotDot,
    /// `...` of a spread entry in a mapping literal (`{...d, k: v}`); nowhere else.
    Ellipsis,
    /// `|=`: the union of a map with another, in place (`a |= b`).
    PipeEq,
    Newline,
    Indent,
    Dedent,
    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// A `#…` comment of the source, kept apart from the tokens so that `sal fmt`
/// can put it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub line: u32,
    /// Spaces before the `#` in the source.
    pub indent: usize,
    /// The text, including the leading `#`.
    pub text: String,
    /// `true` when code precedes it on the same line (`x = 1  # note`).
    pub trailing: bool,
}

/// Record `source[start..end]` as a comment of `line`; it is trailing when
/// anything but spaces precedes it on its line.
pub(crate) fn push_comment(
    source: &str,
    start: usize,
    end: usize,
    line: u32,
    comments: &mut Vec<Comment>,
) {
    let line_start = source[..start].rfind('\n').map_or(0, |p| p + 1);
    let before = &source[line_start..start];
    comments.push(Comment {
        line,
        indent: before.len(),
        text: source[start..end].trim_end().to_string(),
        trailing: before.chars().any(|c| c != ' '),
    });
}

pub fn lex(source: &str) -> Result<Vec<Token>, Diagnostic> {
    lex_with_comments(source).map(|(tokens, _)| tokens)
}

pub fn lex_with_comments(source: &str) -> Result<(Vec<Token>, Vec<Comment>), Diagnostic> {
    let mut tokens = Vec::new();
    let mut comments: Vec<Comment> = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut col = 1u32;
    let mut indent_stack = vec![0usize];
    let mut group: i32 = 0;
    // (group depth, waiting for the key/value separator). A colon at
    // the end of a literal key is punctuation, even in `{key :value}`.
    let mut dict_groups: Vec<(i32, bool)> = Vec::new();

    while i < bytes.len() {
        // Skip comment
        if bytes[i] == b'#' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            push_comment(source, start, i, line, &mut comments);
            continue;
        }

        if bytes[i] == b'\t' {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "tab is not allowed",
                Span {
                    start: i as u32,
                    end: i as u32 + 1,
                    line,
                    col,
                },
            ));
        }

        if bytes[i] == b'\n' {
            let start = i;
            i += 1;
            line += 1;
            col = 1;
            tokens.push(Token {
                kind: TokenKind::Newline,
                span: Span {
                    start: start as u32,
                    end: start as u32 + 1,
                    line: line - 1,
                    col,
                },
            });
            // Inside `(…)`, `[…]` or `{…}` a newline does not open or close a block.
            if group > 0 {
                continue;
            }
            // Measure indent on the next line that has code. Blank lines and
            // comment-only lines neither open nor close a block (as in the
            // selfhost lexer), and they add no `Newline` of their own.
            let mut j = i;
            loop {
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'#' {
                    let start = j;
                    while j < bytes.len() && bytes[j] != b'\n' {
                        j += 1;
                    }
                    // The line only holds spaces before the `#`: not a trailing one.
                    push_comment(source, start, j, line, &mut comments);
                }
                // A CRLF blank line is a blank line, not a dedent.
                if bytes.get(j..j + 2) == Some(b"\r\n") {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'\n' {
                    j += 1;
                    i = j;
                    line += 1;
                    continue;
                }
                break;
            }
            if j >= bytes.len() {
                // only trailing blank or comment lines remain
                break;
            }
            let indent = j - i;
            if indent > *indent_stack.last().unwrap() {
                indent_stack.push(indent);
                tokens.push(Token {
                    kind: TokenKind::Indent,
                    span: Span {
                        start: i as u32,
                        end: j as u32,
                        line,
                        col: 1,
                    },
                });
            } else {
                while indent_stack.len() > 1 && indent < *indent_stack.last().unwrap() {
                    indent_stack.pop();
                    tokens.push(Token {
                        kind: TokenKind::Dedent,
                        span: Span {
                            start: i as u32,
                            end: i as u32,
                            line,
                            col: 1,
                        },
                    });
                }
                if indent != *indent_stack.last().unwrap() {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        "inconsistent indentation",
                        Span {
                            start: i as u32,
                            end: j as u32,
                            line,
                            col: 1,
                        },
                    ));
                }
            }
            i = j;
            col = (indent + 1) as u32;
            continue;
        }

        if bytes[i].is_ascii_whitespace() {
            i += 1;
            col += 1;
            continue;
        }

        let start = i;
        let start_line = line;
        let start_col = col;

        if bytes[i..].starts_with(b"...") {
            tokens.push(Token {
                kind: TokenKind::Ellipsis,
                span: Span { start: start as u32, end: (start + 3) as u32, line: start_line, col: start_col },
            });
            i += 3;
            col += 3;
            continue;
        }

        // Two-char ops
        if i + 1 < bytes.len() {
            let two = &bytes[i..i + 2];
            let kind = match two {
                b"+=" => Some(TokenKind::PlusEq),
                b"-=" => Some(TokenKind::MinusEq),
                b"*=" => Some(TokenKind::StarEq),
                b"/=" => Some(TokenKind::SlashEq),
                b"%=" => Some(TokenKind::PercentEq),
                b"->" => Some(TokenKind::Arrow),
                b"=>" => Some(TokenKind::FatArrow),
                b"==" => Some(TokenKind::EqEq),
                b"!=" => Some(TokenKind::Ne),
                b"<=" => Some(TokenKind::Le),
                b">=" => Some(TokenKind::Ge),
                b"<<" => Some(TokenKind::Shl),
                b"&&" => Some(TokenKind::AmpAmp),
                b"||" => Some(TokenKind::PipePipe),
                b"|=" => Some(TokenKind::PipeEq),
                b">>" => Some(TokenKind::Shr),
                b".." => Some(TokenKind::DotDot),
                _ => None,
            };
            if let Some(k) = kind {
                tokens.push(Token {
                    kind: k,
                    span: Span {
                        start: start as u32,
                        end: (start + 2) as u32,
                        line: start_line,
                        col: start_col,
                    },
                });
                i += 2;
                col += 2;
                continue;
            }
        }

        let ch = bytes[i];
        // `:nombre` / `:"texto"`: a colon glued to a name or a quote, that follows no name,
        // `)`, `]` or `"` (so `x:Int` stays an annotation). SPEC «Tipos», `Symbol`.
        let dict_separator = ch == b':'
            && dict_groups.last().is_some_and(|(depth, key)| *depth == group && *key)
            && tokens.iter().rev().find(|t| t.kind != TokenKind::Newline)
                .is_some_and(|t| matches!(&t.kind,
                    TokenKind::Ident(_) | TokenKind::String(_) | TokenKind::Symbol(_)
                    | TokenKind::RBracket));
        if dict_separator {
            if let Some((_, key)) = dict_groups.last_mut() {
                *key = false;
            }
        }
        if ch == b':' && !dict_separator {
            let next = bytes.get(i + 1).copied();
            let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
            let glued = next.is_some_and(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'"');
            let after_name = prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b')' | b']' | b'"'));
            if glued && !after_name {
                i += 1;
                col += 1;
                let name = if bytes[i] == b'"' {
                    read_quoted_string(bytes, source, &mut i, &mut col, start, start_line, start_col)?
                } else {
                    let from = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                        col += 1;
                    }
                    source[from..i].to_string()
                };
                tokens.push(Token {
                    kind: TokenKind::Symbol(name),
                    span: Span {
                        start: start as u32,
                        end: i as u32,
                        line: start_line,
                        col: start_col,
                    },
                });
                continue;
            }
        }
        // `.35`: a dot glued to a digit is a `FLOAT` when it does not follow a name, a digit, `)`,
        // `]` or `"` (there it is a member access, as in `x.f` or `1.2.3`). SPEC «Números».
        let dot_num = ch == b'.'
            && bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit())
            && !(i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b')' | b']' | b'"')));
        let single = match ch {
            b'!' => TokenKind::Bang,
            b',' => {
                if let Some((depth, key)) = dict_groups.last_mut() {
                    if *depth == group {
                        *key = true;
                    }
                }
                TokenKind::Comma
            }
            b':' => TokenKind::Colon,
            b'(' => {
                group += 1;
                TokenKind::LParen
            }
            b')' => {
                if group > 0 {
                    group -= 1;
                }
                TokenKind::RParen
            }
            b'[' => {
                group += 1;
                TokenKind::LBracket
            }
            b']' => {
                if group > 0 {
                    group -= 1;
                }
                TokenKind::RBracket
            }
            b'{' => {
                group += 1;
                dict_groups.push((group, true));
                TokenKind::LBrace
            }
            b'}' => {
                if dict_groups.last().is_some_and(|(depth, _)| *depth == group) {
                    dict_groups.pop();
                }
                if group > 0 {
                    group -= 1;
                }
                TokenKind::RBrace
            }
            b'?' => TokenKind::Question,
            b'.' if !dot_num => TokenKind::Dot,
            b'=' => TokenKind::Eq,
            b'+' => TokenKind::Plus,
            b'-' => TokenKind::Minus,
            b'*' => TokenKind::Star,
            b'/' => TokenKind::Slash,
            b'%' => TokenKind::Percent,
            b'&' => TokenKind::Amp,
            b'\'' => TokenKind::Tick,
            b'|' => TokenKind::Pipe,
            b'^' => TokenKind::Caret,
            b'<' => TokenKind::Lt,
            b'>' => TokenKind::Gt,
            b'@' => {
                i += 1;
                col += 1;
                let name_start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                    col += 1;
                }
                if name_start == i {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        "expected attribute name after @",
                        Span {
                            start: start as u32,
                            end: start as u32 + 1,
                            line: start_line,
                            col: start_col,
                        },
                    ));
                }
                TokenKind::Attr(source[name_start..i].to_string())
            }
            b'"' => {
                let s = read_quoted_string(
                    bytes,
                    source,
                    &mut i,
                    &mut col,
                    start,
                    start_line,
                    start_col,
                )?;
                TokenKind::String(s)
            }
            _ if ch.is_ascii_digit() || dot_num => {
                // One `.` at most: a second one is a member access (`1.5.to_str()`, and `1.2.3` is
                // `E_PARSE`), and a `.` followed by another is the `..` of a range (`0..n`).
                let mut seen_dot = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b == b'.' && !seen_dot && bytes.get(i + 1) != Some(&b'.') {
                        seen_dot = true;
                    } else if !b.is_ascii_digit() {
                        break;
                    }
                    i += 1;
                    col += 1;
                }
                let txt = &source[start..i];
                if txt.contains('.') {
                    TokenKind::Float(txt.parse().unwrap_or(0.0))
                } else {
                    // An out-of-range magnitude is never a zero dimension or length.
                    TokenKind::Int(txt.parse::<i64>().map_err(|_| Diagnostic::new(
                        ErrorCode::EParse, "integer literal out of range",
                        Span { start: start as u32, end: i as u32, line: start_line, col: start_col },
                    ))?)
                }
            }
            _ if ch.is_ascii_alphabetic() || ch == b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                    col += 1;
                }
                let txt = &source[start..i];
                if txt == "r" && i < bytes.len() && bytes[i] == b'"' {
                    let s = read_quoted_string(
                        bytes,
                        source,
                        &mut i,
                        &mut col,
                        start,
                        start_line,
                        start_col,
                    )?;
                    tokens.push(Token {
                        kind: TokenKind::RegexString(s),
                        span: Span {
                            start: start as u32,
                            end: i as u32,
                            line: start_line,
                            col: start_col,
                        },
                    });
                    continue;
                }
                if (txt == "d" || txt == "f") && i < bytes.len() && bytes[i] == b'"' {
                    let s = read_quoted_string(
                        bytes,
                        source,
                        &mut i,
                        &mut col,
                        start,
                        start_line,
                        start_col,
                    )?;
                    let kind = if txt == "d" {
                        TokenKind::DupString(s)
                    } else {
                        TokenKind::FString(s)
                    };
                    tokens.push(Token {
                        kind,
                        span: Span {
                            start: start as u32,
                            end: i as u32,
                            line: start_line,
                            col: start_col,
                        },
                    });
                    continue;
                }
                TokenKind::Ident(txt.to_string())
            }
            _ => {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    format!("unexpected character '{ch}'"),
                    Span {
                        start: start as u32,
                        end: start as u32 + 1,
                        line: start_line,
                        col: start_col,
                    },
                ));
            }
        };

        if !matches!(
            single,
            TokenKind::String(_)
                | TokenKind::DupString(_)
                | TokenKind::FString(_)
                | TokenKind::RegexString(_)
                | TokenKind::Int(_)
                | TokenKind::Float(_)
                | TokenKind::Attr(_)
        ) {
            if let TokenKind::Ident(ref name) = single {
                let kw = match name.as_str() {
                    "fn" => TokenKind::Fn,
                    "let" => TokenKind::Let,
                    "if" => TokenKind::If,
                    "elsif" => TokenKind::Elsif,
                    "else" => TokenKind::Else,
                    "match" => TokenKind::Match,
                    "on" => TokenKind::On,
                    "to" => TokenKind::To,
                    "kernel" => TokenKind::Kernel,
                    "in" => TokenKind::In,
                    "return" => TokenKind::Return,
                    "break" => TokenKind::Break,
                    "true" => TokenKind::True,
                    "false" => TokenKind::False,
                    "import" => TokenKind::Import,
                    "try" => TokenKind::Try,
                    "while" => TokenKind::While,
                    "struct" => TokenKind::Struct,
                    "enum" => TokenKind::Enum,
                    "frame" => TokenKind::Frame,
                    "parallel" => TokenKind::Parallel,
                    "cpu" => TokenKind::Cpu,
                    "gpu" => TokenKind::Gpu,
                    "tpu" => TokenKind::Tpu,
                    _ => single,
                };
                tokens.push(Token {
                    kind: kw,
                    span: Span {
                        start: start as u32,
                        end: i as u32,
                        line: start_line,
                        col: start_col,
                    },
                });
                continue;
            }
            tokens.push(Token {
                kind: single,
                span: Span {
                    start: start as u32,
                    end: i as u32,
                    line: start_line,
                    col: start_col,
                },
            });
            if !matches!(
                ch,
                b'"' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_'
            ) {
                i += 1;
                col += 1;
            }
            continue;
        }

        tokens.push(Token {
            kind: single,
            span: Span {
                start: start as u32,
                end: i as u32,
                line: start_line,
                col: start_col,
            },
        });
    }

    while indent_stack.len() > 1 {
        indent_stack.pop();
        tokens.push(Token {
            kind: TokenKind::Dedent,
            span: Span {
                start: source.len() as u32,
                end: source.len() as u32,
                line,
                col,
            },
        });
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span {
            start: source.len() as u32,
            end: source.len() as u32,
            line,
            col,
        },
    });
    Ok((tokens, comments))
}

fn read_quoted_string(
    bytes: &[u8],
    source: &str,
    i: &mut usize,
    col: &mut u32,
    err_start: usize,
    start_line: u32,
    start_col: u32,
) -> Result<String, Diagnostic> {
    *i += 1;
    *col += 1;
    let str_start = *i;
    while *i < bytes.len() && bytes[*i] != b'"' {
        if bytes[*i] == b'\\' && *i + 1 < bytes.len() {
            *i += 2;
            *col += 2;
        } else {
            if bytes[*i] == b'\n' {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "unclosed string",
                    Span {
                        start: err_start as u32,
                        end: *i as u32,
                        line: start_line,
                        col: start_col,
                    },
                ));
            }
            *i += 1;
            *col += 1;
        }
    }
    if *i >= bytes.len() {
        return Err(Diagnostic::new(
            ErrorCode::EParse,
            "unclosed string",
            Span {
                start: err_start as u32,
                end: *i as u32,
                line: start_line,
                col: start_col,
            },
        ));
    }
    let s = source[str_start..*i].to_string();
    let s = unescape_string(&s);
    *i += 1;
    *col += 1;
    Ok(s)
}

fn unescape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('0') => out.push('\0'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod dict_lexer_tests {
    use super::*;

    fn kinds(source: &str) -> Vec<TokenKind> {
        lex(source).unwrap().into_iter()
            .map(|t| t.kind)
            .filter(|t| !matches!(t, TokenKind::Eof | TokenKind::Newline))
            .collect()
    }

    #[test]
    fn crlf_blank_lines_do_not_change_layout() {
        let lf = "fn main() -> Int\n    if true\n        x = 12\n  \n        # comment\n        x\n    else\n        0\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(kinds(lf), kinds(&crlf));
        assert!(crate::parser::parse(&crlf).is_ok());
    }

    #[test]
    fn dictionary_keys_and_separator_are_distinct() {
        use TokenKind::*;
        assert_eq!(kinds(r#"{port :value, :ok :status, :"some name": :ok, [1]: "one"}"#),
            vec![LBrace, Ident("port".into()), Colon, Ident("value".into()), Comma,
                 Symbol("ok".into()), Colon, Ident("status".into()), Comma,
                 Symbol("some name".into()), Colon, Symbol("ok".into()), Comma,
                 LBracket, Int(1), RBracket, Colon, String("one".into()), RBrace]);
    }

    #[test]
    fn dictionary_braces_group_multiline_and_nested_entries() {
        use TokenKind::*;
        assert_eq!(kinds("{\n    outer: {inner :value},\n    state: :ok,\n}"),
            vec![LBrace, Ident("outer".into()), Colon, LBrace, Ident("inner".into()),
                 Colon, Ident("value".into()), RBrace, Comma, Ident("state".into()),
                 Colon, Symbol("ok".into()), Comma, RBrace]);
    }

    #[test]
    fn dictionary_computed_keys_and_symbol_values() {
        use TokenKind::*;
        assert_eq!(kinds("{[key(:ok)] :value, name::ok}"),
            vec![LBrace, LBracket, Ident("key".into()), LParen, Symbol("ok".into()),
                 RParen, RBracket, Colon, Ident("value".into()), Comma,
                 Ident("name".into()), Colon, Symbol("ok".into()), RBrace]);
    }

    #[test]
    fn existing_symbol_and_annotation_lexing_is_unchanged() {
        use TokenKind::*;
        assert_eq!(kinds("x:Int = :ok"), vec![Ident("x".into()), Colon,
            Ident("Int".into()), Eq, Symbol("ok".into())]);
    }
}

#[cfg(test)]
mod integer_literal_range_tests {
    use super::*;
    #[test]
    fn decimal_integer_magnitude_does_not_wrap_or_become_zero() {
        let tokens = lex("9223372036854775807").unwrap();
        assert!(tokens.iter().any(|t| matches!(t.kind, TokenKind::Int(i64::MAX))));
        for text in ["9223372036854775808", "18446744073709551616", "999999999999999999999999999999999999"] {
            let diagnostic = lex(text).unwrap_err();
            assert_eq!(diagnostic.code, ErrorCode::EParse);
            assert!(diagnostic.message.contains("integer literal out of range"));
        }
    }
}
