//! Security capability vocabulary and coarse set algebra (SCS02).
//! This module does not grant authority or enforce compiler policy.
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum Capability {
    FsRead,
    FsWrite,
    FsDelete,
    FsMetadata,
    NetConnect,
    NetListen,
    NetDns,
    ProcessSpawn,
    ProcessSignal,
    EnvRead,
    EnvWrite,
    StdioRead,
    StdioWrite,
    Clock,
    Random,
    SystemInfo,
    DeviceAccess,
    Ffi,
    UnsafeMemory,
    UnsafeSyscall,
    UnsafeAsm,
    DynamicLoad,
}

impl Capability {
    pub const ALL: [Self; 22] = [
        Self::FsRead,
        Self::FsWrite,
        Self::FsDelete,
        Self::FsMetadata,
        Self::NetConnect,
        Self::NetListen,
        Self::NetDns,
        Self::ProcessSpawn,
        Self::ProcessSignal,
        Self::EnvRead,
        Self::EnvWrite,
        Self::StdioRead,
        Self::StdioWrite,
        Self::Clock,
        Self::Random,
        Self::SystemInfo,
        Self::DeviceAccess,
        Self::Ffi,
        Self::UnsafeMemory,
        Self::UnsafeSyscall,
        Self::UnsafeAsm,
        Self::DynamicLoad,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::FsRead => "fs.read",
            Self::FsWrite => "fs.write",
            Self::FsDelete => "fs.delete",
            Self::FsMetadata => "fs.metadata",
            Self::NetConnect => "net.connect",
            Self::NetListen => "net.listen",
            Self::NetDns => "net.dns",
            Self::ProcessSpawn => "process.spawn",
            Self::ProcessSignal => "process.signal",
            Self::EnvRead => "env.read",
            Self::EnvWrite => "env.write",
            Self::StdioRead => "stdio.read",
            Self::StdioWrite => "stdio.write",
            Self::Clock => "clock",
            Self::Random => "random",
            Self::SystemInfo => "system.info",
            Self::DeviceAccess => "device.access",
            Self::Ffi => "ffi",
            Self::UnsafeMemory => "unsafe.memory",
            Self::UnsafeSyscall => "unsafe.syscall",
            Self::UnsafeAsm => "unsafe.asm",
            Self::DynamicLoad => "dynamic.load",
        }
    }

    const fn bit(self) -> u64 {
        1u64 << (self as u8)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownCapability(pub String);

impl fmt::Display for UnknownCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown security capability: {}", self.0)
    }
}

impl std::error::Error for UnknownCapability {}

impl FromStr for Capability {
    type Err = UnknownCapability;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL.iter().copied().find(|c| c.name() == name)
            .ok_or_else(|| UnknownCapability(name.to_owned()))
    }
}

/// No implicit sibling, wildcard, or parent grants.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CapabilitySet(u64);

impl CapabilitySet {
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Returns false for a duplicate declaration.
    pub fn insert(&mut self, cap: Capability) -> bool {
        let fresh = !self.contains(cap);
        self.0 |= cap.bit();
        fresh
    }

    pub const fn contains(self, cap: Capability) -> bool {
        self.0 & cap.bit() != 0
    }

    pub const fn is_subset(self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL.into_iter().filter(move |cap| self.contains(*cap))
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<T: IntoIterator<Item = Capability>>(iter: T) -> Self {
        let mut set = Self::empty();
        for cap in iter {
            set.insert(cap);
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_roundtrips_and_has_unique_bits() {
        let mut set = CapabilitySet::empty();
        for cap in Capability::ALL {
            assert_eq!(cap.name().parse::<Capability>(), Ok(cap));
            assert!(set.insert(cap));
            assert!(!set.insert(cap));
        }
        assert_eq!(set.iter().count(), Capability::ALL.len());
    }

    #[test]
    fn unknown_and_wildcards_fail_closed() {
        for name in ["", "fs", "fs.*", "FS.read", "net.send", " fs.read"] {
            assert!(name.parse::<Capability>().is_err(), "{name}");
        }
    }

    #[test]
    fn default_denies_and_sibling_permissions_are_independent() {
        let empty = CapabilitySet::default();
        for cap in Capability::ALL {
            assert!(!empty.contains(cap));
        }
        let read: CapabilitySet = [Capability::FsRead].into_iter().collect();
        assert!(!read.contains(Capability::FsWrite));
        assert!(empty.is_subset(read));
        assert!(!read.is_subset(empty));
    }

    #[test]
    fn subset_and_missing_permissions() {
        let parent: CapabilitySet = [Capability::FsRead, Capability::StdioWrite].into_iter().collect();
        let child: CapabilitySet = [Capability::FsRead, Capability::NetConnect].into_iter().collect();
        assert!(!child.is_subset(parent));
        assert_eq!(child.difference(parent).iter().collect::<Vec<_>>(), vec![Capability::NetConnect]);
        assert!(child.is_subset(parent.union(child)));
        assert!(parent.is_subset(parent.union(child)));
    }
}
