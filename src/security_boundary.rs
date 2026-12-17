//! Conservative native boundary policy for the experimental strict checker.
//! Explicit permission is necessary but cannot make arbitrary native code safe.
use crate::capabilities::Capability;

pub fn requires_isolation(capability: Capability) -> bool {
    use Capability::*;
    matches!(capability, Ffi | UnsafeMemory | UnsafeSyscall | UnsafeAsm |
        DynamicLoad | ProcessSpawn | ProcessSignal | DeviceAccess)
}

pub fn check_native_boundary(capability: Capability) -> Result<(), String> {
    if requires_isolation(capability) {
        Err(format!("{} requires native isolation not yet supported", capability))
    } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_escape_paths_are_not_enabled_by_declaration() {
        for cap in Capability::ALL {
            if requires_isolation(cap) { assert!(check_native_boundary(cap).is_err()); }
        }
        assert!(check_native_boundary(Capability::FsRead).is_ok());
    }
}

/// Temporary fail-closed gate for executable restricted builds. A declaration
/// alone cannot authorize an operation whose generated runtime call is not
/// mediated. Keep audit/check available while the runtime bridge is developed.
pub fn verify_executable_boundary(graph: &crate::modules::ModuleGraph)
    -> Result<(), Vec<crate::diag::Diagnostic>>
{
    use crate::diag::{Diagnostic, ErrorCode};
    let mut errors = Vec::new();
    for module in &graph.order {
        for item in &module.program.items {
            if let crate::ast::Item::Fn(f) = item {
                if !scalar_signature(f) {
                    errors.push(Diagnostic::new(ErrorCode::EEffect,
                        format!("{}: {}: restricted executable requires scalar parameter and return types; opaque resource handles are not ordinary integers",
                            module.path.display(), f.name), f.span));
                }
            }
        }
        for cap in crate::security_scan::source_capabilities(&module.program).iter() {
            // Exact clock and scalar output calls are checked independently in IR.
            if matches!(cap, Capability::Clock | Capability::StdioWrite | Capability::FsMetadata | Capability::EnvRead | Capability::FsRead | Capability::FsWrite | Capability::NetConnect | Capability::NetListen) { continue; }
            errors.push(Diagnostic::new(ErrorCode::EEffect,
                format!("{}: executable restricted build denies {cap}: runtime mediation is not yet connected",
                    module.path.display()), Default::default()));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

/// The native scalar ABI currently represents all values as machine words.
/// Do not admit reference, aggregate, function, or resource-handle signatures
/// until their representations are independently verified.
fn scalar_signature(f: &crate::ast::FnDef) -> bool {
    fn scalar(ty: &crate::ast::Type) -> bool {
        matches!(ty, crate::ast::Type::Named { name, args, .. }
            if args.is_empty() && matches!(name.as_str(), "Int" | "Bool" | "I8" | "Float" | "Unit"))
    }
    !f.is_extern() && !f.arena && f.type_params.is_empty()
        && f.params.iter().all(|p| scalar(&p.ty))
        && scalar(&f.ret)
        && (f.name != "main" || f.params.is_empty())
}

#[cfg(test)]
mod scalar_tests {
    use super::*;
    #[test]
    fn native_signature_gate_refuses_non_scalar_abi() {
        for (src, allowed) in [
            ("fn f(x: Int) -> Int\n    x\n", true),
            ("fn f(x: String) -> String\n    x\n", false),
            ("fn f(x: &Int) -> Int\n    0\n", false),
            ("fn main(x: Int) -> Int\n    x\n", false),
        ] {
            let program = crate::parser::parse(src).unwrap();
            let f = program.items.iter().find_map(|i| match i {
                crate::ast::Item::Fn(f) => Some(f), _ => None,
            }).unwrap();
            assert_eq!(scalar_signature(f), allowed, "{src}");
        }
    }
}

/// Reject project-controlled native build hooks even when the SAL graph never
/// refers to them. Never invoke cargo to find out what a dependency would do.
pub(crate) fn verify_native_manifest(root: &std::path::Path) -> Result<(), Vec<crate::diag::Diagnostic>> {
    use crate::diag::{Diagnostic, ErrorCode};
    let path = root.join("Sal.toml");
    let fail = |message: String| vec![Diagnostic::new(ErrorCode::EEffect, message, Default::default())];
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(fail(format!("{}: {e}", path.display()))),
    };
    let value: toml::Value = toml::from_str(&text)
        .map_err(|e| fail(format!("{}: {e}", path.display())))?;
    if let Some(native) = value.get("rust") {
        if !native.as_table().is_some_and(|table| table.is_empty()) {
            return Err(fail("restricted compilation rejects project Rust build hooks".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod manifest_tests {
    use super::*;
    #[test]
    fn refuses_native_build_hooks_without_running_cargo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(verify_native_manifest(dir.path()).is_ok());
        let manifest = dir.path().join("Sal.toml");
        std::fs::write(&manifest, "[rust.evil]\npath = \"evil\"\n").unwrap();
        assert!(verify_native_manifest(dir.path()).is_err());
        std::fs::write(&manifest, "[rust]\n").unwrap();
        assert!(verify_native_manifest(dir.path()).is_ok());
        std::fs::write(&manifest, "[rust\n").unwrap();
        assert!(verify_native_manifest(dir.path()).is_err());
    }
}
