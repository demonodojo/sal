use crate::ast::*;
use crate::diag::{Diagnostic, ErrorCode};
use crate::lexer::{Token, TokenKind};
use crate::span::Span;

/// Internal AST marker: the spelling cannot be written as a SAL identifier.
/// Keep ordinary Expr::Call traversal until contextual builder lowering runs.
pub(crate) const MAPPING_LITERAL: &str = "$mapping_literal";
/// Ordered sequence entries; semantic lowering chooses the concrete container.
pub(crate) const SEQUENCE_LITERAL: &str = "$sequence_literal";
/// `{key: value for x in it if c …}`: args are the key, the value and a block holding the
/// clauses as nested `for` / `if` with an empty innermost body (`comprehensions::expand`).
pub(crate) const MAPPING_COMPREHENSION: &str = "$mapping_comprehension";
pub(crate) const MAPPING_INDEX: &str = "$mapping_index";
pub(crate) const MAPPING_IN: &str = "$mapping_in";
pub(crate) const MAPPING_NOT_IN: &str = "$mapping_not_in";
pub(crate) const MAPPING_DELETE: &str = "$mapping_delete";
/// The key of a spread entry `...value` in a mapping literal: `$mapping_spread()` at the `...`,
/// paired with the spread map as its value (SPEC «Diccionarios», expansión).
pub(crate) const MAPPING_SPREAD: &str = "$mapping_spread";
/// `target |= value` (SPEC «Diccionarios», unión): `$mapping_union_assign(target, value)`.
pub(crate) const MAPPING_UNION_ASSIGN: &str = "$mapping_union_assign";
pub(crate) fn compound_op(name: &str) -> Option<(BinOp, &'static str)> {
    Some(match name {
        "$mapping_add_assign" => (BinOp::Add, "+="),
        "$mapping_sub_assign" => (BinOp::Sub, "-="),
        "$mapping_mul_assign" => (BinOp::Mul, "*="),
        "$mapping_div_assign" => (BinOp::Div, "/="),
        "$mapping_mod_assign" => (BinOp::Mod, "%="),
        _ => return None,
    })
}

pub fn parse(source: &str) -> Result<Program, Diagnostic> {
    parse_with_generic_bounds(source)
}

/// Parse a fixed-array type in isolation. This frontend API is intentionally
/// not used by executable type parsing until the native type is integrated.
/// It shares lexing and element type parsing with the ordinary parser.
pub fn parse_fixed_array_type(source: &str) -> Result<FixedArrayType, Diagnostic> {
    let template = parse_fixed_array_template(source, &[])?;
    crate::specialize::instantiate_fixed_array(&template, &Default::default(), &Default::default())
}

/// Parse a length parameter only when the caller provides its declaration.
pub fn parse_fixed_array_template(source: &str, const_params: &[String]) -> Result<FixedArrayTemplate, Diagnostic> {
    let tokens = crate::lexer::lex(source)?;
    let mut p = Parser { tokens, pos: 0, group: 0, deprecated: None, array_const_params: Some(const_params.to_vec()) };
    p.skip_layout();
    let start = p.peek().span;
    if !matches!(&p.peek().kind, TokenKind::Ident(name) if name == "Array") {
        return Err(Diagnostic::new(ErrorCode::EParse, "expected Array type", start));
    }
    p.bump();
    let array = p.parse_array_after_name(start)?;
    p.skip_layout();
    p.expect(TokenKind::Eof, "unexpected text after Array type")?;
    Ok(array)
}

/// Shared parser entry point used by compilation and tooling; semantic
/// validation of protocol bounds runs after module qualification.
pub fn parse_with_generic_bounds(source: &str) -> Result<Program, Diagnostic> {
    parse_program_syntax(source, None)
}

/// Tooling-only entry point; no executable ABI or source-level const declarations.
pub fn parse_with_array_types(source: &str, const_params: &[String]) -> Result<Program, Diagnostic> {
    parse_program_syntax(source, Some(const_params.to_vec()))
}

fn parse_program_syntax(source: &str, array_const_params: Option<Vec<String>>) -> Result<Program, Diagnostic> {
    let tokens = crate::lexer::lex(source)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        group: 0,
        deprecated: None,
        array_const_params,
    };
    let mut items = Vec::new();
    p.skip_layout();
    while !p.at(TokenKind::Eof) {
        items.push(p.parse_item()?);
        p.skip_layout();
    }
    Ok(Program {
        schema_version: AST_SCHEMA_VERSION,
        items,
        type_defs: Vec::new(),
    })
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Depth of expression groups. Inside them, newlines are not statement breaks.
    group: i32,
    /// The message of an `@deprecated("…")` read by `parse_attrs`, taken by the item it precedes.
    deprecated: Option<String>,
    array_const_params: Option<Vec<String>>,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn bump(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        self.pos += 1;
        t
    }

    fn at(&self, k: TokenKind) -> bool {
        token_eq(&self.peek().kind, &k)
    }

    fn at_ident(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Ident(_))
    }

    fn expect(&mut self, k: TokenKind, msg: &str) -> Result<Token, Diagnostic> {
        if self.at(k) {
            Ok(self.bump())
        } else {
            Err(Diagnostic::new(
                ErrorCode::EParse,
                msg,
                self.peek().span,
            ))
        }
    }

    fn skip_layout(&mut self) {
        while matches!(
            self.peek().kind,
            TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent
        ) {
            self.bump();
        }
    }

    /// Leading `@name` markers (and `(arg)` for `@layout`), each with its span.
    fn parse_attrs(&mut self) -> Result<Vec<(String, Span)>, Diagnostic> {
        let mut attrs = Vec::new();
        while let TokenKind::Attr(name) = self.peek().kind.clone() {
            let sp = self.bump().span;
            match name.as_str() {
                "layout" => {
                    self.expect(TokenKind::LParen, "expected (c) after @layout")?;
                    let arg = self.parse_ident()?;
                    if arg != "c" {
                        return Err(Diagnostic::new(
                            ErrorCode::EParse,
                            "only @layout(c) is supported",
                            sp,
                        ));
                    }
                    self.expect(TokenKind::RParen, "expected ) after @layout(c")?;
                }
                "frozen" | "stack" | "no_heap" | "arena" => {}
                "deprecated" => {
                    self.expect(TokenKind::LParen, "expected (\"message\") after @deprecated")?;
                    let TokenKind::String(msg) = self.peek().kind.clone() else {
                        return Err(Diagnostic::new(
                            ErrorCode::EParse,
                            "@deprecated takes a string message",
                            sp,
                        ));
                    };
                    self.bump();
                    self.expect(TokenKind::RParen, "expected ) after @deprecated message")?;
                    self.deprecated = Some(msg);
                }
                _ => {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        format!("unknown attribute @{name}"),
                        sp,
                    ))
                }
            }
            attrs.push((name, sp));
            self.skip_newlines();
        }
        Ok(attrs)
    }

    fn reject_attrs(attrs: &[(String, Span)], allowed: &[&str]) -> Result<(), Diagnostic> {
        match attrs.iter().find(|(n, _)| !allowed.contains(&n.as_str())) {
            Some((n, sp)) => Err(Diagnostic::new(
                ErrorCode::EParse,
                format!("@{n} is not allowed here"),
                *sp,
            )),
            None => Ok(()),
        }
    }

    fn parse_item(&mut self) -> Result<Item, Diagnostic> {
        if matches!(self.peek().kind, TokenKind::Attr(_)) {
            let attrs = self.parse_attrs()?;
            let deprecated = self.deprecated.take();
            return match self.parse_item()? {
                Item::Fn(f) if f.is_extern() => Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "an `extern fn` takes no attributes",
                    attrs[0].1,
                )),
                Item::Fn(mut f) => {
                    Self::reject_attrs(&attrs, &["no_heap", "deprecated", "arena"])?;
                    f.no_heap = attrs.iter().any(|(n, _)| n == "no_heap");
                    f.arena = attrs.iter().any(|(n, _)| n == "arena");
                    f.deprecated = deprecated;
                    Ok(Item::Fn(f))
                }
                Item::Struct(mut st) => {
                    Self::reject_attrs(&attrs, &["layout", "deprecated"])?;
                    st.layout_c = attrs.iter().any(|(n, _)| n == "layout");
                    st.deprecated = deprecated;
                    Ok(Item::Struct(st))
                }
                Item::Enum(mut en) => {
                    Self::reject_attrs(&attrs, &["deprecated"])?;
                    en.deprecated = deprecated;
                    Ok(Item::Enum(en))
                }
                Item::Const(mut c) => {
                    Self::reject_attrs(&attrs, &["deprecated"])?;
                    c.deprecated = deprecated;
                    Ok(Item::Const(c))
                }
                _ => Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "attributes apply to fn, struct or let only",
                    attrs[0].1,
                )),
            };
        }
        if self.at(TokenKind::Parallel) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "`parallel` is a line of a block, not an item",
                self.peek().span,
            ));
        }
        if self.at(TokenKind::Import) {
            let sp = self.bump().span;
            let path = self.parse_import_path()?;
            let alias = if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "as") {
                self.bump();
                Some(self.parse_ident()?)
            } else {
                None
            };
            Ok(Item::Import(Import {
                path,
                alias,
                span: sp,
            }))
        } else if self.at(TokenKind::Struct) {
            Ok(Item::Struct(self.parse_struct()?))
        } else if self.at(TokenKind::Enum) {
            Ok(Item::Enum(self.parse_enum()?))
        } else if self.at(TokenKind::Frame) {
            Ok(Item::Frame(self.parse_frame()?))
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "protocol")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
        {
            Ok(Item::Protocol(self.parse_protocol()?))
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "impl")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
        {
            let span = self.bump().span;
            let target = self.parse_type()?;
            let protocols = self.parse_protocol_claims()?;
            self.expect(TokenKind::Newline, "expected newline after impl")?;
            Ok(Item::Impl(ImplDef { target, protocols, span }))
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "method")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
        {
            self.bump();
            self.parse_method_after_kw().map(Item::Fn)
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "static")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
            && matches!(self.tokens.get(self.pos + 2).map(|t| &t.kind), Some(TokenKind::Dot))
        {
            self.bump();
            self.parse_static_after_kw().map(Item::Fn)
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "init")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Ident(_)))
            && matches!(self.tokens.get(self.pos + 2).map(|t| &t.kind), Some(TokenKind::LParen))
        {
            self.bump();
            self.parse_init_after_kw().map(Item::Fn)
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "extern")
            && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(TokenKind::Fn))
        {
            self.bump();
            self.bump();
            self.parse_extern_fn().map(Item::Fn)
        } else if self.looks_like_const() {
            Ok(Item::Const(self.parse_const_def()?))
        } else {
            self.expect(TokenKind::Fn, "expected fn, method, static, init, import, struct, enum or frame")?;
            self.parse_fn_after_kw().map(Item::Fn)
        }
    }

    /// `IDENT` at item position followed by `=` or `:`.
    fn looks_like_const(&self) -> bool {
        if !matches!(self.peek().kind, TokenKind::Ident(_)) {
            return false;
        }
        matches!(
            self.tokens.get(self.pos + 1).map(|t| &t.kind),
            Some(TokenKind::Eq | TokenKind::Colon)
        )
    }

    fn parse_const_def(&mut self) -> Result<ConstDef, Diagnostic> {
        let tok = self.bump();
        let TokenKind::Ident(name) = tok.kind.clone() else {
            return Err(Diagnostic::new(ErrorCode::EParse, "expected a constant name", tok.span));
        };
        if !crate::consteval::is_const_name(&name) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "a module constant's name is uppercase",
                tok.span,
            ));
        }
        let ty = if self.at(TokenKind::Colon) {
            self.bump();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(TokenKind::Eq, "expected =")?;
        let value = self.parse_expr()?;
        Ok(ConstDef {
            name,
            ty,
            value,
            deprecated: self.deprecated.take(),
            span: tok.span,
        })
    }

    fn parse_method_after_kw(&mut self) -> Result<FnDef, Diagnostic> {
        let receiver = self.parse_ident()?;
        self.expect(TokenKind::Dot, "expected . after the method receiver type")?;
        let mut f = self.parse_fn_after_kw_as(true, None)?;
        Self::no_type_params(&f, "a method")?;
        f.receiver = Some(receiver);
        Ok(f)
    }

    /// `static T.name(params) -> R`: a function in the namespace of `T`.
    fn parse_static_after_kw(&mut self) -> Result<FnDef, Diagnostic> {
        let receiver = self.parse_ident()?;
        self.expect(TokenKind::Dot, "expected . after the static receiver type")?;
        let mut f = self.parse_fn_after_kw_as(false, None)?;
        Self::no_type_params(&f, "a static method")?;
        f.receiver = Some(receiver);
        f.method_kind = MethodKind::Static;
        Ok(f)
    }

    /// `init T(params)`: the constructor `T.new(params)`; it returns a `T`.
    fn parse_init_after_kw(&mut self) -> Result<FnDef, Diagnostic> {
        let receiver = self.parse_ident()?;
        let mut f = self.parse_fn_after_kw_as(false, Some(&receiver))?;
        f.receiver = Some(receiver);
        f.method_kind = MethodKind::Init;
        Ok(f)
    }

    fn no_type_params(f: &FnDef, what: &str) -> Result<(), Diagnostic> {
        if f.type_params.is_empty() {
            Ok(())
        } else {
            Err(Diagnostic::new(
                ErrorCode::EParse,
                format!("{what} has no type parameters"),
                f.span,
            ))
        }
    }

    fn parse_impl_clause(&mut self) -> Result<Vec<ProtocolClaim>, Diagnostic> {
        if !matches!(&self.peek().kind, TokenKind::Ident(n) if n == "impl") {
            return Ok(Vec::new());
        }
        self.bump();
        self.parse_protocol_claims()
    }

    // Keep a qualified claim in source form until module linking resolves it.
    fn parse_protocol_name(&mut self, sp: Span) -> Result<(String, Vec<Type>), Diagnostic> {
        match self.parse_type()? {
            Type::Named { name, args, .. } => Ok((name, args)),
            Type::Qualified { qual, name, args, .. } => Ok((format!("{qual}.{name}"), args)),
            _ => Err(Diagnostic::new(ErrorCode::EParse, "expected protocol name", sp)),
        }
    }

    fn parse_protocol_claims(&mut self) -> Result<Vec<ProtocolClaim>, Diagnostic> {
        let mut list = Vec::new();
        loop {
            let sp = self.peek().span;
            let (name, args) = self.parse_protocol_name(sp)?;
            list.push(ProtocolClaim { name, args, span: sp });
            if self.at(TokenKind::Comma) {
                self.bump();
            } else {
                break;
            }
        }
        Ok(list)
    }

    fn parse_protocol(&mut self) -> Result<ProtocolDef, Diagnostic> {
        let sp = self.peek().span;
        let _ = self.bump();
        let name = self.parse_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::Newline, "expected newline after protocol header")?;
        self.expect(TokenKind::Indent, "expected indented protocol methods")?;
        let mut methods = Vec::new();
        while !self.at(TokenKind::Dedent) && !self.at(TokenKind::Eof) {
            methods.push(self.parse_protocol_method_sig()?);
            self.skip_newlines();
        }
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(ProtocolDef {
            name,
            type_params,
            methods,
            span: sp,
        })
    }

    fn parse_protocol_method_sig(&mut self) -> Result<ProtocolMethod, Diagnostic> {
        let sp = self.peek().span;
        let is_static = matches!(&self.peek().kind, TokenKind::Ident(n) if n == "static");
        if !is_static && !matches!(&self.peek().kind, TokenKind::Ident(n) if n == "method") {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected `method` or `static` signature in protocol",
                sp,
            ));
        }
        self.bump();
        let name = self.parse_ident()?;
        if is_static && self.at(TokenKind::LBracket) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "a protocol `static` takes no type parameters",
                self.peek().span,
            ));
        }
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::LParen, "expected ( after protocol method name")?;
        self.skip_soft_layout();
        let mut params = Vec::new();
        let (self_mode, self_ref) = if is_static {
            (ParamMode::Inferred, 0)
        } else {
            self.parse_method_receiver()?
        };
        if !self.at(TokenKind::RParen) {
            loop {
                params.push(self.parse_param()?);
                self.skip_soft_layout();
                if self.at(TokenKind::Comma) {
                    self.bump();
                    self.skip_soft_layout();
                } else {
                    break;
                }
            }
        }
        self.skip_soft_layout();
        self.expect(TokenKind::RParen, "expected ) after protocol method params")?;
        self.expect(TokenKind::Arrow, "expected -> after protocol method params")?;
        let ret = self.parse_type()?;
        let effects = self.parse_effects()?;
        self.expect(TokenKind::Newline, "expected newline after protocol method signature")?;
        let body = if self.at(TokenKind::Indent) {
            self.bump();
            let block = self.parse_block_inner()?;
            if self.at(TokenKind::Dedent) {
                self.bump();
            }
            self.skip_newlines();
            Some(block)
        } else {
            None
        };
        Ok(ProtocolMethod {
            name,
            type_params,
            params,
            ret,
            effects,
            self_mode,
            self_ref,
            body,
            is_static,
            span: sp,
        })
    }

    /// Instance and protocol methods share exactly the same receiver grammar.
    /// No receiver token means a shared borrow; it does not consume any parameters.
    fn parse_method_receiver(&mut self) -> Result<(ParamMode, u8), Diagnostic> {
        let (mode, kind) = if self.at(TokenKind::Amp) {
            self.bump();
            self.skip_soft_layout();
            let mutable = self.eat_mut_ident();
            self.skip_soft_layout();
            if !matches!(&self.peek().kind, TokenKind::Ident(n) if n == "self") {
                return Err(Diagnostic::new(ErrorCode::EParse, "expected `self` after `&`", self.peek().span));
            }
            self.bump();
            (ParamMode::Borrow, if mutable { 2 } else { 1 })
        } else if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "self") {
            self.bump();
            (ParamMode::Inferred, 0)
        } else {
            return Ok((ParamMode::Borrow, 1));
        };
        self.skip_soft_layout();
        if self.at(TokenKind::Comma) {
            self.bump();
            self.skip_soft_layout();
        } else if !self.at(TokenKind::RParen) {
            return Err(Diagnostic::new(ErrorCode::EParse, "expected `,` or `)` after method receiver", self.peek().span));
        }
        Ok((mode, kind))
    }

    fn eat_mut_ident(&mut self) -> bool {
        if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "mut") {
            self.bump();
            true
        } else {
            false
        }
    }

    fn parse_lifetime_name(&mut self) -> Result<String, Diagnostic> {
        self.expect(TokenKind::Tick, "expected '")?;
        self.parse_ident()
    }

    fn parse_type_params(&mut self) -> Result<Vec<String>, Diagnostic> {
        let (params, bounds) = self.parse_type_parameter_declaration()?;
        // Never discard a parsed constraint: until declaration storage and
        // semantic checking are wired up, fail closed at this boundary.
        if let Some(bound) = bounds.first() {
            return Err(Diagnostic::new(ErrorCode::EParse,
                "generic protocol constraints are not yet enabled", bound.span));
        }
        Ok(params)
    }

    fn parse_type_parameter_declaration(&mut self) -> Result<(Vec<String>, Vec<GenericBound>), Diagnostic> {
        if !self.at(TokenKind::LBracket) {
            return Ok((Vec::new(), Vec::new()));
        }
        self.bump();
        self.enter_group();
        let mut params = Vec::new();
        let mut bounds = Vec::new();
        self.skip_group_newlines();
        while !self.at(TokenKind::RBracket) {
            let span = self.peek().span;
            let name = if self.at(TokenKind::Tick) {
                format!("'{}", self.parse_lifetime_name()?)
            } else {
                self.parse_ident()?
            };
            self.skip_group_newlines();
            if self.at(TokenKind::Colon) {
                if name.starts_with('\'') {
                    return Err(Diagnostic::new(ErrorCode::EParse,
                        "protocol bounds cannot constrain lifetimes", span));
                }
                self.bump();
                self.skip_group_newlines();
                let mut protocols = Vec::new();
                loop {
                    let sp = self.peek().span;
                    let (name, args) = self.parse_protocol_name(sp)?;
                    if protocols.iter().any(|p: &ProtocolClaim| p.name == name) {
                        return Err(Diagnostic::new(ErrorCode::EParse, "duplicate protocol bound", sp));
                    }
                    protocols.push(ProtocolClaim { name, args, span: sp });
                    self.skip_group_newlines();
                    if !self.at(TokenKind::Plus) { break; }
                    self.bump();
                    self.skip_group_newlines();
                }
                bounds.push(GenericBound { parameter: name.clone(), protocols, span });
            }
            params.push(name);
            self.skip_group_newlines();
            if self.at(TokenKind::Comma) {
                self.bump();
                self.skip_group_newlines();
            } else {
                break;
            }
        }
        self.skip_group_newlines();
        self.expect(TokenKind::RBracket, "expected ] after type parameters")?;
        self.leave_group();
        if !bounds.is_empty() {
            for (i, name) in params.iter().enumerate() {
                if params[..i].contains(name) {
                    return Err(Diagnostic::new(ErrorCode::EParse, "duplicate generic parameter", bounds[0].span));
                }
            }
        }
        Ok((params, bounds))
    }

    fn parse_column_elem(&mut self) -> Result<ColumnElem, Diagnostic> {
        let sp = self.peek().span;
        let name = self.parse_ident()?;
        match name.as_str() {
            "F32" => Ok(ColumnElem::F32),
            "F16" => Ok(ColumnElem::F16),
            "BF16" => Ok(ColumnElem::BF16),
            "I8" => Ok(ColumnElem::I8),
            "String" => Ok(ColumnElem::String),
            _ => Err(Diagnostic::new(
                ErrorCode::EParse,
                format!("expected column type F32, F16, BF16, I8 or String, found `{name}`"),
                sp,
            )),
        }
    }

    fn parse_frame(&mut self) -> Result<FrameDef, Diagnostic> {
        let sp = self.expect(TokenKind::Frame, "expected frame")?.span;
        let name = self.parse_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::Newline, "expected newline after frame header")?;
        self.expect(TokenKind::Indent, "expected indented frame columns")?;
        let mut columns = Vec::new();
        while !self.at(TokenKind::Dedent) && !self.at(TokenKind::Eof) {
            let csp = self.peek().span;
            let cname = self.parse_ident()?;
            self.expect(TokenKind::Colon, "expected : in frame column")?;
            let elem = self.parse_column_elem()?;
            columns.push(FrameColumn {
                name: cname,
                elem,
                span: csp,
            });
            self.skip_newlines();
        }
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(FrameDef {
            name,
            type_params,
            columns,
            span: sp,
        })
    }

    fn parse_struct(&mut self) -> Result<StructDef, Diagnostic> {
        let sp = self.expect(TokenKind::Struct, "expected struct")?.span;
        let name = self.parse_ident()?;
        if name == "any" {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "struct name `any` is reserved",
                sp,
            ));
        }
        let (declared_params, generic_bounds) = self.parse_type_parameter_declaration()?;
        let (lifetimes, type_params): (Vec<String>, Vec<String>) =
            declared_params.into_iter().partition(|p| p.starts_with('\''));
        let protocols = self.parse_impl_clause()?;
        // Generic structs can claim parameterized instance protocols.
        // Semantic validation checks the supported contract and method signatures.
        if !type_params.is_empty() && protocols.iter().any(|p| p.name == "Drop") {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "generic struct cannot implement Drop",
                protocols.iter().find(|p| p.name == "Drop").unwrap().span,
            ));
        }
        self.expect(TokenKind::Newline, "expected newline after struct header")?;
        self.expect(TokenKind::Indent, "expected indented struct fields")?;
        let mut fields = Vec::new();
        while !self.at(TokenKind::Dedent) && !self.at(TokenKind::Eof) {
            let fsp = self.peek().span;
            let fname = self.parse_ident()?;
            self.expect(TokenKind::Colon, "expected : in struct field")?;
            let ty = self.parse_type()?;
            fields.push(StructField {
                name: fname,
                ty,
                span: fsp,
            });
            self.skip_newlines();
        }
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(StructDef {
            deprecated: None,
            name,
            lifetimes,
            type_params,
            generic_bounds,
            protocols,
            fields,
            layout_c: false,
            span: sp,
        })
    }

    fn parse_enum(&mut self) -> Result<EnumDef, Diagnostic> {
        let sp = self.expect(TokenKind::Enum, "expected enum")?.span;
        let name = self.parse_ident()?;
        let type_params = self.parse_type_params()?;
        let protocols = self.parse_impl_clause()?;
        if !type_params.is_empty() && !protocols.is_empty() {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "generic enum cannot declare protocol impl",
                protocols[0].span,
            ));
        }
        self.expect(TokenKind::Newline, "expected newline after enum header")?;
        self.expect(TokenKind::Indent, "expected indented enum variants")?;
        let mut variants = Vec::new();
        while !self.at(TokenKind::Dedent) && !self.at(TokenKind::Eof) {
            let vsp = self.peek().span;
            let vname = self.parse_ident()?;
            let mut fields = Vec::new();
            if self.at(TokenKind::LParen) {
                self.bump();
                self.enter_group();
                self.skip_group_newlines();
                if !self.at(TokenKind::RParen) {
                    loop {
                        fields.push(self.parse_type()?);
                        self.skip_group_newlines();
                        if self.at(TokenKind::Comma) {
                            self.bump();
                            self.skip_group_newlines();
                        } else {
                            break;
                        }
                    }
                }
                self.skip_group_newlines();
                self.expect(TokenKind::RParen, "expected ) after variant fields")?;
                self.leave_group();
            }
            variants.push(EnumVariant {
                name: vname,
                fields,
                span: vsp,
            });
            self.skip_newlines();
        }
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(EnumDef {
            deprecated: None,
            name,
            type_params,
            protocols,
            variants,
            span: sp,
        })
    }

    fn parse_fn_after_kw(&mut self) -> Result<FnDef, Diagnostic> {
        self.parse_fn_after_kw_as(false, None)
    }

    /// With `method`, an omitted receiver is `&self`; explicit `self` moves
    /// and explicit `&mut self` borrows exclusively.
    /// With `init`, the name is `new`, there is no `->` and the result is `init`.
    fn parse_fn_after_kw_as(&mut self, method: bool, init: Option<&str>) -> Result<FnDef, Diagnostic> {
        let (name, type_params, generic_bounds) = match init {
            Some(_) => ("new".to_string(), Vec::new(), Vec::new()),
            None => {
                let name = self.parse_ident()?;
                let (params, bounds) = self.parse_type_parameter_declaration()?;
                (name, params, bounds)
            }
        };
        self.expect(TokenKind::LParen, "expected (")?;
        self.skip_soft_layout();
        let mut params = Vec::new();
        let (self_mode, self_ref) = if method {
            self.parse_method_receiver()?
        } else {
            (ParamMode::Inferred, 0)
        };
        if !self.at(TokenKind::RParen) {
            loop {
                params.push(self.parse_param()?);
                self.skip_soft_layout();
                if self.at(TokenKind::Comma) {
                    self.bump();
                    self.skip_soft_layout();
                } else {
                    break;
                }
            }
        }
        self.skip_soft_layout();
        self.expect(TokenKind::RParen, "expected )")?;
        let ret = match init {
            Some(t) => Type::Named { name: t.to_string(), args: vec![], span: self.peek().span },
            None => {
                self.expect(TokenKind::Arrow, "expected ->")?;
                self.parse_type()?
            }
        };
        let effects = self.parse_effects()?;
        self.expect(TokenKind::Newline, "expected newline before body")?;
        self.expect(TokenKind::Indent, "expected indented body")?;
        let body = self.parse_block_inner()?;
        self.skip_newlines();
        while self.at(TokenKind::Dedent) {
            self.bump();
        }
        let span = body.span;
        Ok(FnDef {
            deprecated: None, extern_sym: None,
            name,
            receiver: None,
            self_mode,
            self_ref,
            method_kind: MethodKind::Method,
            type_params,
            generic_bounds,
            params,
            ret,
            effects,
            body,
            no_heap: false,
            arena: false,
            span,
        })
    }

    /// `extern fn IDENT "(" param_list ")" "->" type effect_clause NEWLINE` (SPEC «Enlace con
    /// Rust»): a signature with no body and no type parameters.
    fn parse_extern_fn(&mut self) -> Result<FnDef, Diagnostic> {
        let span = self.peek().span;
        let name = self.parse_ident()?;
        if self.at(TokenKind::LBracket) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "an `extern fn` has no type parameters",
                self.peek().span,
            ));
        }
        self.expect(TokenKind::LParen, "expected (")?;
        self.skip_soft_layout();
        let mut params = Vec::new();
        if !self.at(TokenKind::RParen) {
            loop {
                params.push(self.parse_param()?);
                self.skip_soft_layout();
                if self.at(TokenKind::Comma) {
                    self.bump();
                    self.skip_soft_layout();
                } else {
                    break;
                }
            }
        }
        self.skip_soft_layout();
        self.expect(TokenKind::RParen, "expected )")?;
        self.expect(TokenKind::Arrow, "expected ->")?;
        let ret = self.parse_type()?;
        let effects = self.parse_effects()?;
        if self.at(TokenKind::Newline) {
            self.bump();
        } else if !self.at(TokenKind::Eof) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "an `extern fn` has no body: expected newline after its signature",
                self.peek().span,
            ));
        }
        if self.at(TokenKind::Indent) {
            return Err(Diagnostic::new(
                ErrorCode::EParse,
                "an `extern fn` has no body",
                self.peek().span,
            ));
        }
        Ok(FnDef {
            deprecated: None,
            extern_sym: Some(name.clone()),
            name,
            receiver: None,
            self_mode: ParamMode::Inferred,
            self_ref: 0,
            method_kind: MethodKind::Method,
            type_params: Vec::new(),
            generic_bounds: Vec::new(),
            params,
            ret,
            effects,
            body: Block { stmts: Vec::new(), tail: None, span },
            no_heap: false,
            arena: false,
            span,
        })
    }

    fn parse_param(&mut self) -> Result<Param, Diagnostic> {
        let span = self.peek().span;
        let name = self.parse_ident()?;
        self.expect(TokenKind::Colon, "expected : in parameter")?;
        let ty = self.parse_type()?;
        self.skip_soft_layout();
        // SPEC «Memoria»: the type says how a parameter is passed; mode words are not syntax.
        if let TokenKind::Ident(n) = &self.peek().kind {
            if n == "borrow" || n == "take" || n == "keep" {
                return Err(Diagnostic::new(ErrorCode::EParse, "`borrow`, `take` y `keep` no son modos (SPEC «Memoria»): el tipo lo dice (`T` mueve, `&T` presta, `&mut T` presta en exclusivo)", self.peek().span));
            }
        }
        let mode = match &self.peek().kind {
            _ => ParamMode::Inferred,
        };
        Ok(Param {
            name,
            ty,
            mode,
            span,
        })
    }

    fn parse_effects(&mut self) -> Result<Vec<Effect>, Diagnostic> {
        if !self.at(TokenKind::Bang) {
            return Ok(Vec::new());
        }
        self.bump();
        let mut effects = Vec::new();
        loop {
            let eff = match self.peek().kind.clone() {
                TokenKind::Ident(ref n) => match n.as_str() {
                    "io" => Effect::Io,
                    "alloc" => Effect::Alloc,
                    "panic" => Effect::Panic,
                    "gpu" => Effect::Gpu,
                    "tpu" => Effect::Tpu,
                    other => {
                        return Err(Diagnostic::new(
                            ErrorCode::EParse,
                            format!("unknown effect `{other}`"),
                            self.peek().span,
                        ))
                    }
                },
                TokenKind::Gpu => Effect::Gpu,
                TokenKind::Tpu => Effect::Tpu,
                _ => {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        "expected effect name",
                        self.peek().span,
                    ))
                }
            };
            self.bump();
            effects.push(eff);
            if self.at(TokenKind::Comma) {
                self.bump();
            } else {
                break;
            }
        }
        Ok(effects)
    }

    fn parse_ref_type(&mut self, span: Span) -> Result<Type, Diagnostic> {
        self.expect(TokenKind::Amp, "expected &")?;
        let lifetime = if self.at(TokenKind::Tick) {
            Some(self.parse_lifetime_name()?)
        } else {
            None
        };
        let mutable = self.eat_mut_ident();
        let inner = self.parse_type()?;
        Ok(Type::Ref {
            mutable,
            lifetime,
            inner: Box::new(inner),
            span,
        })
    }

    fn parse_type(&mut self) -> Result<Type, Diagnostic> {
        let span = self.peek().span;
        if self.at(TokenKind::Fn) {
            self.bump();
            self.expect(TokenKind::LParen, "expected ( after fn")?;
            self.enter_group();
            self.skip_group_newlines();
            let mut params = Vec::new();
            while !self.at(TokenKind::RParen) {
                params.push(self.parse_type()?);
                self.skip_group_newlines();
                if self.at(TokenKind::Comma) {
                    self.bump();
                    self.skip_group_newlines();
                } else {
                    break;
                }
            }
            self.expect(TokenKind::RParen, "expected ) in function type")?;
            self.leave_group();
            self.expect(TokenKind::Arrow, "expected -> in function type")?;
            let ret = self.parse_type()?;
            let effects = self.parse_effects()?;
            return Ok(Type::Fn { params, ret: Box::new(ret), effects, span });
        }
        if self.at(TokenKind::Amp) {
            return self.parse_ref_type(span);
        }
        if self.at_ident() {
            let name = self.parse_ident()?;
            if name == "Array" && self.array_const_params.is_some() && self.at(TokenKind::LBracket) {
                return Ok(Type::Array(self.parse_array_after_name(span)?));
            }
            if name == "Tensor" {
                return self.parse_tensor_type(span);
            }
            if self.at(TokenKind::Dot) {
                self.bump();
                let member = self.parse_ident()?;
                let mut args = Vec::new();
                if self.at(TokenKind::LBracket) {
                    self.bump();
                    self.enter_group();
                    self.skip_group_newlines();
                    while !self.at(TokenKind::RBracket) {
                        if self.at(TokenKind::Tick) {
                            self.parse_lifetime_name()?;
                        } else {
                            args.push(self.parse_type()?);
                        }
                        self.skip_group_newlines();
                        if self.at(TokenKind::Comma) {
                            self.bump();
                            self.skip_group_newlines();
                        }
                    }
                    self.skip_group_newlines();
                    self.expect(TokenKind::RBracket, "expected ]")?;
                    self.leave_group();
                }
                return Ok(Type::Qualified {
                    qual: name,
                    name: member,
                    args,
                    span,
                });
            }
            let mut args = Vec::new();
            if self.at(TokenKind::LBracket) {
                self.bump();
                self.enter_group();
                self.skip_group_newlines();
                while !self.at(TokenKind::RBracket) {
                    // A lifetime argument (`View['a]`) is not a type: it is a property of the
                    // reference (SPEC «Memoria»), so it is read and dropped here.
                    if self.at(TokenKind::Tick) {
                        self.parse_lifetime_name()?;
                    } else {
                        args.push(self.parse_type()?);
                    }
                    self.skip_group_newlines();
                    if self.at(TokenKind::Comma) {
                        self.bump();
                        self.skip_group_newlines();
                    }
                }
                self.skip_group_newlines();
                self.expect(TokenKind::RBracket, "expected ]")?;
                self.leave_group();
            }
            return Ok(Type::Named {
                name,
                args,
                span,
            });
        }
        Err(Diagnostic::new(ErrorCode::EParse, "expected type", span))
    }

    fn parse_array_after_name(&mut self, span: Span) -> Result<FixedArrayTemplate, Diagnostic> {
        self.expect(TokenKind::LBracket, "expected [ after Array")?;
        self.enter_group();
        self.skip_group_newlines();
        let element = TypeArg::Type(self.parse_type()?);
        self.skip_group_newlines();
        self.expect(TokenKind::Comma, "expected comma before Array length")?;
        self.skip_group_newlines();
        let length = self.parse_type_arg()?;
        self.skip_group_newlines();
        let end = self.expect(TokenKind::RBracket, "expected ] after Array length")?.span;
        self.leave_group();
        FixedArrayTemplate::from_args(&[element, length], self.array_const_params.as_deref().unwrap_or(&[]), Span::merge(span, end))
    }

    fn parse_tensor_type(&mut self, span: Span) -> Result<Type, Diagnostic> {
        self.expect(TokenKind::LBracket, "expected [ after Tensor")?;
        self.enter_group();
        self.skip_group_newlines();
        let elem = match self.parse_ident()?.as_str() {
            "F32" => TensorElem::F32,
            "F16" => TensorElem::F16,
            "BF16" => TensorElem::BF16,
            "I8" => TensorElem::I8,
            other => {
                return Err(Diagnostic::new(
                    ErrorCode::ETensorelem,
                    format!("`{other}` is not a tensor element type"),
                    span,
                ))
            }
        };
        let mut dims = Vec::new();
        if self.at(TokenKind::Comma) {
            self.bump();
            self.skip_group_newlines();
        }
        loop {
            self.skip_group_newlines();
            if self.at(TokenKind::RBracket) {
                break;
            }
            if self.at(TokenKind::Question) {
                self.bump();
                dims.push(Dim::Dynamic);
            } else if matches!(self.peek().kind, TokenKind::Int(_)) {
                if let TokenKind::Int(n) = self.bump().kind {
                    dims.push(Dim::Static(n as u64));
                }
            } else {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "expected dimension",
                    self.peek().span,
                ));
            }
            self.skip_group_newlines();
            if self.at(TokenKind::Comma) {
                self.bump();
            }
        }
        self.skip_group_newlines();
        self.expect(TokenKind::RBracket, "expected ]")?;
        self.leave_group();
        self.expect(TokenKind::On, "expected `on` in tensor type")?;
        let place = self.parse_place()?;
        Ok(Type::Tensor {
            elem,
            dims,
            place,
            span,
        })
    }

    fn parse_place(&mut self) -> Result<Place, Diagnostic> {
        match self.peek().kind {
            TokenKind::Cpu => {
                self.bump();
                Ok(Place::Cpu)
            }
            TokenKind::Gpu => {
                self.bump();
                Ok(Place::Gpu)
            }
            TokenKind::Tpu => {
                self.bump();
                Ok(Place::Tpu)
            }
            TokenKind::Ident(_) => Ok(Place::Param(self.parse_ident()?)),
            _ => Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected place (cpu, gpu, tpu or parameter)",
                self.peek().span,
            )),
        }
    }

    /// `inline` and `for` are contextual: `inline for` only starts a line of a block.
    fn at_inline_for(&self) -> bool {
        let word = |k: &TokenKind, w: &str| matches!(k, TokenKind::Ident(n) if n == w);
        word(&self.peek().kind, "inline")
            && self.tokens.get(self.pos + 1).is_some_and(|t| word(&t.kind, "for"))
    }

    /// `for` is contextual: a loop only when a line of a block starts with `for IDENT in` or
    /// `for IDENT , IDENT in`.
    fn at_for(&self) -> bool {
        let ident = |i: usize| self.tokens.get(self.pos + i).is_some_and(|t| matches!(t.kind, TokenKind::Ident(_)));
        let is = |i: usize, k: TokenKind| self.tokens.get(self.pos + i).is_some_and(|t| t.kind == k);
        matches!(&self.peek().kind, TokenKind::Ident(n) if n == "for")
            && ident(1)
            && (is(2, TokenKind::In) || (is(2, TokenKind::Comma) && ident(3) && is(4, TokenKind::In)))
    }

    /// `"for" IDENT ["," IDENT] "in" for_iter suite`, `for_iter` being `expr ".." expr`,
    /// `"&" expr` or `expr`. Which iterables are valid is `desugar_for`'s to say (`E_TYPE`).
    fn parse_for(&mut self) -> Result<Stmt, Diagnostic> {
        let kw = self.bump().span;
        let var_span = self.peek().span;
        let var = self.parse_ident()?;
        let value = if self.at(TokenKind::Comma) {
            self.bump();
            let at = self.peek().span;
            Some((self.parse_ident()?, at))
        } else {
            None
        };
        self.bump();
        let first = self.parse_expr()?;
        let iter = if self.at(TokenKind::DotDot) {
            self.bump();
            ForIter::Range { start: first, end: self.parse_expr()? }
        } else if matches!(first, Expr::Unary { op: UnOp::Ref, .. }) {
            ForIter::Ref(first)
        } else {
            ForIter::Value(first)
        };
        let end = match &iter {
            ForIter::Range { end, .. } => end.span().end,
            ForIter::Ref(e) | ForIter::Value(e) => e.span().end,
        };
        self.expect(TokenKind::Newline, "expected newline after the `for` header")?;
        self.expect(TokenKind::Indent, "expected indented for body")?;
        let body = self.parse_block_inner()?;
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        let span = Span { start: kw.start, end, line: kw.line, col: kw.col };
        Ok(Stmt::For { var, var_span, value, iter: Box::new(iter), body, span })
    }

    /// `"inline" "for" IDENT "in" IDENT "." "fields" suite`
    fn parse_inline_for(&mut self) -> Result<Stmt, Diagnostic> {
        let sp = self.bump().span;
        self.bump();
        let var = self.parse_ident()?;
        self.expect(TokenKind::In, "expected `in` after the `inline for` variable")?;
        let ty = self.parse_ident()?;
        self.expect(TokenKind::Dot, "expected `.fields` in `inline for`")?;
        let what_sp = self.peek().span;
        if self.parse_ident()? != "fields" {
            return Err(Diagnostic::new(ErrorCode::EParse, "`inline for` walks `T.fields`", what_sp));
        }
        self.expect(TokenKind::Newline, "expected newline after inline for")?;
        self.expect(TokenKind::Indent, "expected indented inline for body")?;
        let body = self.parse_block_inner()?;
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(Stmt::InlineFor { var, ty, body, span: sp })
    }

    fn parse_block_inner(&mut self) -> Result<Block, Diagnostic> {
        let start = self.peek().span;
        let mut stmts = Vec::new();
        let mut pending_expr: Option<Expr> = None;
        while !self.at(TokenKind::Dedent) && !self.at(TokenKind::Eof) {
            self.skip_newlines();
            if self.at(TokenKind::Dedent) || self.at(TokenKind::Eof) {
                break;
            }
            if self.at(TokenKind::Return) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                let sp = self.bump().span;
                let value = if self.at(TokenKind::Newline) || self.at(TokenKind::Dedent) {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                stmts.push(Stmt::Return { value, span: sp });
                self.skip_newlines();
                continue;
            }
            if self.at(TokenKind::Break) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                let sp = self.bump().span;
                stmts.push(Stmt::Break { span: sp });
                self.skip_newlines();
                continue;
            }
            if self.at_for() {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                stmts.push(self.parse_for()?);
                self.skip_newlines();
                continue;
            }
            if self.at_inline_for() {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                stmts.push(self.parse_inline_for()?);
                self.skip_newlines();
                continue;
            }
            if self.at(TokenKind::Parallel) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                let sp = self.bump().span;
                self.expect(TokenKind::Newline, "expected newline after parallel")?;
                self.expect(TokenKind::Indent, "expected indented parallel body")?;
                let body = self.parse_block_inner()?;
                if self.at(TokenKind::Dedent) {
                    self.bump();
                }
                stmts.push(Stmt::Parallel { body, span: sp });
                self.skip_newlines();
                continue;
            }
            if self.at(TokenKind::While) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                let sp = self.bump().span;
                let cond = self.parse_expr()?;
                self.expect(TokenKind::Newline, "expected newline after while")?;
                self.expect(TokenKind::Indent, "expected indented while body")?;
                let body = self.parse_block_inner()?;
                if self.at(TokenKind::Dedent) {
                    self.bump();
                }
                stmts.push(Stmt::While {
                    cond,
                    body,
                    span: sp,
                });
                self.skip_newlines();
                continue;
            }
            let attrs = if matches!(self.peek().kind, TokenKind::Attr(_)) {
                self.parse_attrs()?
            } else {
                Vec::new()
            };
            if !attrs.is_empty() && !self.at(TokenKind::Let) {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "@frozen and @stack apply to let only",
                    attrs[0].1,
                ));
            }
            if self.at(TokenKind::Let) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                if let Some((n, sp)) = attrs.iter().find(|(n, _)| n != "frozen" && n != "stack") {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        format!("@{n} is not allowed on let"),
                        *sp,
                    ));
                }
                let sp = self.bump().span;
                let name = self.parse_ident()?;
                let ty = if self.at(TokenKind::Colon) {
                    self.bump();
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(TokenKind::Eq, "expected = in let")?;
                let init = self.parse_expr()?;
                stmts.push(Stmt::Let {
                    name,
                    ty,
                    init,
                    frozen: attrs.iter().any(|(n, _)| n == "frozen"),
                    stack: attrs.iter().any(|(n, _)| n == "stack"),
                    span: sp,
                });
                self.skip_newlines();
                continue;
            }
            let expr = self.parse_expr()?;
            let compound = match self.peek().kind {
                TokenKind::PlusEq => Some("$mapping_add_assign"),
                TokenKind::MinusEq => Some("$mapping_sub_assign"),
                TokenKind::StarEq => Some("$mapping_mul_assign"),
                TokenKind::SlashEq => Some("$mapping_div_assign"),
                TokenKind::PercentEq => Some("$mapping_mod_assign"),
                _ => None,
            };
            if self.at(TokenKind::PipeEq) {
                if !is_lvalue(&expr) {
                    return Err(Diagnostic::new(ErrorCode::EParse,
                        "`|=` requires a local or a field holding a map", expr.span()));
                }
                if let Some(e) = pending_expr.take() { stmts.push(Stmt::Expr(e)); }
                let op = self.bump().span;
                let rhs = self.parse_expr()?;
                let span = Span::merge(expr.span(), rhs.span());
                stmts.push(Stmt::Expr(Expr::Call {
                    func: Box::new(Expr::Ident { name: MAPPING_UNION_ASSIGN.into(), span: op }),
                    type_args: vec![], args: vec![expr, rhs], span,
                }));
                self.skip_newlines();
                continue;
            }
            if let Some(name) = compound {
                if !matches!(&expr, Expr::Field { .. })
                    && !matches!(&expr, Expr::Call { func, args, .. }
                        if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)) {
                    return Err(Diagnostic::new(ErrorCode::EParse,
                        "compound assignment currently requires a mapping entry", expr.span()));
                }
                if let Some(e) = pending_expr.take() { stmts.push(Stmt::Expr(e)); }
                let op = self.bump().span;
                let rhs = self.parse_expr()?;
                let span = Span::merge(expr.span(), rhs.span());
                stmts.push(Stmt::Expr(Expr::Call {
                    func: Box::new(Expr::Ident { name: name.into(), span: op }),
                    type_args: vec![], args: vec![expr, rhs], span,
                }));
                self.skip_newlines();
                continue;
            }
            if self.at(TokenKind::Eq) && is_lvalue(&expr) {
                if let Some(e) = pending_expr.take() {
                    stmts.push(Stmt::Expr(e));
                }
                let sp = expr.span();
                self.bump();
                let value = self.parse_expr()?;
                stmts.push(Stmt::Assign {
                    target: expr,
                    value,
                    span: sp,
                });
                self.skip_newlines();
                continue;
            }
            self.skip_newlines();
            if let Some(prev) = pending_expr.take() {
                stmts.push(Stmt::Expr(prev));
            }
            pending_expr = Some(expr);
            if self.at(TokenKind::Dedent) || self.at(TokenKind::Eof) {
                break;
            }
        }
        let tail = pending_expr.map(Box::new);
        let end = self.peek().span;
        Ok(Block {
            stmts,
            tail,
            span: Span::merge(start, end),
        })
    }

    fn skip_newlines(&mut self) {
        while self.at(TokenKind::Newline) {
            self.bump();
        }
    }

    /// Inside `(…)` or `[…]`, newlines separate tokens of the same expression.
    fn skip_group_newlines(&mut self) {
        if self.group > 0 {
            self.skip_newlines();
        }
    }

    fn enter_group(&mut self) {
        self.group += 1;
    }

    fn leave_group(&mut self) {
        if self.group > 0 {
            self.group -= 1;
        }
    }

    /// Skip newlines and indent tokens inside flat lists (params, etc.).
    fn skip_soft_layout(&mut self) {
        while matches!(
            self.peek().kind,
            TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent
        ) {
            self.bump();
        }
    }

    /// `expr → "try" expr | lambda`
    fn parse_expr(&mut self) -> Result<Expr, Diagnostic> {
        self.parse_try()
    }

    fn parse_try(&mut self) -> Result<Expr, Diagnostic> {
        self.skip_group_newlines();
        if self.at(TokenKind::Try) {
            let sp = self.bump().span;
            let expr = self.parse_expr()?;
            let span = Span::merge(sp, expr.span());
            return Ok(Expr::Try {
                expr: Box::new(expr),
                on_err: Vec::new(),
                span,
            });
        }
        self.parse_lambda()
    }

    /// `lambda → or "=>" expr | "(" ident_list ")" "=>" expr | or`.
    fn parse_lambda(&mut self) -> Result<Expr, Diagnostic> {
        if self.at(TokenKind::LParen) {
            let save = self.pos;
            let start = self.bump().span;
            self.enter_group();
            self.skip_group_newlines();
            let mut params = Vec::new();
            let mut valid = true;
            if !self.at(TokenKind::RParen) {
                loop {
                    if self.at_ident() {
                        params.push(self.parse_ident()?);
                    } else {
                        valid = false;
                        break;
                    }
                    self.skip_group_newlines();
                    if self.at(TokenKind::Comma) {
                        self.bump();
                        self.skip_group_newlines();
                    } else { break; }
                }
            }
            if valid && self.at(TokenKind::RParen) {
                self.bump();
                self.leave_group();
                self.skip_group_newlines();
                if self.at(TokenKind::FatArrow) {
                    let arrow = self.bump().span;
                    let body = self.parse_lambda_body()?;
                    let span = Span::merge(Span::merge(start, arrow), body.span());
                    return Ok(Expr::Lambda { params, body: Box::new(body), span });
                }
            }
            self.pos = save;
            self.group -= 1;
        }
        let left = self.parse_or()?;
        self.skip_group_newlines();
        if self.at(TokenKind::FatArrow) {
            let arrow = self.bump().span;
            let start = left.span();
            let param = match left {
                Expr::Ident { name, .. } => name,
                other => {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        "lambda parameter must be an identifier",
                        other.span(),
                    ));
                }
            };
            let body = self.parse_lambda_body()?;
            let span = Span::merge(Span::merge(start, arrow), body.span());
            return Ok(Expr::Lambda {
                params: vec![param],
                body: Box::new(body),
                span,
            });
        }
        Ok(left)
    }

    fn parse_lambda_body(&mut self) -> Result<Expr, Diagnostic> {
        if self.at(TokenKind::Newline) {
            self.bump();
            self.expect(TokenKind::Indent, "expected indented lambda body")?;
            let block = self.parse_block_inner()?;
            self.skip_newlines();
            if self.at(TokenKind::Dedent) { self.bump(); }
            return Ok(Expr::Block(block));
        }
        self.parse_expr()
    }

    /// `or → or "||" and | and`
    fn parse_or(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_and()?;
        loop {
            self.skip_group_newlines();
            if !self.at(TokenKind::PipePipe) {
                break;
            }
            let sp = self.bump().span;
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `and → and "&&" cmp | cmp`
    fn parse_and(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_cmp()?;
        loop {
            self.skip_group_newlines();
            if !self.at(TokenKind::AmpAmp) {
                break;
            }
            let sp = self.bump().span;
            let right = self.parse_cmp()?;
            left = Expr::Binary {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `cmp → cmp cmp_op bor | bor`. Todas las comparaciones asocian a la izquierda.
    fn parse_cmp(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_bor()?;
        loop {
            self.skip_group_newlines();
            let negated = matches!(&self.peek().kind, TokenKind::Ident(n) if n == "not")
                && self.tokens.get(self.pos + 1).is_some_and(|t| t.kind == TokenKind::In);
            if self.at(TokenKind::In) || negated {
                self.bump();
                if negated { self.bump(); }
                let right = self.parse_bor()?;
                let span = Span::merge(left.span(), right.span());
                left = Expr::Call {
                    func: Box::new(Expr::Ident {
                        name: if negated { MAPPING_NOT_IN } else { MAPPING_IN }.into(), span,
                    }),
                    type_args: vec![], args: vec![left, right], span,
                };
                continue;
            }
            let op = match self.peek().kind {
                TokenKind::EqEq => BinOp::Eq,
                TokenKind::Ne => BinOp::Ne,
                TokenKind::Lt => BinOp::Lt,
                TokenKind::Le => BinOp::Le,
                TokenKind::Gt => BinOp::Gt,
                TokenKind::Ge => BinOp::Ge,
                _ => break,
            };
            let sp = self.bump().span;
            let right = self.parse_bor()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `bor → bor "|" bxor | bxor`
    fn parse_bor(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_bxor()?;
        loop {
            self.skip_group_newlines();
            if !self.at(TokenKind::Pipe) {
                break;
            }
            let sp = self.bump().span;
            let right = self.parse_bxor()?;
            left = Expr::Binary {
                op: BinOp::Bor,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `bxor → bxor "^" band | band`
    fn parse_bxor(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_band()?;
        loop {
            self.skip_group_newlines();
            if !self.at(TokenKind::Caret) {
                break;
            }
            let sp = self.bump().span;
            let right = self.parse_band()?;
            left = Expr::Binary {
                op: BinOp::Bxor,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `band → band "&" shift | shift`
    fn parse_band(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_shift()?;
        loop {
            // An indented expression consumes its closing Dedent and newline.
            // A leading & on the next statement is a borrow, not a binary AND.
            if self.group == 0 && self.pos > 0
                && matches!(self.tokens[self.pos - 1].kind, TokenKind::Dedent | TokenKind::Newline) {
                break;
            }
            self.skip_group_newlines();
            if !self.at(TokenKind::Amp) {
                break;
            }
            let sp = self.bump().span;
            let right = self.parse_shift()?;
            left = Expr::Binary {
                op: BinOp::Band,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `shift → shift "<<" add | shift ">>" add | add`
    fn parse_shift(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_add()?;
        loop {
            self.skip_group_newlines();
            let op = match self.peek().kind {
                TokenKind::Shl => BinOp::Shl,
                TokenKind::Shr => BinOp::Shr,
                _ => break,
            };
            let sp = self.bump().span;
            let right = self.parse_add()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `add → add "+" mul | add "-" mul | mul`
    fn parse_add(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_mul()?;
        loop {
            // A dedented expression has consumed the preceding newline.
            // A leading - is unary negation on the next statement.
            if self.group == 0 && self.pos > 0
                && matches!(self.tokens[self.pos - 1].kind, TokenKind::Dedent | TokenKind::Newline) {
                break;
            }
            self.skip_group_newlines();
            let op = match self.peek().kind {
                TokenKind::Plus => BinOp::Add,
                TokenKind::Minus => BinOp::Sub,
                _ => break,
            };
            let sp = self.bump().span;
            let right = self.parse_mul()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    /// `mul → mul "*" unary | mul "/" unary | unary`
    fn parse_mul(&mut self) -> Result<Expr, Diagnostic> {
        let mut left = self.parse_unary()?;
        loop {
            // A dedented expression has consumed the preceding newline.
            // A leading * is a dereference on the next statement.
            if self.group == 0 && self.pos > 0
                && matches!(self.tokens[self.pos - 1].kind, TokenKind::Dedent | TokenKind::Newline) {
                break;
            }
            self.skip_group_newlines();
            let op = match self.peek().kind {
                TokenKind::Star => BinOp::Mul,
                TokenKind::Slash => BinOp::Div,
                TokenKind::Percent => BinOp::Mod,
                _ => break,
            };
            let sp = self.bump().span;
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
                span: sp,
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, Diagnostic> {
        self.skip_group_newlines();
        // Contextual prefix: existing delete(...) calls and bindings named
        // delete still parse as before. The first cut takes a postfix place.
        if matches!(&self.peek().kind, TokenKind::Ident(n) if n == "delete")
            && self.tokens.get(self.pos + 1).is_some_and(|t| matches!(t.kind, TokenKind::Ident(_))) {
            let start = self.bump().span;
            let target = self.parse_postfix()?;
            if !matches!(&target, Expr::Field { .. })
                && !matches!(&target, Expr::Call { func, args, .. }
                    if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)) {
                return Err(Diagnostic::new(ErrorCode::EParse, "delete expects a mapping entry", target.span()));
            }
            let span = Span::merge(start, target.span());
            return Ok(Expr::Call {
                func: Box::new(Expr::Ident { name: MAPPING_DELETE.into(), span: start }),
                type_args: vec![], args: vec![target], span,
            });
        }
        match self.peek().kind {
            TokenKind::Minus => {
                let sp = self.bump().span;
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnOp::Neg,
                    span: Span::merge(sp, e.span()),
                    expr: Box::new(e),
                })
            }
            TokenKind::Amp => {
                let sp = self.bump().span;
                let mutable = self.eat_mut_ident();
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: if mutable { UnOp::RefMut } else { UnOp::Ref },
                    span: Span::merge(sp, e.span()),
                    expr: Box::new(e),
                })
            }
            TokenKind::Star => {
                let sp = self.bump().span;
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnOp::Deref,
                    span: Span::merge(sp, e.span()),
                    expr: Box::new(e),
                })
            }
            TokenKind::Bang => {
                let sp = self.bump().span;
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnOp::Not,
                    span: Span::merge(sp, e.span()),
                    expr: Box::new(e),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, Diagnostic> {
        let mut e = self.parse_primary()?;
        loop {
            // A dedented expression has consumed the preceding newline.
            // A leading ( or [ opens the next statement: it is no call and no index.
            if self.group == 0 && self.pos > 0
                && matches!(self.tokens[self.pos - 1].kind, TokenKind::Dedent | TokenKind::Newline)
                && !self.at(TokenKind::Dot) {
                break;
            }
            self.skip_group_newlines();
            if self.trailing_lambda_ahead() {
                let lambda = self.parse_lambda()?;
                let span = Span::merge(e.span(), lambda.span());
                match &mut e {
                    Expr::Call { args, span: call_span, .. } => {
                        args.push(lambda);
                        *call_span = span;
                    }
                    _ => e = Expr::Call {
                        func: Box::new(e), type_args: Vec::new(), args: vec![lambda], span,
                    },
                }
                continue;
            }
            match self.peek().kind {
                TokenKind::LBracket => {
                    // Preserve existing explicit generic calls: f[T](...)
                    // or T.new[K,V](...). Otherwise [] is a subscript.
                    if !self.brackets_followed_by_call() {
                        self.bump();
                        self.enter_group();
                        let key = self.parse_expr()?;
                        self.skip_group_newlines();
                        let close = self.expect(TokenKind::RBracket, "expected ] after mapping index")?.span;
                        self.leave_group();
                        let mut span = Span::merge(e.span(), close);
                        span.end = span.end.max(close.start + 1);
                        e = Expr::Call {
                            func: Box::new(Expr::Ident { name: MAPPING_INDEX.into(), span }),
                            type_args: vec![], args: vec![e, key], span,
                        };
                        continue;
                    }
                    let sp = self.bump().span;
                    self.enter_group();
                    self.skip_group_newlines();
                    let mut type_args = Vec::new();
                    while !self.at(TokenKind::RBracket) {
                        type_args.push(self.parse_type_arg()?);
                        self.skip_group_newlines();
                        if self.at(TokenKind::Comma) {
                            self.bump();
                            self.skip_group_newlines();
                        }
                    }
                    self.skip_group_newlines();
                    self.expect(TokenKind::RBracket, "expected ]")?;
                    self.leave_group();
                    self.expect(TokenKind::LParen, "expected ( after type arguments")?;
                    self.enter_group();
                    self.skip_group_newlines();
                    let mut args = Vec::new();
                    if !self.at(TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            self.skip_group_newlines();
                            if self.at(TokenKind::Comma) {
                                self.bump();
                                self.skip_group_newlines();
                            } else {
                                break;
                            }
                        }
                    }
                    self.skip_group_newlines();
                    let close = self.expect(TokenKind::RParen, "expected )")?.span;
                    // A punctuation token has an empty span at its position: the call ends after `)`.
                    let mut sp = Span::merge(sp, close);
                    sp.end = sp.end.max(close.start + 1);
                    self.leave_group();
                    e = Expr::Call {
                        func: Box::new(e),
                        type_args,
                        args,
                        span: sp,
                    };
                }
                TokenKind::LParen => {
                    let sp = self.bump().span;
                    self.enter_group();
                    self.skip_group_newlines();
                    let mut args = Vec::new();
                    if !self.at(TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            self.skip_group_newlines();
                            if self.at(TokenKind::Comma) {
                                self.bump();
                                self.skip_group_newlines();
                            } else {
                                break;
                            }
                        }
                    }
                    self.skip_group_newlines();
                    let close = self.expect(TokenKind::RParen, "expected )")?.span;
                    // A punctuation token has an empty span at its position: the call ends after `)`.
                    let mut sp = Span::merge(sp, close);
                    sp.end = sp.end.max(close.start + 1);
                    self.leave_group();
                    e = Expr::Call {
                        func: Box::new(e),
                        type_args: Vec::new(),
                        args,
                        span: sp,
                    };
                }
                TokenKind::Dot => {
                    self.bump();
                    let field_sp = self.peek().span;
                    // `x.[f]`: the field `f` of an `inline for` (`inline_for.rs`).
                    let field = if self.at(TokenKind::LBracket) {
                        self.bump();
                        let v = self.parse_ident()?;
                        self.expect(TokenKind::RBracket, "expected ] after the inline for variable")?;
                        format!("[{v}]")
                    } else {
                        self.parse_ident()?
                    };
                    let sp = Span::merge(e.span(), field_sp);
                    e = Expr::Field {
                        base: Box::new(e),
                        field,
                        span: sp,
                    };
                }
                _ => break,
            }
        }
        Ok(e)
    }

    /// A balanced bracket list immediately followed by '(' stays generic
    /// call syntax, including nested type arguments. Across a statement
    /// newline only a containing expression group may continue.
    fn brackets_followed_by_call(&self) -> bool {
        let mut depth = 0usize;
        for (i, token) in self.tokens.iter().enumerate().skip(self.pos) {
            match token.kind {
                TokenKind::LBracket => depth += 1,
                TokenKind::RBracket => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let mut next = i + 1;
                        if self.group > 0 {
                            while self.tokens.get(next).is_some_and(|t| t.kind == TokenKind::Newline) {
                                next += 1;
                            }
                        }
                        return self.tokens.get(next).is_some_and(|t| t.kind == TokenKind::LParen);
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
        }
        false
    }

    fn trailing_lambda_ahead(&self) -> bool {
        if matches!(self.peek().kind, TokenKind::Ident(_)) {
            return self.tokens.get(self.pos + 1).is_some_and(|t| t.kind == TokenKind::FatArrow);
        }
        if !self.at(TokenKind::LParen) { return false; }
        let mut i = self.pos + 1;
        if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_))) { return false; }
        loop {
            i += 1;
            match self.tokens.get(i).map(|t| &t.kind) {
                Some(TokenKind::Comma) => {
                    i += 1;
                    if !matches!(self.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Ident(_))) { return false; }
                }
                Some(TokenKind::RParen) => return self.tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::FatArrow),
                _ => return false,
            }
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, Diagnostic> {
        match self.peek().kind.clone() {
            TokenKind::LBrace => self.parse_mapping_literal(),
            TokenKind::LBracket => self.parse_sequence_literal(),
            TokenKind::Int(n) => {
                let sp = self.bump().span;
                Ok(Expr::Int { value: n, span: sp })
            }
            TokenKind::Float(n) => {
                let sp = self.bump().span;
                Ok(Expr::Float { value: n, span: sp })
            }
            TokenKind::True => {
                let sp = self.bump().span;
                Ok(Expr::Bool {
                    value: true,
                    span: sp,
                })
            }
            TokenKind::False => {
                let sp = self.bump().span;
                Ok(Expr::Bool {
                    value: false,
                    span: sp,
                })
            }
            TokenKind::String(s) => {
                let sp = self.bump().span;
                plain_string_literal_expr(s, sp)
            }
            TokenKind::FString(s) => {
                let sp = self.bump().span;
                fstring_literal_expr(s, sp)
            }
            // `:nombre` is the internal call `__symbol("nombre")` (subplan 19), as `d"…"` is
            // `strdup("…")`: later passes see a call, and `infer` gives it type `Symbol`.
            TokenKind::Symbol(s) => {
                let sp = self.bump().span;
                Ok(Expr::Call {
                    func: Box::new(Expr::Ident {
                        name: "__symbol".into(),
                        span: sp,
                    }),
                    type_args: Vec::new(),
                    args: vec![Expr::String {
                        value: s,
                        parts: Vec::new(),
                        span: sp,
                    }],
                    span: sp,
                })
            }
            TokenKind::DupString(s) => {
                let sp = self.bump().span;
                let arg = plain_string_literal_expr(s, sp)?;
                Ok(Expr::Call {
                    func: Box::new(Expr::Ident {
                        name: "strdup".into(),
                        span: sp,
                    }),
                    type_args: Vec::new(),
                    args: vec![arg],
                    span: sp,
                })
            }
            TokenKind::RegexString(_) => Err(Diagnostic::new(
                ErrorCode::EParse,
                "regex literal is only allowed in a match pattern",
                self.peek().span,
            )),
            TokenKind::Ident(name) => {
                let sp = self.bump().span;
                if name == "tensor" && self.at(TokenKind::LBracket) {
                    return self.parse_tensor_lit(sp);
                }
                Ok(Expr::Ident { name, span: sp })
            }
            TokenKind::Parallel => Err(Diagnostic::new(
                ErrorCode::EParse,
                "`parallel` is a line of a block, not an expression",
                self.peek().span,
            )),
            TokenKind::On => self.parse_on(),
            TokenKind::To => self.parse_to(),
            TokenKind::Match => self.parse_match(),
            TokenKind::If => self.parse_if(),
            TokenKind::LParen => {
                let start = self.peek().span;
                self.bump();
                if self.at(TokenKind::RParen) {
                    let end = self.peek().span;
                    self.bump();
                    return Ok(Expr::Unit { span: Span { start: start.start, end: end.end, line: start.line, col: start.col } });
                }
                self.enter_group();
                let e = self.parse_expr()?;
                self.skip_group_newlines();
                self.expect(TokenKind::RParen, "expected )")?;
                self.leave_group();
                Ok(e)
            }
            _ => Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected expression",
                self.peek().span,
            )),
        }
    }

    /// A prefix bracket is a literal; postfix brackets remain indexing or type arguments.
    fn parse_sequence_literal(&mut self) -> Result<Expr, Diagnostic> {
        let start = self.bump().span;
        self.enter_group();
        self.skip_group_newlines();
        let mut args = Vec::new();
        while !self.at(TokenKind::RBracket) {
            args.push(self.parse_expr()?);
            self.skip_group_newlines();
            if !self.at(TokenKind::Comma) { break; }
            self.bump();
            self.skip_group_newlines();
        }
        let close = self.expect(TokenKind::RBracket, "expected ] after sequence entries")?.span;
        self.leave_group();
        let mut span = Span::merge(start, close);
        span.end = span.end.max(close.start + 1);
        Ok(Expr::Call {
            func: Box::new(Expr::Ident { name: SEQUENCE_LITERAL.into(), span: start }),
            type_args: Vec::new(), args, span,
        })
    }

    /// JavaScript-style literal keys, native symbols, and bracketed computed
    /// keys. The parser does not choose an implementation or evaluate a key.
    fn parse_mapping_literal(&mut self) -> Result<Expr, Diagnostic> {
        let start = self.bump().span;
        self.enter_group();
        self.skip_group_newlines();
        let mut args = Vec::new();
        while !self.at(TokenKind::RBrace) {
            let entry_start = self.peek().span;
            if self.at(TokenKind::Ellipsis) {
                let dots = self.bump().span;
                let value = self.parse_expr()?;
                args.push(Expr::Call {
                    func: Box::new(Expr::Ident { name: MAPPING_SPREAD.into(), span: dots }),
                    type_args: Vec::new(), args: Vec::new(), span: dots,
                });
                args.push(value);
                self.skip_group_newlines();
                if self.at_for() {
                    return Err(Diagnostic::new(ErrorCode::EParse,
                        "a dictionary comprehension entry cannot be a spread", self.peek().span));
                }
                if !self.at(TokenKind::Comma) { break; }
                self.bump();
                self.skip_group_newlines();
                continue;
            }
            let mut ident_key = None;
            let (key, shorthand) = match self.peek().kind.clone() {
                TokenKind::Ident(name) => {
                    let sp = self.bump().span;
                    ident_key = Some((name.clone(), sp));
                    self.skip_group_newlines();
                    // Shorthand contains a literal String and a value lookup
                    // at one token. Give the synthetic key a separate span
                    // so span-keyed type/ownership tables never confuse them.
                    let key_span = Span { end: sp.start, ..sp };
                    let key = Expr::String { value: name.clone(), parts: Vec::new(), span: key_span };
                    (key, Some(Expr::Ident { name, span: sp }))
                }
                TokenKind::String(_) | TokenKind::Symbol(_) => (self.parse_primary()?, None),
                TokenKind::LBracket => {
                    self.bump();
                    self.enter_group();
                    let key = self.parse_expr()?;
                    self.skip_group_newlines();
                    self.expect(TokenKind::RBracket, "expected ] after computed mapping key")?;
                    self.leave_group();
                    (key, None)
                }
                _ => return Err(Diagnostic::new(ErrorCode::EParse,
                    "expected identifier, String, Symbol or [expression] mapping key", self.peek().span)),
            };
            self.skip_group_newlines();
            let value = if self.at(TokenKind::Colon) {
                self.bump();
                self.parse_expr()?
            } else if let Some(value) = shorthand {
                if !self.at(TokenKind::Comma) && !self.at(TokenKind::RBrace) {
                    return Err(Diagnostic::new(ErrorCode::EParse,
                        "expected : or a shorthand mapping entry", self.peek().span));
                }
                value
            } else {
                return Err(Diagnostic::new(ErrorCode::EParse,
                    "expected : after mapping key", self.peek().span));
            };
            self.skip_group_newlines();
            if args.is_empty() && self.at_for() {
                return self.parse_mapping_comprehension(start, entry_start, key, value, ident_key);
            }
            args.push(key);
            args.push(value);
            self.skip_group_newlines();
            if !self.at(TokenKind::Comma) { break; }
            self.bump();
            self.skip_group_newlines();
        }
        let close = self.expect(TokenKind::RBrace, "expected } after mapping entries")?.span;
        self.leave_group();
        let mut span = Span::merge(start, close);
        span.end = span.end.max(close.start + 1);
        Ok(Expr::Call {
            func: Box::new(Expr::Ident { name: MAPPING_LITERAL.into(), span: start }),
            args, type_args: Vec::new(), span,
        })
    }

    /// The clauses of `{key: value for x in it if c …}` after its entry (SPEC «Diccionarios»,
    /// comprensiones). The key and the value run inside the loops but come first in the text, and
    /// later passes order program points by offset: the spans are swapped so that the clauses
    /// start at the `{` and the entry ends at the `}` (at least two blank offsets apart), and
    /// `line`/`col` keep pointing at the source.
    fn parse_mapping_comprehension(
        &mut self,
        open: Span,
        entry_start: Span,
        mut key: Expr,
        mut value: Expr,
        ident_key: Option<(String, Span)>,
    ) -> Result<Expr, Diagnostic> {
        enum Clause {
            For { var: String, var_span: Span, value: Option<(String, Span)>, iter: ForIter, span: Span },
            If { cond: Expr, span: Span },
        }
        let entry_end = value.span().end;
        let clause_start = self.peek().span.start;
        let mut clauses = Vec::new();
        loop {
            self.skip_group_newlines();
            if self.at_for() {
                let kw = self.bump().span;
                let var_span = self.peek().span;
                let var = self.parse_ident()?;
                let second = if self.at(TokenKind::Comma) {
                    self.bump();
                    let at = self.peek().span;
                    Some((self.parse_ident()?, at))
                } else {
                    None
                };
                self.bump();
                let first = self.parse_expr()?;
                let iter = if self.at(TokenKind::DotDot) {
                    self.bump();
                    ForIter::Range { start: first, end: self.parse_expr()? }
                } else if matches!(first, Expr::Unary { op: UnOp::Ref, .. }) {
                    ForIter::Ref(first)
                } else {
                    ForIter::Value(first)
                };
                let end = match &iter {
                    ForIter::Range { end, .. } => end.span().end,
                    ForIter::Ref(e) | ForIter::Value(e) => e.span().end,
                };
                let span = Span { start: kw.start, end, line: kw.line, col: kw.col };
                clauses.push(Clause::For { var, var_span, value: second, iter, span });
            } else if self.at(TokenKind::If) {
                let kw = self.bump().span;
                let cond = self.parse_expr()?;
                let span = Span { start: kw.start, end: cond.span().end, line: kw.line, col: kw.col };
                clauses.push(Clause::If { cond, span });
            } else {
                break;
            }
        }
        let close = self.expect(TokenKind::RBrace, "expected } after the comprehension clauses")?.span;
        self.leave_group();
        if let Some((name, sp)) = ident_key {
            let bound = clauses.iter().any(|c| matches!(c, Clause::For { var, value, .. }
                if *var == name || value.as_ref().is_some_and(|(v, _)| *v == name)));
            if bound {
                return Err(Diagnostic::new(ErrorCode::EType, format!(
                    "the key `{name}` is the String \"{name}\", not the loop variable: write `[{name}]`"), sp));
            }
        }
        // Clauses move down to the `{`, the entry up to the `}`.
        let down = clause_start as i64 - open.start as i64;
        let up = close.start as i64 - entry_end as i64;
        crate::comprehensions::shift_node(&mut key, up);
        crate::comprehensions::shift_node(&mut value, up);
        let _ = entry_start;
        let shift = |sp: Span| Span { start: (sp.start as i64 - down) as u32, end: (sp.end as i64 - down) as u32, ..sp };
        // Each clause's body runs from the end of its header past the end of the entry: the
        // borrow checker places a call's effects at its end, which must stay inside the loop.
        let body_span = |header: Span| Span { start: shift(header).end, end: close.start + 1, ..header };
        let mut inner = Block { stmts: Vec::new(), tail: None, span: Span::default() };
        for clause in clauses.into_iter().rev() {
            let block_span = match &clause {
                Clause::For { span, .. } | Clause::If { span, .. } => body_span(*span),
            };
            inner.span = block_span;
            let stmt = match clause {
                Clause::For { var, var_span, value, mut iter, span } => {
                    match &mut iter {
                        ForIter::Range { start, end } => {
                            crate::comprehensions::shift_node(start, -down);
                            crate::comprehensions::shift_node(end, -down);
                        }
                        ForIter::Ref(e) | ForIter::Value(e) => crate::comprehensions::shift_node(e, -down),
                    }
                    Stmt::For {
                        var,
                        var_span: shift(var_span),
                        value: value.map(|(n, sp)| (n, shift(sp))),
                        iter: Box::new(iter),
                        body: inner,
                        span: shift(span),
                    }
                }
                Clause::If { mut cond, span } => {
                    crate::comprehensions::shift_node(&mut cond, -down);
                    Stmt::Expr(Expr::If {
                        cond: Box::new(cond),
                        then_block: inner,
                        elsifs: Vec::new(),
                        else_block: None,
                        span: shift(span),
                    })
                }
            };
            inner = Block { stmts: vec![stmt], tail: None, span: block_span };
        }
        inner.span = Span { start: open.start, end: close.start + 1, ..open };
        let mut span = Span::merge(open, close);
        span.end = span.end.max(close.start + 1);
        Ok(Expr::Call {
            func: Box::new(Expr::Ident { name: MAPPING_COMPREHENSION.into(), span: open }),
            args: vec![key, value, Expr::Block(inner)],
            type_args: Vec::new(),
            span,
        })
    }

    fn parse_tensor_lit(&mut self, span: Span) -> Result<Expr, Diagnostic> {
        self.expect(TokenKind::LBracket, "expected [")?;
        self.enter_group();
        let mut rows = Vec::new();
        loop {
            self.skip_group_newlines();
            if self.at(TokenKind::RBracket) {
                break;
            }
            self.expect(TokenKind::LBracket, "expected [ for row")?;
            self.enter_group();
            let mut row = Vec::new();
            loop {
                self.skip_group_newlines();
                if self.at(TokenKind::RBracket) {
                    break;
                }
                row.push(self.parse_expr()?);
                self.skip_group_newlines();
                if self.at(TokenKind::Comma) {
                    self.bump();
                } else {
                    break;
                }
            }
            self.skip_group_newlines();
            self.expect(TokenKind::RBracket, "expected ]")?;
            self.leave_group();
            rows.push(row);
            self.skip_group_newlines();
            if self.at(TokenKind::Comma) {
                self.bump();
            }
        }
        self.skip_group_newlines();
        self.expect(TokenKind::RBracket, "expected ]")?;
        self.leave_group();
        Ok(Expr::TensorLit { rows, span })
    }

    fn parse_on(&mut self) -> Result<Expr, Diagnostic> {
        let sp = self.bump().span;
        let place = self.parse_place()?;
        let mut kernel = false;
        let mut kernel_index = None;
        if self.at(TokenKind::Kernel) {
            self.bump();
            kernel = true;
            if self.at_ident() {
                kernel_index = Some(Box::new(self.parse_kernel_index()?));
            }
        }
        self.expect(TokenKind::Newline, "expected newline after on")?;
        self.expect(TokenKind::Indent, "expected indented on body")?;
        let body = self.parse_block_inner()?;
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        Ok(Expr::On {
            place,
            kernel,
            kernel_index,
            body,
            span: sp,
        })
    }

    fn parse_kernel_index(&mut self) -> Result<KernelIndex, Diagnostic> {
        let sp = self.peek().span;
        let mut names = vec![self.parse_ident()?];
        while self.at(TokenKind::Comma) {
            self.bump();
            names.push(self.parse_ident()?);
        }
        self.expect(TokenKind::In, "expected `in` after kernel indices")?;
        let ty = self.parse_type()?;
        let shape = match ty {
            Type::Tensor { .. } => KernelShape::Type(ty),
            Type::Named { name, .. } => KernelShape::Binding(name),
            other => {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    format!("expected tensor shape in kernel index, got `{other:?}`"),
                    sp,
                ))
            }
        };
        Ok(KernelIndex {
            names,
            shape,
            span: sp,
        })
    }

    fn parse_to(&mut self) -> Result<Expr, Diagnostic> {
        let sp = self.bump().span;
        let place = self.parse_place()?;
        let expr = self.parse_unary()?;
        Ok(Expr::To {
            place,
            expr: Box::new(expr),
            span: sp,
        })
    }

    fn parse_match(&mut self) -> Result<Expr, Diagnostic> {
        let sp = self.bump().span;
        let scrutinee = self.parse_expr()?;
        self.expect(TokenKind::Newline, "expected newline after match")?;
        self.expect(TokenKind::Indent, "expected match arms")?;
        let mut arms = Vec::new();
        while !self.at(TokenKind::Dedent) {
            let arm_sp = self.peek().span;
            let pattern = self.parse_pattern()?;
            self.expect(TokenKind::FatArrow, "expected =>")?;
            let body = if self.at(TokenKind::Newline) {
                self.bump();
                self.skip_newlines();
                if self.at(TokenKind::Indent) {
                    self.bump();
                    let block = self.parse_block_inner()?;
                    if self.at(TokenKind::Dedent) {
                        self.bump();
                    }
                    self.skip_newlines();
                    Expr::Block(block)
                } else {
                    return Err(Diagnostic::new(
                        ErrorCode::EParse,
                        "expected indented match arm body",
                        self.peek().span,
                    ));
                }
            } else {
                self.parse_expr()?
            };
            arms.push(MatchArm {
                pattern,
                body,
                span: arm_sp,
            });
            self.skip_newlines();
        }
        self.expect(TokenKind::Dedent, "expected dedent")?;
        Ok(Expr::Match {
            scrutinee: Box::new(scrutinee),
            arms,
            span: sp,
        })
    }

    fn parse_indented_body(&mut self, after_nl: &str, after_indent: &str) -> Result<Block, Diagnostic> {
        self.expect(TokenKind::Newline, after_nl)?;
        self.expect(TokenKind::Indent, after_indent)?;
        let block = self.parse_block_inner()?;
        if self.at(TokenKind::Dedent) {
            self.bump();
        }
        self.skip_newlines();
        Ok(block)
    }

    fn parse_if(&mut self) -> Result<Expr, Diagnostic> {
        let sp = self.bump().span;
        let cond = self.parse_expr()?;
        let then_block = self.parse_indented_body(
            "expected newline after if condition",
            "expected indented if body",
        )?;
        let mut elsifs = Vec::new();
        while self.at(TokenKind::Elsif) {
            let arm_sp = self.bump().span;
            let arm_cond = self.parse_expr()?;
            let body = self.parse_indented_body(
                "expected newline after elsif condition",
                "expected indented elsif body",
            )?;
            elsifs.push(Elsif {
                cond: arm_cond,
                body,
                span: arm_sp,
            });
        }
        let else_block = if self.at(TokenKind::Else) {
            self.bump();
            Some(self.parse_indented_body(
                "expected newline after else",
                "expected indented else body",
            )?)
        } else {
            None
        };
        Ok(Expr::If {
            cond: Box::new(cond),
            then_block,
            elsifs,
            else_block,
            span: sp,
        })
    }

    fn parse_pattern(&mut self) -> Result<Pattern, Diagnostic> {
        match self.peek().kind.clone() {
            TokenKind::Ident(n) if n == "_" => {
                let sp = self.bump().span;
                Ok(Pattern::Wild(sp))
            }
            TokenKind::Ident(_) => {
                let sp = self.peek().span;
                let name = self.parse_ident()?;
                if self.at(TokenKind::Dot) {
                    self.bump();
                    let member = self.parse_ident()?;
                    if !self.at(TokenKind::LParen) {
                        // `Enum.Variant` without payload
                        return Ok(Pattern::Variant {
                            qual: Some(name),
                            name: member,
                            args: Vec::new(),
                            span: sp,
                        });
                    }
                    self.bump();
                    let mut args = Vec::new();
                    if !self.at(TokenKind::RParen) {
                        loop {
                            args.push(self.parse_pattern()?);
                            if self.at(TokenKind::Comma) {
                                self.bump();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(TokenKind::RParen, "expected ) in pattern")?;
                    Ok(Pattern::Variant {
                        qual: Some(name),
                        name: member,
                        args,
                        span: sp,
                    })
                } else if self.at(TokenKind::LParen) {
                    self.bump();
                    let mut args = Vec::new();
                    if !self.at(TokenKind::RParen) {
                        loop {
                            args.push(self.parse_pattern()?);
                            if self.at(TokenKind::Comma) {
                                self.bump();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(TokenKind::RParen, "expected ) in pattern")?;
                    Ok(Pattern::Variant {
                        qual: None,
                        name,
                        args,
                        span: sp,
                    })
                } else {
                    Ok(Pattern::Ident(name, sp))
                }
            }
            TokenKind::Int(n) => {
                let sp = self.bump().span;
                Ok(Pattern::Int(n, sp))
            }
            TokenKind::String(s) => {
                let sp = self.bump().span;
                Ok(Pattern::Str(s, sp))
            }
            TokenKind::RegexString(s) => {
                let sp = self.bump().span;
                Ok(Pattern::Regex(s, sp))
            }
            TokenKind::Symbol(s) => {
                let sp = self.bump().span;
                Ok(Pattern::Symbol(s, sp))
            }
            TokenKind::DupString(_) | TokenKind::FString(_) => Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected pattern",
                self.peek().span,
            )),
            _ => Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected pattern",
                self.peek().span,
            )),
        }
    }

    fn parse_ident(&mut self) -> Result<String, Diagnostic> {
        match self.bump().kind {
            TokenKind::Ident(n) => Ok(n),
            _ => Err(Diagnostic::new(
                ErrorCode::EParse,
                "expected identifier",
                self.peek().span,
            )),
        }
    }

    /// `path → path "." IDENT | IDENT | STRING`
    fn parse_import_path(&mut self) -> Result<String, Diagnostic> {
        if let TokenKind::String(_) = &self.peek().kind {
            return match self.bump().kind {
                TokenKind::String(s) => Ok(s),
                _ => unreachable!(),
            };
        }
        let mut path = self.parse_ident()?;
        while self.at(TokenKind::Dot) {
            self.bump();
            path.push('.');
            path.push_str(&self.parse_ident()?);
        }
        Ok(path)
    }

    /// `type_arg → type | INT | "?"`
    fn parse_type_arg(&mut self) -> Result<TypeArg, Diagnostic> {
        if let TokenKind::Int(n) = self.peek().kind {
            let at = self.bump().span;
            if n < 0 {
                return Err(Diagnostic::new(ErrorCode::EParse, "expected nonnegative constant argument", at));
            }
            return Ok(TypeArg::Dim(Dim::Static(n as u64)));
        }
        if self.at(TokenKind::Question) {
            self.bump();
            return Ok(TypeArg::Dim(Dim::Dynamic));
        }
        Ok(TypeArg::Type(self.parse_type()?))
    }
}

fn is_lvalue(e: &Expr) -> bool {
    if matches!(e, Expr::Call { func, args, .. }
        if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)) {
        return true;
    }
    matches!(
        e,
        Expr::Ident { .. }
            | Expr::Field { .. }
            | Expr::Unary {
                op: UnOp::Deref,
                ..
            }
    )
}

fn plain_string_literal_expr(s: String, sp: Span) -> Result<Expr, Diagnostic> {
    Ok(Expr::String {
        value: s,
        parts: Vec::new(),
        span: sp,
    })
}

fn fstring_literal_expr(s: String, sp: Span) -> Result<Expr, Diagnostic> {
    let parts = split_fstring_interpolation(&s, sp)?;
    let value = if parts.is_empty() { s.clone() } else { s };
    Ok(Expr::String {
        value,
        parts,
        span: sp,
    })
}

fn split_fstring_interpolation(s: &str, span: Span) -> Result<Vec<StringPart>, Diagnostic> {
    if !s.contains('#') {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    let mut lit = String::new();
    let mut chars = s.chars().peekable();
    let mut saw_interp = false;
    while let Some(c) = chars.next() {
        if c == '#' {
            if chars.peek() == Some(&'#') {
                chars.next();
                if chars.peek() == Some(&'{') {
                    chars.next();
                    lit.push('#');
                    lit.push('{');
                    continue;
                }
                lit.push('#');
                continue;
            }
            if chars.peek() != Some(&'{') {
                lit.push('#');
                continue;
            }
            chars.next(); // '{'
            if !lit.is_empty() {
                parts.push(StringPart::Lit(std::mem::take(&mut lit)));
            }
            let mut name = String::new();
            while let Some(&ch) = chars.peek() {
                if ch == '}' {
                    break;
                }
                name.push(chars.next().unwrap());
            }
            if chars.next() != Some('}') {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "unclosed interpolation in string",
                    span,
                ));
            }
            if name.is_empty()
                || !name
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphabetic() || c == '_')
                    .unwrap_or(false)
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(Diagnostic::new(
                    ErrorCode::EParse,
                    "interpolation must be a simple identifier",
                    span,
                ));
            }
            saw_interp = true;
            parts.push(StringPart::Interp(name));
        } else {
            lit.push(c);
        }
    }
    if !saw_interp {
        return Ok(Vec::new());
    }
    if !lit.is_empty() {
        parts.push(StringPart::Lit(lit));
    }
    Ok(parts)
}

fn token_eq(a: &TokenKind, b: &TokenKind) -> bool {
    use TokenKind::*;
    match (a, b) {
        (Ident(x), Ident(y)) | (Attr(x), Attr(y)) => x == y,
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => (x - y).abs() < f64::EPSILON,
        (String(x), String(y)) | (DupString(x), DupString(y)) | (FString(x), FString(y)) => x == y,
        (Eof, Eof) | (Newline, Newline) | (Indent, Indent) | (Dedent, Dedent) => true,
        (Fn, Fn)
        | (Let, Let)
        | (If, If)
        | (Elsif, Elsif)
        | (Else, Else)
        | (Match, Match)
        | (On, On)
        | (To, To)
        | (Kernel, Kernel)
        | (In, In)
        | (Return, Return)
        | (Break, Break)
        | (True, True)
        | (False, False)
        | (Import, Import)
        | (Try, Try)
        | (While, While)
        | (Struct, Struct)
        | (Enum, Enum)
        | (Frame, Frame)
        | (Parallel, Parallel)
        | (Cpu, Cpu)
        | (Gpu, Gpu)
        | (Tpu, Tpu)
        | (Arrow, Arrow)
        | (Bang, Bang)
        | (Comma, Comma)
        | (Colon, Colon)
        | (LParen, LParen)
        | (RParen, RParen)
        | (LBracket, LBracket)
        | (RBracket, RBracket)
        | (LBrace, LBrace)
        | (RBrace, RBrace)
        | (Question, Question)
        | (Dot, Dot)
        | (Eq, Eq)
        | (PlusEq, PlusEq)
        | (MinusEq, MinusEq)
        | (StarEq, StarEq)
        | (SlashEq, SlashEq)
        | (PercentEq, PercentEq)
        | (Plus, Plus)
        | (Minus, Minus)
        | (Star, Star)
        | (Slash, Slash)
        | (Percent, Percent)
        | (Amp, Amp)
        | (Tick, Tick)
        | (Pipe, Pipe)
        | (Caret, Caret)
        | (Shl, Shl)
        | (Shr, Shr)
        | (AmpAmp, AmpAmp)
        | (PipePipe, PipePipe)
        | (EqEq, EqEq)
        | (Ne, Ne)
        | (Lt, Lt)
        | (Le, Le)
        | (Gt, Gt)
        | (Ge, Ge)
        | (FatArrow, FatArrow)
        | (DotDot, DotDot)
        | (Ellipsis, Ellipsis)
        | (PipeEq, PipeEq) => true,
        _ => false,
    }
}

#[cfg(test)]
mod mapping_contract_parser_tests {
    use super::*;

    #[test]
    fn mapping_contracts_use_existing_generic_protocol_grammar() {
        let program = parse(include_str!("../std/collections/mapping.sal")).unwrap();
        let protocols: Vec<_> = program.items.iter().filter_map(|item| match item {
            Item::Protocol(p) => Some(p),
            _ => None,
        }).collect();
        assert_eq!(protocols.len(), 4);
        assert_eq!(protocols[0].name, "Mapping");
        assert_eq!(protocols[1].name, "MutableMapping");
        assert_eq!(protocols[2].name, "MappingBuilder");
        assert_eq!(protocols[3].name, "IterableMapping");
        assert!(protocols.iter().all(|p| p.type_params == vec!["K".to_string(), "V".to_string()]));
        assert!(protocols[2].methods.iter().any(|m| m.is_static && m.name == "build_empty"));
    }

    #[test]
    fn brace_tokens_are_distinct_group_delimiters() {
        assert!(token_eq(&TokenKind::LBrace, &TokenKind::LBrace));
        assert!(token_eq(&TokenKind::RBrace, &TokenKind::RBrace));
        assert!(!token_eq(&TokenKind::LBrace, &TokenKind::LBracket));
        assert!(!token_eq(&TokenKind::RBrace, &TokenKind::RBracket));
    }
}

#[cfg(test)]
mod mapping_literal_parser_tests {
    use super::*;

    fn literal(src: &str) -> Expr {
        let p = parse(&format!("fn main() -> Int\n    {src}\n")).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        *f.body.tail.clone().unwrap()
    }

    #[test]
    fn native_literal_keys_and_computed_keys() {
        let e = literal(r#"{port: 80, "timeout": 30, :ok: 200, [1]: "one", [key]: value, workers}"#);
        let Expr::Call { func, args, .. } = e else { panic!("expected literal") };
        assert!(matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_LITERAL));
        assert_eq!(args.len(), 12);
        assert!(matches!(&args[0], Expr::String { value, .. } if value == "port"));
        assert!(matches!(&args[4], Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "__symbol")));
        assert!(matches!(&args[6], Expr::Int { value: 1, .. }));
        assert!(matches!(&args[8], Expr::Ident { name, .. } if name == "key"));
        assert!(matches!(&args[10], Expr::String { value, .. } if value == "workers"));
        assert!(matches!(&args[11], Expr::Ident { name, .. } if name == "workers"));
    }

    #[test]
    fn empty_nested_and_multiline_literals() {
        assert!(matches!(literal("{}"), Expr::Call { args, .. } if args.is_empty()));
        assert!(matches!(literal("{\n        nested: {state: :ok},\n        other: {},\n    }"),
            Expr::Call { args, .. } if args.len() == 4));
    }

    #[test]
    fn bare_numeric_and_missing_separator_are_rejected() {
        for src in ["{1: 2}", "{[1] 2}", "{:ok}", "{name:}", "{name: 1 other: 2}"] {
            assert!(parse(&format!("fn main() -> Int\n    {src}\n")).is_err(), "{src}");
        }
    }
}

#[cfg(test)]
mod mapping_index_parser_tests {
    use super::*;
    fn body(src: &str) -> Block {
        let p = parse(&format!("fn main() -> Int\n    {src}\n")).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        f.body.clone()
    }
    #[test]
    fn subscript_and_subscript_assignment_are_distinct_from_generic_calls() {
        let b = body("d[key + 1] = 42\n    d[:ok]");
        assert!(matches!(&b.stmts[0], Stmt::Assign { target: Expr::Call { func, args, .. }, .. }
            if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)));
        assert!(matches!(b.tail.as_deref(), Some(Expr::Call { func, args, .. })
            if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)));
        let b = body("factory[Dict[String, Int]]()");
        assert!(matches!(b.tail.as_deref(), Some(Expr::Call { type_args, args, .. }) if type_args.len() == 1 && args.is_empty()));
    }
    #[test]
    fn chained_indexes_and_method_calls_parse() {
        let b = body("d[1][2].len()");
        assert!(matches!(b.tail.as_deref(), Some(Expr::Call { func, .. })
            if matches!(func.as_ref(), Expr::Field { field, .. } if field == "len")));
    }
}

#[cfg(test)]
mod mapping_operator_parser_tests {
    use super::*;
    #[test]
    fn membership_comparison_precedence_and_contextual_delete() {
        let p = parse("fn main() -> Bool\n    delete d.port\n    1 + 2 in d && 4 not in d\n").unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(&f.body.stmts[0], Stmt::Expr(Expr::Call { func, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_DELETE)));
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Binary { op: BinOp::And, left, right, .. })
            if matches!(left.as_ref(), Expr::Call { func, args, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_IN) && matches!(&args[0], Expr::Binary { op: BinOp::Add, .. }))
            && matches!(right.as_ref(), Expr::Call { func, .. } if matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_NOT_IN))));
    }
    #[test]
    fn old_delete_function_call_is_not_prefix_sugar() {
        let p = parse("fn main() -> Int\n    delete(1)\n").unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Call { func, .. })
            if matches!(func.as_ref(), Expr::Ident { name, .. } if name == "delete")));
    }
}

#[cfg(test)]
mod compound_mapping_parser_tests {
    use super::*;
    #[test]
    fn arithmetic_compound_assignments_keep_one_target() {
        let p = parse("fn main() -> Int\n    d[key()] += 2\n    d.port *= 3\n    d.port\n").unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        assert_eq!(f.body.stmts.len(), 2);
        for (i, op) in ["+=", "*="].iter().enumerate() {
            assert!(matches!(&f.body.stmts[i], Stmt::Expr(Expr::Call { func, args, .. })
                if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. }
                    if compound_op(name).is_some_and(|(_, spelling)| spelling == *op))));
        }
    }
}

#[cfg(test)]
mod generic_bound_parser_tests {
    use super::*;

    fn declaration(source: &str) -> Result<(Vec<String>, Vec<GenericBound>), Diagnostic> {
        let mut p = Parser {
            tokens: crate::lexer::lex(source)?,
            pos: 0,
            group: 0,
            deprecated: None,
            array_const_params: None,
        };
        p.parse_type_parameter_declaration()
    }

    #[test]
    fn structured_bounds_keep_parameter_names_and_protocol_arguments() {
        let (params, bounds) = declaration("[K: Ord + Mapping[Int, String], V]").unwrap();
        assert_eq!(params, vec!["K", "V"]);
        assert_eq!(bounds.len(), 1);
        assert_eq!(bounds[0].parameter, "K");
        assert_eq!(bounds[0].protocols[0].name, "Ord");
        assert_eq!(bounds[0].protocols[1].args.len(), 2);
    }

    #[test]
    fn rejects_invalid_bound_lists() {
        assert!(declaration("[K: Ord + Ord]").is_err());
        assert!(declaration("[K: Ord, K]").is_err());
        assert!(declaration("[K: Ord + ]").is_err());
        assert!(declaration("['a: Ord]").is_err());
    }

    #[test]
    fn bounds_fail_closed_until_semantic_enforcement() {
        assert!(parse("fn f[T: Ord](x: T) -> Int\n    42\n").is_ok());
        assert!(parse("struct Store[K: Ord, V]\n    key: K\n    value: V\n").is_ok());
        assert!(parse("fn f[T](x: T) -> Int\n    42\n").is_ok());
    }
}

#[cfg(test)]
mod generic_bound_declaration_tests {
    use super::*;
    #[test]
    fn tooling_preserves_bounds_on_declarations() {
        let p = parse_with_generic_bounds("struct Store[K: Ord, V]\n    key: K\n    value: V\nfn f[T: Ord + Clone](x: T) -> Int\n    42\n").unwrap();
        let Item::Struct(s) = &p.items[0] else { panic!("struct") };
        assert_eq!(s.generic_bounds[0].parameter, "K");
        let Item::Fn(f) = &p.items[1] else { panic!("function") };
        assert_eq!(f.signature().generic_bounds, f.generic_bounds);
        assert_eq!(f.generic_bounds[0].protocols.len(), 2);
        let formatted = crate::fmt::format_program(&p);
        assert!(formatted.contains("Store[K: Ord, V]"));
        assert!(formatted.contains("f[T: Ord + Clone]"));
        assert!(parse_with_generic_bounds(&formatted).is_ok());
        assert!(parse(&formatted).is_ok());
    }
}

#[cfg(test)]
mod qualified_protocol_claim_tests {
    use super::*;
    #[test]
    fn qualified_claims_preserve_source_name_and_arguments() {
        let p = parse_with_generic_bounds("struct Store impl maps.Mapping[Int, String]\n    key: Int\nfn check[T: maps.Ord](x: &T) -> Int\n    0\n").unwrap();
        let Item::Struct(s) = &p.items[0] else { panic!("struct") };
        assert_eq!(s.protocols[0].name, "maps.Mapping");
        assert_eq!(s.protocols[0].args.len(), 2);
        let Item::Fn(f) = &p.items[1] else { panic!("fn") };
        assert_eq!(f.generic_bounds[0].protocols[0].name, "maps.Ord");
    }
}

#[cfg(test)]
mod borrow_after_block_tests {
    use super::*;
    #[test]
    fn borrow_after_if_is_a_separate_tail_expression() {
        let p = parse("fn read(x: &Int, missing: Bool) -> &Int\n    if missing\n        return x\n    &*x\n").unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("fn") };
        assert!(matches!(f.body.stmts.as_slice(), [Stmt::Expr(Expr::If { .. })]));
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Unary { op: UnOp::Ref, .. })));
    }
    #[test]
    fn ordinary_bitwise_and_is_unchanged() {
        let p = parse("fn mask(x: Int) -> Int\n    x & 7\n").unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("fn") };
        assert!(matches!(f.body.tail.as_deref(), Some(Expr::Binary { op: BinOp::Band, .. })));
    }
}

#[cfg(test)]
mod sequence_literal_parser_tests {
    use super::*;

    fn literal(src: &str) -> Expr {
        let p = parse(&format!("fn main() -> Int\n    {src}\n")).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("expected function") };
        *f.body.tail.clone().unwrap()
    }

    #[test]
    fn empty_nested_and_multiline() {
        assert!(matches!(literal("[]"), Expr::Call { func, args, .. }
            if args.is_empty() && matches!(func.as_ref(), Expr::Ident { name, .. } if name == SEQUENCE_LITERAL)));
        let Expr::Call { func, args, .. } = literal("[\n        [1, 2],\n        f(3),\n    ]")
            else { panic!("expected sequence literal") };
        assert!(matches!(func.as_ref(), Expr::Ident { name, .. } if name == SEQUENCE_LITERAL));
        assert_eq!(args.len(), 2);
        assert!(matches!(&args[0], Expr::Call { func, args, .. }
            if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == SEQUENCE_LITERAL)));
    }

    #[test]
    fn prefix_literal_does_not_change_postfix_brackets() {
        assert!(matches!(literal("[1, 2][0]"), Expr::Call { func, args, .. }
            if args.len() == 2 && matches!(func.as_ref(), Expr::Ident { name, .. } if name == MAPPING_INDEX)));
        assert!(matches!(literal("f[Int](1)"), Expr::Call { type_args, .. } if type_args.len() == 1));
    }

    #[test]
    fn malformed_sequences_are_rejected() {
        for src in ["[,]", "[1,,2]", "[1 2]", "[1,2"] {
            assert!(parse(&format!("fn main() -> Int\n    {src}\n")).is_err(), "{src}");
        }
    }
}

#[cfg(test)]
mod fixed_array_type_syntax_tests {
    use super::*;
    #[test]
    fn typed_length_and_round_trip() {
        let a = parse_fixed_array_type("Array[List[Int], 0004]").unwrap();
        assert_eq!(a.length, 4);
        assert!(matches!(a.element.as_ref(), Type::Named { name, args, .. }
            if name == "List" && args.len() == 1));
        assert_eq!(a.to_source(), "Array[List[Int], 4]");
        let b = parse_fixed_array_type(&a.to_source()).unwrap();
        assert_eq!(b.length, 4);
        assert_eq!(crate::fmt::type_text(&b.element), crate::fmt::type_text(&a.element));
        assert!(a.check_literal_count(4).is_ok());
        assert!(a.check_literal_count(3).is_err());
        assert_eq!(a.checked_layout(24, 8, i64::MAX as u64).unwrap().size, 96);
    }

    #[test]
    fn empty_and_large_lengths_remain_exact() {
        let zero = parse_fixed_array_type("Array[Int, 0]").unwrap();
        assert!(zero.check_literal_count(0).is_ok());
        assert!(zero.check_literal_count(1).is_err());
        let max = parse_fixed_array_type("Array[Int, 9223372036854775807]").unwrap();
        assert_eq!(max.length, i64::MAX as u64);
        assert!(max.checked_layout(8, 8, i64::MAX as u64).is_none());
    }

    #[test]
    fn wrong_argument_kinds_and_malformed_syntax() {
        for text in ["Array[Int]", "Array[4, Int]", "Array[Int, ?]", "Array[Int, -1]",
            "Array[Int, N]", "Array[Int, 1 + 2]", "Array[Int, 4, 5]", "Array[Int,,4]",
            "Array[Int, 9223372036854775808]", "Array[Int, 4] extra", "List[Int, 4]"] {
            assert!(parse_fixed_array_type(text).is_err(), "{text}");
        }
        let a = parse_fixed_array_type("Array[\n    Dict[Int, String],\n    2\n]").unwrap();
        assert_eq!(a.length, 2);
    }
}

#[cfg(test)]
mod array_ast_integration_tests {
    use super::*;
    #[test]
    fn nested_arrays_keep_each_length() {
        let a = parse_fixed_array_type("Array[Array[Int, 3], 2]").unwrap();
        assert_eq!(a.to_source(), "Array[Array[Int, 3], 2]");
        assert!(matches!(a.element.as_ref(), Type::Array(inner)
            if inner.length == FixedArrayLength::Literal(3)));
        let t = parse_fixed_array_template("Array[Array[T, M], N]", &["M".into(), "N".into()]).unwrap();
        let int = *parse_fixed_array_type("Array[Int, 0]").unwrap().element;
        let resolved = crate::specialize::instantiate_fixed_array(&t,
            &std::collections::HashMap::from([("T".into(), int)]),
            &std::collections::HashMap::from([("M".into(), 3), ("N".into(), 2)])).unwrap();
        assert_eq!(resolved.to_source(), "Array[Array[Int, 3], 2]");
    }

    #[test]
    fn program_tooling_round_trips_array_types_without_enabling_execution() {
        let source = "fn f(x: &Array[Int, 4]) -> Int\n    0\n";
        let p = parse_with_array_types(source, &[]).unwrap();
        let Item::Fn(f) = &p.items[0] else { panic!("function") };
        assert!(matches!(&f.params[0].ty, Type::Ref { inner, .. }
            if matches!(inner.as_ref(), Type::Array(a) if a.length == FixedArrayLength::Literal(4))));
        let formatted = crate::fmt::format_program(&p);
        assert!(formatted.contains("Array[Int, 4]"));
        assert!(parse_with_array_types(&formatted, &[]).is_ok());
        assert!(parse(source).is_err());
    }
}
