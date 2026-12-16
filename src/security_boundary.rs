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
        for cap in crate::security_scan::source_capabilities(&module.program).iter() {
            errors.push(Diagnostic::new(ErrorCode::EEffect,
                format!("{}: executable restricted build denies {cap}: runtime mediation is not yet connected",
                    module.path.display()), Default::default()));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}
