pub mod ast;
pub mod attrs;
pub mod borrowck;
pub mod capabilities;
pub mod security_requirements;
pub mod security_graph;
pub mod security_audit;
pub mod security_intrinsics;
pub mod security_scan;
pub mod security_policy;
pub mod security_lock;
pub mod security_scopes;
pub mod security_provenance;
pub mod security_boundary;
pub mod security_effects;
pub mod compile;
pub mod consteval;
pub mod symbols;
pub mod deprecation;
pub mod device;
pub mod diag;
pub mod drops;
pub mod effects;
pub mod fmt;
pub mod fuse;
pub mod incremental;
pub mod interp;
pub mod reflect;
pub mod inline_for;
pub mod loops;
pub mod for_loops;
pub mod threads;
pub mod infer;
pub mod methods;
pub mod modules;
pub mod ir;
pub mod layout;
pub mod lexer;
pub mod llvm;
pub mod ownership;
pub mod packages;
pub mod protocols;
pub mod parser;
pub mod qualify;
pub mod rust_link;
pub mod scalarize;
pub mod span;
pub mod specialize;
pub mod som_export;
pub mod string_expr;
pub mod typed;

pub use compile::{
    compile_file, compile_program, compile_source, device_toolchain_present, CompileArtifacts,
    CompileOptions,
};

pub mod target;
