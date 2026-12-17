//! Reference handle ABI for immutable resource snapshots. The owner is supplied
//! by trusted compiler/runtime dispatch, never by an untrusted SAL operand.
//! Handles are process-local, not addresses or transferable bearer tokens.
use crate::security_resources::ResourceBytes;
use std::collections::BTreeMap;
use std::io;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SnapshotHandle(u64);

impl SnapshotHandle {
    pub fn from_word(word: u64) -> Self { Self(word) }
    pub fn word(self) -> u64 { self.0 }
}

struct Entry {
    owner: String,
    data: ResourceBytes,
}

pub struct SnapshotTable {
    entries: BTreeMap<SnapshotHandle, Entry>,
    next: u64,
    bytes: usize,
    max_bytes: usize,
    max_handles: usize,
}

impl Default for SnapshotTable {
    fn default() -> Self { Self::new(16 * 1024 * 1024, 1024) }
}

impl SnapshotTable {
    pub fn new(max_bytes: usize, max_handles: usize) -> Self {
        Self { entries: BTreeMap::new(), next: 1, bytes: 0, max_bytes, max_handles }
    }

    /// Insert only a snapshot already authorized by the resource mediator.
    /// No slot reuse, including after release: stale words never revive.
    pub(crate) fn insert(&mut self, owner: &str, data: ResourceBytes) -> io::Result<SnapshotHandle> {
        if owner.is_empty() { return Err(denied()); }
        let bytes = self.bytes.checked_add(data.len()).ok_or_else(quota)?;
        if bytes > self.max_bytes || self.entries.len() >= self.max_handles {
            return Err(quota());
        }
        let id = SnapshotHandle(self.next);
        let next = self.next.checked_add(1).ok_or_else(quota)?;
        self.entries.insert(id, Entry { owner: owner.to_owned(), data });
        self.next = next;
        self.bytes = bytes;
        Ok(id)
    }

    fn lookup(&self, owner: &str, handle: SnapshotHandle) -> io::Result<&Entry> {
        self.entries.get(&handle).filter(|e| e.owner == owner).ok_or_else(denied)
    }

    pub fn len(&self, owner: &str, handle: SnapshotHandle) -> io::Result<usize> {
        Ok(self.lookup(owner, handle)?.data.len())
    }

    pub fn byte(&self, owner: &str, handle: SnapshotHandle, index: usize) -> io::Result<Option<u8>> {
        Ok(self.lookup(owner, handle)?.data.byte(index))
    }

    pub fn release(&mut self, owner: &str, handle: SnapshotHandle) -> io::Result<()> {
        self.lookup(owner, handle)?;
        let entry = self.entries.remove(&handle).ok_or_else(denied)?;
        self.bytes -= entry.data.len();
        Ok(())
    }

    /// Clone within the same owner. No cross-owner implicit transfer.
    /// Charge the full logical length to avoid a clone-based quota bypass.
    pub fn duplicate(&mut self, owner: &str, handle: SnapshotHandle) -> io::Result<SnapshotHandle> {
        let data = self.lookup(owner, handle)?.data.clone();
        self.insert(owner, data)
    }
}

/// Trusted reference dispatch binds each operation to the defining module.
/// The native ABI must not accept a function name supplied by SAL code.
pub(crate) struct SnapshotBroker<'a> {
    provenance: &'a crate::security_provenance::Provenance,
    declarations: &'a BTreeMap<std::path::PathBuf, crate::security_scopes::ScopedSet>,
    table: SnapshotTable,
}

impl<'a> SnapshotBroker<'a> {
    pub(crate) fn new(
        provenance: &'a crate::security_provenance::Provenance,
        declarations: &'a BTreeMap<std::path::PathBuf, crate::security_scopes::ScopedSet>,
    ) -> Self {
        Self { provenance, declarations, table: SnapshotTable::default() }
    }

    fn owner(&self, symbol: &str) -> io::Result<String> {
        let origin = self.provenance.origin(symbol).map_err(|_| denied())?;
        if !self.declarations.contains_key(&origin.module) { return Err(denied()); }
        origin.module.to_str().map(str::to_owned).ok_or_else(denied)
    }

    pub(crate) fn read_file(&mut self, symbol: &str, path: &str) -> io::Result<SnapshotHandle> {
        let owner = self.owner(symbol)?;
        let guard = self.provenance.resource_guard(symbol, self.declarations).map_err(|_| denied())?;
        let data = guard.read_snapshot(path)?;
        self.table.insert(&owner, data)
    }

    #[cfg(unix)]
    pub(crate) fn read_env(&mut self, symbol: &str, name: &str) -> io::Result<Option<SnapshotHandle>> {
        let owner = self.owner(symbol)?;
        let guard = self.provenance.resource_guard(symbol, self.declarations).map_err(|_| denied())?;
        guard.env_snapshot(name)?.map(|data| self.table.insert(&owner, data)).transpose()
    }

    pub(crate) fn len(&self, symbol: &str, handle: SnapshotHandle) -> io::Result<usize> {
        self.table.len(&self.owner(symbol)?, handle)
    }

    pub(crate) fn byte(&self, symbol: &str, handle: SnapshotHandle, index: usize) -> io::Result<Option<u8>> {
        self.table.byte(&self.owner(symbol)?, handle, index)
    }

    pub(crate) fn release(&mut self, symbol: &str, handle: SnapshotHandle) -> io::Result<()> {
        let owner = self.owner(symbol)?;
        self.table.release(&owner, handle)
    }
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "invalid or unauthorized snapshot handle")
}
fn quota() -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, "snapshot table quota exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn data() -> ResourceBytes { ResourceBytes::new(vec![10, 20, 255]).unwrap() }

    #[test]
    fn broker_checks_lexical_owner_and_specialization_not_caller() {
        use crate::security_provenance::{FunctionOrigin, Provenance};
        use crate::security_scopes::{ScopedCapability, ScopedSet};
        use crate::capabilities::Capability;
        use std::path::PathBuf;
        let mut provenance = Provenance::default();
        for (symbol, module) in [("main", "app.sal"), ("helper", "app.sal"), ("lib", "lib.sal")] {
            provenance.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        provenance.derive("lib", "lib_specialized").unwrap();
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::environment(Capability::EnvRead, "PATH").unwrap());
        let declarations = BTreeMap::from([(PathBuf::from("app.sal"), grants), (PathBuf::from("lib.sal"), ScopedSet::default())]);
        let mut broker = SnapshotBroker::new(&provenance, &declarations);
        // Insert a deterministic stand-in for an already authorized snapshot.
        let handle = broker.table.insert("app.sal", data()).unwrap();
        assert_eq!(broker.len("helper", handle).unwrap(), 3);
        assert_eq!(broker.byte("main", handle, 1).unwrap(), Some(20));
        for symbol in ["lib", "lib_specialized", "unknown"] {
            assert!(broker.len(symbol, handle).is_err());
            assert!(broker.release(symbol, handle).is_err());
            #[cfg(unix)]
            assert_eq!(broker.read_env(symbol, "PATH").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        broker.release("helper", handle).unwrap();
        assert!(broker.len("main", handle).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broker_checks_file_scope_then_retains_immutable_contents() {
        use crate::security_provenance::{FunctionOrigin, Provenance};
        use crate::security_scopes::{ScopedCapability, ScopedSet};
        use crate::capabilities::Capability;
        use std::path::PathBuf;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allowed");
        let other = dir.path().join("other");
        std::fs::write(&path, [1, 2, 255]).unwrap();
        std::fs::write(&other, [42]).unwrap();
        let mut provenance = Provenance::default();
        for (symbol, module) in [("main", "app.sal"), ("lib", "lib.sal")] {
            provenance.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        let mut grants = ScopedSet::default();
        grants.insert(ScopedCapability::path(Capability::FsRead, path.to_str().unwrap()).unwrap());
        let declarations = BTreeMap::from([(PathBuf::from("app.sal"), grants), (PathBuf::from("lib.sal"), ScopedSet::default())]);
        let mut broker = SnapshotBroker::new(&provenance, &declarations);
        assert_eq!(broker.read_file("main", other.to_str().unwrap()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(broker.read_file("lib", path.to_str().unwrap()).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let handle = match broker.read_file("main", path.to_str().unwrap()) {
            Ok(handle) => handle,
            Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ENOSYS)) => return,
            Err(e) => panic!("authorized read: {e}"),
        };
        std::fs::write(&path, [9]).unwrap();
        assert_eq!(broker.len("main", handle).unwrap(), 3);
        assert_eq!(broker.byte("main", handle, 2).unwrap(), Some(255));
        assert!(broker.byte("lib", handle, 0).is_err());
        broker.release("main", handle).unwrap();
        assert!(broker.len("main", handle).is_err());
    }

    #[test]
    fn guessed_foreign_and_released_handles_do_not_grant_access() {
        let mut table = SnapshotTable::default();
        let h = table.insert("app", data()).unwrap();
        assert_eq!(table.byte("app", h, 2).unwrap(), Some(255));
        assert_eq!(table.byte("app", h, usize::MAX).unwrap(), None);
        for id in [h, SnapshotHandle::from_word(0), SnapshotHandle::from_word(u64::MAX)] {
            assert!(table.len("library", id).is_err());
            assert!(table.release("library", id).is_err());
            assert!(table.duplicate("library", id).is_err());
        }
        table.release("app", h).unwrap();
        let other = table.insert("app", data()).unwrap();
        assert_ne!(h, other);
        assert!(table.len("app", h).is_err());
    }

    #[test]
    fn clones_and_zero_length_snapshots_are_quota_bounded() {
        let mut table = SnapshotTable::new(6, 2);
        let a = table.insert("app", data()).unwrap();
        let b = table.duplicate("app", a).unwrap();
        assert!(table.duplicate("app", b).is_err());
        assert!(table.insert("app", ResourceBytes::new(vec![]).unwrap()).is_err());
        table.release("app", a).unwrap();
        assert!(table.duplicate("app", b).is_ok());
    }

    #[test]
    fn counter_exhaustion_fails_without_inserting() {
        let mut table = SnapshotTable::default();
        table.next = u64::MAX;
        assert!(table.insert("app", data()).is_err());
        assert!(table.entries.is_empty());
        assert_eq!(table.bytes, 0);
    }
}
