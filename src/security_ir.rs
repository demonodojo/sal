//! Independent, deliberately small post-lowering executable gate.
//! The AST verifier cannot establish that lowering or fusion introduced no
//! privileged operations. Until the runtime bridge exists, admit only the
//! scalar IR subset below. This is not a verifier of final machine code.
use crate::diag::{Diagnostic, ErrorCode};
use crate::ir::{IrInst, IrModule};
use std::collections::{BTreeMap, BTreeSet};
use crate::capabilities::{Capability, CapabilitySet};

/// Only constructed from compiler-validated lexical declarations.
#[derive(Default)]
pub(crate) struct RuntimeAuthority(BTreeMap<String, CapabilitySet>);

impl RuntimeAuthority {
    pub(crate) fn grant(&mut self, symbol: &str, cap: Capability) {
        self.0.entry(symbol.to_owned()).or_default().insert(cap);
    }
    pub(crate) fn allows(&self, symbol: &str, cap: Capability) -> bool {
        self.0.get(symbol).is_some_and(|caps| caps.contains(cap))
    }
    pub(crate) fn needs(&self, cap: Capability) -> bool {
        self.0.values().any(|caps| caps.contains(cap))
    }
}

pub(crate) fn verify(ir: &IrModule, source_functions: &BTreeSet<&str>, authority: &RuntimeAuthority)
    -> Result<(), Vec<Diagnostic>>
{
    let mut errors = Vec::new();
    let mut seen = BTreeSet::new();
    if !ir.extern_fns.is_empty() || !ir.any_vtables.is_empty() {
        errors.push(denied("module", "native declarations or dynamic dispatch"));
    }
    for f in &ir.functions {
        if !seen.insert(f.name.as_str()) || !source_functions.contains(f.name.as_str())
            || reserved_symbol(&f.name) {
            errors.push(denied(&f.name, "unknown, duplicate or reserved function identity"));
        }
        if !f.regions.is_empty() || !f.host_literals.is_empty() || !f.dim_params.is_empty() {
            errors.push(denied(&f.name, "tensor or device execution"));
        }
        verify_block(&f.name, &f.instructions, source_functions, authority, &mut errors);
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

fn reserved_symbol(name: &str) -> bool {
    name.starts_with("sal_") || name.starts_with("llvm.") || name.starts_with("__")
        || matches!(name, "_start" | "_init" | "_fini")
}

fn denied(owner: &str, operation: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::EEffect,
        format!("{owner}: restricted IR denies {operation}"), Default::default())
}

fn verify_block(owner: &str, instructions: &[IrInst], source_functions: &BTreeSet<&str>,
    authority: &RuntimeAuthority, errors: &mut Vec<Diagnostic>)
{
    for instruction in instructions {
        match instruction {
            IrInst::ConstInt { .. } | IrInst::ConstFloat { .. } | IrInst::Return { .. } => {}
            IrInst::Binary { op, .. } if matches!(op.as_str(),
                "+" | "-" | "*" | "/" | "%" | "==" | "!=" | "<" | "<=" | ">" | ">=" |
                "&&" | "||" | "&" | "|" | "^" | "<<" | ">>") => {}
            IrInst::Call { func, args, .. } if func == "sal_now_ns"
                && args.is_empty() && authority.allows(owner, Capability::Clock) => {}
            IrInst::Call { func, args, .. } if func == "sal_print_i64"
                && args.len() == 1 && authority.allows(owner, Capability::StdioWrite) => {}
            IrInst::Call { func, .. } if source_functions.contains(func.as_str())
                && !reserved_symbol(func)
                && !crate::infer::is_runtime_builtin(func)
                && crate::security_intrinsics::known_builtin_capabilities(func).is_none() => {}
            IrInst::Call { func, .. } => errors.push(denied(owner, &format!("call to {func}"))),
            IrInst::If { then_body, else_body, .. } => {
                verify_block(owner, then_body, source_functions, authority, errors);
                verify_block(owner, else_body, source_functions, authority, errors);
            }
            IrInst::While { cond_insts, body, .. } => {
                verify_block(owner, cond_insts, source_functions, authority, errors);
                verify_block(owner, body, source_functions, authority, errors);
            }
            IrInst::Switch { arms, default_body, .. } => {
                for arm in arms { verify_block(owner, &arm.body, source_functions, authority, errors); }
                verify_block(owner, default_body, source_functions, authority, errors);
            }
            // New IR variants must be reviewed before admission.
            _ => errors.push(denied(owner, "unclassified instruction")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_permission_belongs_to_defining_function() {
        let functions = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::Clock);
        let body = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec![] }];
        let mut errors = Vec::new();
        verify_block("main", &body, &functions, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 1);
        let invalid = [IrInst::Call { dest: Some("t".into()), func: "sal_now_ns".into(), args: vec!["x".into()] }];
        verify_block("main", &invalid, &functions, &allowed, &mut errors);
        assert_eq!(errors.len(), 2);
    }
    #[test]
    fn integer_output_does_not_authorize_pointer_output_or_other_modules() {
        let known = BTreeSet::from(["main", "library"]);
        let mut allowed = RuntimeAuthority::default();
        allowed.grant("main", Capability::StdioWrite);
        let mut errors = Vec::new();
        let body = [IrInst::Call { dest: None, func: "sal_print_i64".into(), args: vec!["x".into()] }];
        verify_block("main", &body, &known, &allowed, &mut errors);
        assert!(errors.is_empty());
        verify_block("library", &body, &known, &allowed, &mut errors);
        for func in ["sal_print", "sal_print_str", "sal_eprint_str"] {
            verify_block("main", &[IrInst::Call { dest: None, func: func.into(), args: vec!["x".into()] }],
                &known, &allowed, &mut errors);
        }
        assert_eq!(errors.len(), 4);
    }
    #[test]
    fn rejects_native_call_hidden_in_nested_control_flow() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        let body = vec![IrInst::While {
            cond_insts: vec![], cond: "c".into(), carried: vec![],
            body: vec![IrInst::Call { dest: None, func: "sal_read_file".into(), args: vec![] }],
        }];
        verify_block("main", &body, &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.iter().any(|e| e.message.contains("sal_read_file")));
    }
    #[test]
    fn accepts_scalar_and_known_direct_call() {
        let known = BTreeSet::from(["main", "helper"]);
        let mut errors = Vec::new();
        verify_block("main", &[
            IrInst::ConstInt { dest: "v".into(), value: 42 },
            IrInst::Call { dest: Some("r".into()), func: "helper".into(), args: vec!["v".into()] },
            IrInst::Return { value: "r".into() },
        ], &known, &RuntimeAuthority::default(), &mut errors);
        assert!(errors.is_empty());
    }
    #[test]
    fn rejects_entry_and_internal_symbols_as_user_calls() {
        for name in ["_start", "_init", "__stack_chk_fail", "llvm.trap"] {
            let mut errors = Vec::new();
            verify_block("main", &[IrInst::Call { dest: None, func: name.into(), args: vec![] }],
                &BTreeSet::from([name]), &RuntimeAuthority::default(), &mut errors);
            assert!(!errors.is_empty(), "{name}");
        }
    }
    #[test]
    fn rejects_reserved_symbol_even_if_present_in_source() {
        let mut errors = Vec::new();
        verify_block("main", &[IrInst::Call { dest: None, func: "sal_syscall".into(), args: vec![] }],
            &BTreeSet::from(["sal_syscall"]), &RuntimeAuthority::default(), &mut errors);
        assert!(!errors.is_empty());
    }
}
