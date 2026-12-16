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
