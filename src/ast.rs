use serde::{Deserialize, Serialize};

use crate::span::Span;

pub const AST_SCHEMA_VERSION: u32 = 11;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Program {
    pub schema_version: u32,
    pub items: Vec<Item>,
    /// Legacy field for old JSON; the parser leaves this empty and emits
    /// `Item::Struct` / `Item::Enum` in `items` instead.
    #[serde(default)]
    pub type_defs: Vec<TypeDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Item {
    Fn(FnDef),
    Import(Import),
    Struct(StructDef),
    Enum(EnumDef),
    Frame(FrameDef),
    Protocol(ProtocolDef),
    Impl(ImplDef),
    /// `NOMBRE = expr` at module scope. `ty` is `None` when the source omits it.
    Const(ConstDef),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImplDef {
    pub target: Type,
    pub protocols: Vec<ProtocolClaim>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConstDef {
    pub name: String,
    #[serde(default)]
    pub ty: Option<Type>,
    pub value: Expr,
    #[serde(default)]
    pub deprecated: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ColumnElem {
    F32,
    F16,
    BF16,
    I8,
    String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FrameColumn {
    pub name: String,
    pub elem: ColumnElem,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FrameDef {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    pub columns: Vec<FrameColumn>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Import {
    pub path: String,
    #[serde(default)]
    pub alias: Option<String>,
    pub span: Span,
}

/// How a `method`-family item is called. `Method` is the default (and what a
/// plain `fn` carries); `Static` and `Init` have no `self` and are called as
/// `T.name(…)` / `T.new(…)`. The kind outlives desugaring so that inference
/// can tell a static `T__name` from an instance method.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MethodKind {
    #[default]
    Method,
    Static,
    Init,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FnDef {
    pub name: String,
    /// `Some(T)` for `method T.name(...)`: `desugar_method_defs` renames the
    /// fn to `T__name` and inserts the receiver (by default `self: &T`) first.
    #[serde(default)]
    pub receiver: Option<String>,
    /// Mode of the receiver: shared by default, explicit value or exclusive borrow.
    #[serde(default)]
    pub self_mode: ParamMode,
    /// `0` by value, `1` for `&self`, `2` for `&mut self`.
    #[serde(default)]
    pub self_ref: u8,
    #[serde(default)]
    pub method_kind: MethodKind,
    #[serde(default)]
    pub type_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generic_bounds: Vec<GenericBound>,
    pub params: Vec<Param>,
    pub ret: Type,
    pub effects: Vec<Effect>,
    pub body: Block,
    #[serde(default)]
    pub no_heap: bool,
    /// `@arena`: host heap during the call comes from pages discarded on return.
    #[serde(default)]
    pub arena: bool,
    /// `@deprecated("…")`: the message of the `W_DEPRECATED` warning at each use.
    #[serde(default)]
    pub deprecated: Option<String>,
    /// `extern fn` (SPEC «Enlace con Rust»): the link symbol, the name as written. The body is
    /// empty and the fn is defined in a Rust crate; qualification may rename `name`, never this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extern_sym: Option<String>,
    pub span: Span,
}

impl FnDef {
    /// Whether this is an `extern fn` (no body; defined in Rust).
    pub fn is_extern(&self) -> bool {
        self.extern_sym.is_some()
    }

    /// The fn with an empty body (same span): what a type environment needs to check calls.
    /// Copying it does not copy the body, which a module graph would otherwise copy into the
    /// environment of every module that sees the fn.
    pub fn signature(&self) -> FnDef {
        FnDef {
            name: self.name.clone(),
            receiver: self.receiver.clone(),
            self_mode: self.self_mode,
            self_ref: self.self_ref,
            method_kind: self.method_kind,
            type_params: self.type_params.clone(),
            generic_bounds: self.generic_bounds.clone(),
            params: self.params.clone(),
            ret: self.ret.clone(),
            effects: self.effects.clone(),
            body: Block { stmts: Vec::new(), tail: None, span: self.body.span },
            no_heap: self.no_heap,
            arena: self.arena,
            deprecated: self.deprecated.clone(),
            extern_sym: self.extern_sym.clone(),
            span: self.span,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Param {
    pub name: String,
    pub ty: Type,
    pub mode: ParamMode,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ParamMode {
    #[default]
    Inferred,
    Borrow,
    Take,
    Keep,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Effect {
    Io,
    Alloc,
    Panic,
    Gpu,
    Tpu,
}

/// Argumento entre corchetes de una llamada. No es un tipo: un eje no se
/// guarda como `Type::Named` con el número por nombre.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum TypeArg {
    Type(Type),
    Dim(Dim),
}

/// The length belongs to the constant namespace, independently of type
/// parameters. A parameter is resolved only by a constant substitution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FixedArrayLength {
    Literal(u64),
    Parameter(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FixedArrayTemplate {
    pub element: Box<Type>,
    pub length: FixedArrayLength,
    pub span: Span,
}

impl FixedArrayTemplate {
    pub fn from_args(args: &[TypeArg], const_params: &[String], span: Span) -> Result<Self, crate::diag::Diagnostic> {
        use crate::diag::{Diagnostic, ErrorCode};
        let [TypeArg::Type(element), length] = args else {
            return Err(Diagnostic::new(ErrorCode::EType, "Array requires a type and a constant length", span));
        };
        let length = match length {
            TypeArg::Dim(Dim::Static(n)) if *n <= i64::MAX as u64 => FixedArrayLength::Literal(*n),
            TypeArg::Type(Type::Named { name, args, .. })
                if args.is_empty() && const_params.iter().any(|p| p == name) =>
                    FixedArrayLength::Parameter(name.clone()),
            _ => return Err(Diagnostic::new(ErrorCode::EType,
                "Array length must be a nonnegative Int literal or a declared constant parameter", span)),
        };
        Ok(Self { element: Box::new(element.clone()), length, span })
    }

    pub fn to_source(&self) -> String {
        let length = match &self.length {
            FixedArrayLength::Literal(n) => n.to_string(),
            FixedArrayLength::Parameter(name) => name.clone(),
        };
        format!("Array[{}, {}]", crate::fmt::type_text(&self.element), length)
    }
}

/// Parsed fixed-array type syntax. Kept separate from the executable
/// Type enum until all ownership/layout/backend consumers support it.
/// The length is a value, never a nominal type name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FixedArrayType {
    pub element: Box<Type>,
    pub length: u64,
    pub span: Span,
}

impl FixedArrayType {
    /// Resolve the two kinds of argument independently. Dynamic dimensions
    /// and type-valued lengths are not concrete fixed-array lengths.
    pub fn from_args(args: &[TypeArg], span: Span) -> Result<Self, crate::diag::Diagnostic> {
        use crate::diag::{Diagnostic, ErrorCode};
        let [TypeArg::Type(element), TypeArg::Dim(Dim::Static(length))] = args else {
            return Err(Diagnostic::new(ErrorCode::EType,
                "Array requires an element type and a nonnegative constant Int length", span));
        };
        if *length > i64::MAX as u64 {
            return Err(Diagnostic::new(ErrorCode::EType, "Array length exceeds Int range", span));
        }
        Ok(Self { element: Box::new(element.clone()), length: *length, span })
    }

    pub fn check_literal_count(&self, count: usize) -> Result<(), crate::diag::Diagnostic> {
        if u64::try_from(count).ok() != Some(self.length) {
            return Err(crate::diag::Diagnostic::new(crate::diag::ErrorCode::EType,
                format!("Array length mismatch: expected {}, found {}", self.length, count), self.span));
        }
        Ok(())
    }

    pub fn checked_layout(&self, element_size: u64, element_align: u64, max_object_size: u64)
        -> Option<crate::layout::FixedArrayLayout> {
        crate::layout::fixed_array_layout(element_size, element_align, self.length, max_object_size)
    }

    pub fn to_source(&self) -> String {
        format!("Array[{}, {}]", crate::fmt::type_text(&self.element), self.length)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Type {
    /// Inline homogeneous aggregate; currently tooling-only.
    Array(FixedArrayTemplate),
    Named {
        name: String,
        args: Vec<Type>,
        span: Span,
    },
    Qualified {
        qual: String,
        name: String,
        args: Vec<Type>,
        span: Span,
    },
    Tensor {
        elem: TensorElem,
        dims: Vec<Dim>,
        place: Place,
        span: Span,
    },
    Fn {
        params: Vec<Type>,
        ret: Box<Type>,
        effects: Vec<Effect>,
        span: Span,
    },
    /// `&T` or `&mut T`. `lifetime` is `Some("a")` for `&'a T`, `None` before elision.
    Ref {
        mutable: bool,
        lifetime: Option<String>,
        inner: Box<Type>,
        span: Span,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum TensorElem {
    F32,
    F16,
    BF16,
    I8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Dim {
    Static(u64),
    Dynamic,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Cpu,
    Gpu,
    Tpu,
    Param(String),
}

/// Coordinate grid for `on gpu kernel`: names bind to `Int` over the tensor shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KernelIndex {
    pub names: Vec<String>,
    pub shape: KernelShape,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum KernelShape {
    Type(Type),
    Binding(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Stmt {
    Let {
        name: String,
        ty: Option<Type>,
        init: Expr,
        #[serde(default)]
        frozen: bool,
        #[serde(default)]
        stack: bool,
        span: Span,
    },
    Expr(Expr),
    Assign {
        target: Expr,
        value: Expr,
        span: Span,
    },
    Return {
        value: Option<Expr>,
        span: Span,
    },
    /// `break`: leaves the innermost `while`. Only valid as a statement of a
    /// loop body (also inside its `if`/`elsif`/`else` blocks); `loops::desugar_break`
    /// rewrites it before type checking, so later passes never see it.
    Break {
        span: Span,
    },
    /// `inline for var in Ty.fields` newline indent body: one copy of the body per field of the
    /// struct `Ty`. `inline_for::unroll_inline_for` unrolls it before type checking, so later
    /// passes never see it. Inside the body, `x.[var]` is an `Expr::Field` named `[var]`.
    InlineFor {
        var: String,
        ty: String,
        body: Block,
        span: Span,
    },
    /// `parallel` newline indent body: each line of the body (`f(a…)` or `x = f(a…)`) runs in a
    /// thread of its own, and all of them are joined at the end (SPEC «Hilos», `parallel`).
    /// `threads::desugar_thread_spawn` rewrites it before type checking, so later passes never
    /// see it.
    Parallel {
        body: Block,
        span: Span,
    },
    /// `for var in iter` newline indent body (SPEC «Bloque», `for`). `for_loops::desugar_for`
    /// rewrites it to a `while` before type checking, so later passes never see it. `span` goes
    /// from `for` to the end of the iterable; `var_span` is the variable's. `value` is the second
    /// variable of `for k, v in d.items()` (its name and span), only with that iterable.
    For {
        var: String,
        var_span: Span,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<(String, Span)>,
        iter: Box<ForIter>,
        body: Block,
        span: Span,
    },
    /// `while cond` newline indent body. The condition is evaluated each iteration.
    While {
        cond: Expr,
        body: Block,
        span: Span,
    },
}

/// What a `for` walks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ForIter {
    /// `a..b`: the `Int`s from `a` to `b - 1`.
    Range { start: Expr, end: Expr },
    /// `&xs`: the elements of a `List`, lent (the whole `&xs` expression).
    Ref(Expr),
    /// `xs`: the elements of a `List`, moved out of it.
    Value(Expr),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Expr {
    /// `()`, the only value of `Unit`.
    Unit {
        span: Span,
    },
    Int {
        value: i64,
        span: Span,
    },
    Float {
        value: f64,
        span: Span,
    },
    Bool {
        value: bool,
        span: Span,
    },
    String {
        value: String,
        /// Structured interpolation parts from `f"…"`; empty for plain `"…"`.
        #[serde(default)]
        parts: Vec<StringPart>,
        span: Span,
    },
    Ident {
        name: String,
        span: Span,
    },
    Call {
        func: Box<Expr>,
        /// `load[F32, 4, 4](path)`: `F32` es un tipo; `4` y `?` son dimensiones.
        type_args: Vec<TypeArg>,
        args: Vec<Expr>,
        span: Span,
    },
    /// Lambda expression. Lambdas are only accepted in call arguments.
    Lambda {
        params: Vec<String>,
        body: Box<Expr>,
        span: Span,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
        span: Span,
    },
    Block(Block),
    On {
        place: Place,
        kernel: bool,
        #[serde(default)]
        kernel_index: Option<Box<KernelIndex>>,
        body: Block,
        span: Span,
    },
    To {
        place: Place,
        expr: Box<Expr>,
        span: Span,
    },
    TensorLit {
        rows: Vec<Vec<Expr>>,
        span: Span,
    },
    Field {
        base: Box<Expr>,
        field: String,
        span: Span,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
    },
    If {
        cond: Box<Expr>,
        then_block: Block,
        /// Ramas `elsif`, en orden, al mismo nivel que este `if`.
        #[serde(default)]
        elsifs: Vec<Elsif>,
        #[serde(default)]
        else_block: Option<Block>,
        span: Span,
    },
    Try {
        expr: Box<Expr>,
        /// What the failing path releases before it returns, as a `return` there would: filled
        /// by the drops pass (SPEC «Liberación de locales»).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on_err: Vec<Stmt>,
        span: Span,
    },
}

/// Part of an interpolated string literal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StringPart {
    Lit(String),
    /// Simple `#{name}` interpolation (identifier only in this phase).
    Interp(String),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Band,
    Bxor,
    Bor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `&&`: solo sobre `Bool`; corta: el derecho no se evalúa si el izquierdo es `false`.
    And,
    /// `||`: solo sobre `Bool`; corta: el derecho no se evalúa si el izquierdo es `true`.
    Or,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    /// `&expr`
    Ref,
    /// `&mut expr`
    RefMut,
    /// `*expr`
    Deref,
}

/// Una rama `elsif cond` seguida de su suite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Elsif {
    pub cond: Expr,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Pattern {
    Wild(Span),
    Ident(String, Span),
    Int(i64, Span),
    /// Literal string pattern (exact match on `String` scrutinee).
    Str(String, Span),
    /// POSIX ERE in `r"…"` (predicate on `String` scrutinee).
    Regex(String, Span),
    /// `:nombre` (subplan 19): equality with that symbol, on a `Symbol` scrutinee.
    Symbol(String, Span),
    Variant {
        #[serde(default)]
        qual: Option<String>,
        name: String,
        args: Vec<Pattern>,
        span: Span,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum TypeDef {
    Struct(StructDef),
    Enum(EnumDef),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StructDef {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generic_bounds: Vec<GenericBound>,
    /// Lifetime parameters (`struct V['a]`), kept apart from the type parameters: a lifetime is
    /// not a type argument (SPEC «Memoria»).
    #[serde(default)]
    pub lifetimes: Vec<String>,
    /// Protocol names claimed in the header (`struct T impl P, Q`).
    #[serde(default)]
    pub protocols: Vec<ProtocolClaim>,
    pub fields: Vec<StructField>,
    #[serde(default)]
    pub layout_c: bool,
    /// `@deprecated("…")`: the message of the `W_DEPRECATED` warning at each use.
    #[serde(default)]
    pub deprecated: Option<String>,
    pub span: Span,
}

impl StructDef {
    /// `impl Drop` (SPEC «Memoria», subplan 20): releasing a value of this struct first runs
    /// its `method T.drop(&mut self)`.
    pub fn has_drop(&self) -> bool {
        self.protocols.iter().any(|c| c.name == DROP_PROTOCOL)
    }
}

/// The compiler's `Drop` protocol: not an item, so a type claims it without importing anything.
pub const DROP_PROTOCOL: &str = "Drop";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StructField {
    pub name: String,
    pub ty: Type,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnumDef {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    #[serde(default)]
    pub protocols: Vec<ProtocolClaim>,
    pub variants: Vec<EnumVariant>,
    /// `@deprecated("…")`: the message of the `W_DEPRECATED` warning at each use.
    #[serde(default)]
    pub deprecated: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnumVariant {
    pub name: String,
    pub fields: Vec<Type>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProtocolClaim {
    pub name: String,
    #[serde(default)]
    pub args: Vec<Type>,
    pub span: Span,
}

/// Bounds on a declaration parameter, separate from its substitution name.
/// Protocol arguments remain structured types for qualification and specialization.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GenericBound {
    pub parameter: String,
    pub protocols: Vec<ProtocolClaim>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProtocolDef {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    pub methods: Vec<ProtocolMethod>,
    pub span: Span,
}

/// Required signature or provided method body inside a `protocol`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProtocolMethod {
    pub name: String,
    #[serde(default)]
    pub type_params: Vec<String>,
    pub params: Vec<Param>,
    pub ret: Type,
    pub effects: Vec<Effect>,
    pub self_mode: ParamMode,
    /// `0` by value, `1` for `&self`, `2` for `&mut self`.
    #[serde(default)]
    pub self_ref: u8,
    #[serde(default)]
    pub body: Option<Block>,
    /// `static nombre(…)`: no `self`; called on the implementing type, never through `any[P]`.
    #[serde(default)]
    pub is_static: bool,
    pub span: Span,
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Unit { span }
            | Expr::Int { span, .. }
            | Expr::Float { span, .. }
            | Expr::Bool { span, .. }
            | Expr::String { span, .. }
            |             Expr::Ident { span, .. }
            | Expr::Call { span, .. }
            | Expr::Lambda { span, .. }
            | Expr::Binary { span, .. }
            | Expr::Unary { span, .. }
            | Expr::On { span, .. }
            | Expr::To { span, .. }
            | Expr::TensorLit { span, .. }
            | Expr::Field { span, .. }
            | Expr::Match { span, .. }
            | Expr::If { span, .. }
            | Expr::Try { span, .. } => *span,
            Expr::Block(b) => b.span,
        }
    }
}

impl Type {
    pub fn span(&self) -> Span {
        match self {
            Type::Array(array) => array.span,
            Type::Named { span, .. }
            | Type::Qualified { span, .. }
            | Type::Tensor { span, .. }
            | Type::Fn { span, .. }
            | Type::Ref { span, .. } => *span,
        }
    }
}
