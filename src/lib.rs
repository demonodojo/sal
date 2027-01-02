pub mod ast;
pub mod local_arrays;
pub mod attrs;
pub mod block_copy;
pub mod borrowck;
pub mod move_flow;
pub mod compile;
pub mod consteval;
pub mod symbols;
pub mod deprecation;
pub mod device;
pub mod diag;
pub mod drops;
pub mod effects;
/// `match` covers every value of its scrutinee.
mod exhaustive;
pub mod eval_order;
pub mod fmt;
pub mod fuse;
pub mod incremental;
pub mod install;
pub mod interp;
pub mod ref_choice;
pub mod reflect;
pub mod inline_for;
pub mod loops;
pub mod for_loops;
pub mod comprehensions;
pub mod threads;
pub mod infer;
pub mod methods;
mod mapping_literals;
mod mapping_access;
pub mod modules;
mod names;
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
pub mod shadow;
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
