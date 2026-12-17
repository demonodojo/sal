//! Reference handle ABI for immutable resource snapshots. The owner is supplied
//! by trusted compiler/runtime dispatch, never by an untrusted SAL operand.
//! Handles are process-local, not addresses or transferable bearer tokens.
use crate::security_resources::ResourceBytes;
use std::collections::BTreeMap;
use std::io;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SnapshotHandle(u64);

impl SnapshotHandle {
    // Wire conversion is restricted to the trusted ABI, not ordinary clients.
    pub(crate) fn from_word(word: u64) -> Self { Self(word) }
    pub(crate) fn word(self) -> u64 { self.0 }
}

struct Entry {
    owner: String,
    data: ResourceBytes,
    delegated_from: Option<SnapshotHandle>,
    resource: Option<crate::security_scopes::ScopedCapability>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Usage {
    bytes: usize,
    handles: usize,
}

pub struct SnapshotTable {
    entries: BTreeMap<SnapshotHandle, Entry>,
    next: u64,
    bytes: usize,
    max_bytes: usize,
    max_handles: usize,
    owner_usage: BTreeMap<String, Usage>,
    owner_max_bytes: usize,
    owner_max_handles: usize,
}

impl Default for SnapshotTable {
    fn default() -> Self { Self::with_owner_limits(16 * 1024 * 1024, 1024, 4 * 1024 * 1024, 256) }
}

impl SnapshotTable {
    pub fn new(max_bytes: usize, max_handles: usize) -> Self {
        Self::with_owner_limits(max_bytes, max_handles, max_bytes, max_handles)
    }

    pub fn with_owner_limits(max_bytes: usize, max_handles: usize,
        owner_max_bytes: usize, owner_max_handles: usize) -> Self {
        Self { entries: BTreeMap::new(), next: 1, bytes: 0, max_bytes, max_handles,
            owner_usage: BTreeMap::new(), owner_max_bytes: owner_max_bytes.min(max_bytes),
            owner_max_handles: owner_max_handles.min(max_handles) }
    }

    fn check_capacity(&self, owner: &str, len: usize) -> io::Result<(usize, Usage)> {
        if owner.is_empty() { return Err(denied()); }
        let bytes = self.bytes.checked_add(len).ok_or_else(quota)?;
        let previous = self.owner_usage.get(owner).copied().unwrap_or_default();
        let usage = Usage {
            bytes: previous.bytes.checked_add(len).ok_or_else(quota)?,
            handles: previous.handles.checked_add(1).ok_or_else(quota)?,
        };
        if bytes > self.max_bytes || self.entries.len() >= self.max_handles
            || usage.bytes > self.owner_max_bytes || usage.handles > self.owner_max_handles
            || self.next == u64::MAX {
            return Err(quota());
        }
        Ok((bytes, usage))
    }

    /// Insert only a snapshot already authorized by the resource mediator.
    /// No slot reuse, including after release: stale words never revive.
    pub(crate) fn insert(&mut self, owner: &str, data: ResourceBytes) -> io::Result<SnapshotHandle> {
        let (bytes, usage) = self.check_capacity(owner, data.len())?;
        let id = SnapshotHandle(self.next);
        let next = self.next.checked_add(1).ok_or_else(quota)?;
        self.entries.insert(id, Entry { owner: owner.to_owned(), data, delegated_from: None, resource: None });
        self.next = next;
        self.bytes = bytes;
        self.owner_usage.insert(owner.to_owned(), usage);
        Ok(id)
    }

    fn insert_resource(&mut self, owner: &str, data: ResourceBytes,
        resource: crate::security_scopes::ScopedCapability) -> io::Result<SnapshotHandle> {
        let handle = self.insert(owner, data)?;
        self.entries.get_mut(&handle).expect("just inserted").resource = Some(resource);
        Ok(handle)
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
        // Delegated views cannot be delegated again, so revocation is one level.
        let children: Vec<_> = self.entries.iter()
            .filter(|(_, entry)| entry.delegated_from == Some(handle))
            .map(|(id, entry)| (*id, entry.owner.clone())).collect();
        for (id, recipient) in children {
            self.release(&recipient, id)?;
        }
        let entry = self.entries.remove(&handle).ok_or_else(denied)?;
        self.bytes -= entry.data.len();
        let usage = self.owner_usage.get_mut(owner).expect("live handle has owner accounting");
        usage.bytes -= entry.data.len();
        usage.handles -= 1;
        if usage.handles == 0 { self.owner_usage.remove(owner); }
        Ok(())
    }

    /// Clone within the same owner. No cross-owner implicit transfer.
    /// Charge the full logical length to avoid a clone-based quota bypass.
    pub fn duplicate(&mut self, owner: &str, handle: SnapshotHandle) -> io::Result<SnapshotHandle> {
        let entry = self.lookup(owner, handle)?;
        if entry.delegated_from.is_some() { return Err(denied()); }
        // Reject quota exhaustion before cloning potentially large data.
        self.check_capacity(owner, entry.data.len())?;
        let data = entry.data.clone();
        match entry.resource.clone() {
            Some(resource) => self.insert_resource(owner, data, resource),
            None => self.insert(owner, data),
        }
    }

    /// Reference-only primitive: caller must independently verify a reviewed
    /// delegation contract before invoking this method. Not exposed to SAL.
    /// The recipient receives only the selected immutable byte range.
    pub(crate) fn delegate_range(&mut self, owner: &str, handle: SnapshotHandle,
        recipient: &str, start: usize, len: usize) -> io::Result<SnapshotHandle> {
        let entry = self.lookup(owner, handle)?;
        if entry.delegated_from.is_some() || owner == recipient { return Err(denied()); }
        let end = start.checked_add(len).ok_or_else(denied)?;
        if end > entry.data.len() { return Err(denied()); }
        self.check_capacity(recipient, len)?;
        let bytes = (start..end).map(|i| entry.data.byte(i).ok_or_else(denied))
            .collect::<io::Result<Vec<_>>>()?;
        let child = self.insert(recipient, ResourceBytes::new(bytes)?)?;
        self.entries.get_mut(&child).expect("just inserted").delegated_from = Some(handle);
        Ok(child)
    }

    /// Only the original owner may revoke a delegated view.
    pub(crate) fn revoke(&mut self, owner: &str, parent: SnapshotHandle,
        child: SnapshotHandle) -> io::Result<()> {
        self.lookup(owner, parent)?;
        let entry = self.entries.get(&child).filter(|e| e.delegated_from == Some(parent))
            .ok_or_else(denied)?;
        let recipient = entry.owner.clone();
        self.release(&recipient, child)
    }

}

/// Owner-reviewed reference delegation rule. Not constructed from SAL operands.
/// A rule limits the source range and the maximum length of each delegated view.
#[derive(Clone, Debug)]
pub(crate) struct SnapshotDelegationRule {
    pub(crate) sender: std::path::PathBuf,
    pub(crate) recipient: std::path::PathBuf,
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) max_len: usize,
}

impl SnapshotDelegationRule {
    fn permits(&self, sender: &std::path::Path, recipient: &std::path::Path,
        start: usize, len: usize) -> bool {
        self.sender == sender && self.recipient == recipient
            && sender != recipient && start >= self.start && len > 0 && len <= self.max_len
            && start.checked_add(len).is_some_and(|end| end <= self.end)
    }
}

/// Trusted reference dispatch binds each operation to the defining module.
/// The native ABI must not accept a function name supplied by SAL code.
pub(crate) struct SnapshotBroker<'a> {
    provenance: &'a crate::security_provenance::Provenance,
    declarations: &'a BTreeMap<std::path::PathBuf, crate::security_scopes::ScopedSet>,
    table: SnapshotTable,
    delegation_rules: Vec<SnapshotDelegationRule>,
}

impl<'a> SnapshotBroker<'a> {
    pub(crate) fn new(
        provenance: &'a crate::security_provenance::Provenance,
        declarations: &'a BTreeMap<std::path::PathBuf, crate::security_scopes::ScopedSet>,
    ) -> Self {
        Self { provenance, declarations, table: SnapshotTable::default(), delegation_rules: Vec::new() }
    }

    /// Construct only from rules validated by the trusted policy loader.
    pub(crate) fn with_reviewed_rules(mut self, rules: Vec<SnapshotDelegationRule>) -> Self {
        // Replacing a reviewed policy must not leave views authorized by
        // the previous policy live. Root snapshots remain independently owned.
        let views: Vec<_> = self.table.entries.iter()
            .filter(|(_, entry)| entry.delegated_from.is_some())
            .map(|(id, entry)| (*id, entry.owner.clone())).collect();
        for (id, owner) in views {
            self.table.release(&owner, id).expect("live delegated view");
        }
        self.delegation_rules = rules;
        self
    }

    fn owner(&self, symbol: &str) -> io::Result<String> {
        let origin = self.provenance.origin(symbol).map_err(|_| denied())?;
        if !self.declarations.contains_key(&origin.module) { return Err(denied()); }
        origin.module.to_str().map(str::to_owned).ok_or_else(denied)
    }

    pub(crate) fn read_file(&mut self, symbol: &str, path: &str) -> io::Result<SnapshotHandle> {
        let owner = self.owner(symbol)?;
        let guard = self.provenance.resource_guard(symbol, self.declarations).map_err(|_| denied())?;
        self.table.check_capacity(&owner, 0)?;
        let resource = crate::security_scopes::ScopedCapability::path(
            crate::capabilities::Capability::FsRead, path).map_err(|_| denied())?;
        let data = guard.read_snapshot(path)?;
        self.table.insert_resource(&owner, data, resource)
    }

    #[cfg(unix)]
    pub(crate) fn read_env(&mut self, symbol: &str, name: &str) -> io::Result<Option<SnapshotHandle>> {
        let owner = self.owner(symbol)?;
        let guard = self.provenance.resource_guard(symbol, self.declarations).map_err(|_| denied())?;
        self.table.check_capacity(&owner, 0)?;
        let resource = crate::security_scopes::ScopedCapability::environment(
            crate::capabilities::Capability::EnvRead, name).map_err(|_| denied())?;
        guard.env_snapshot(name)?.map(|data| self.table.insert_resource(&owner, data, resource)).transpose()
    }

    pub(crate) fn len(&self, symbol: &str, handle: SnapshotHandle) -> io::Result<usize> {
        self.table.len(&self.owner(symbol)?, handle)
    }

    pub(crate) fn byte(&self, symbol: &str, handle: SnapshotHandle, index: usize) -> io::Result<Option<u8>> {
        self.table.byte(&self.owner(symbol)?, handle, index)
    }

    pub(crate) fn duplicate(&mut self, symbol: &str, handle: SnapshotHandle) -> io::Result<SnapshotHandle> {
        let owner = self.owner(symbol)?;
        self.table.duplicate(&owner, handle)
    }

    /// Trusted dispatch must supply the resolved recipient; the broker holds the reviewed rules. The
    /// recipient symbol must not be a raw module name supplied by SAL.
    pub(crate) fn delegate_reviewed(&mut self, symbol: &str, handle: SnapshotHandle,
        recipient_symbol: &str, start: usize, len: usize) -> io::Result<SnapshotHandle> {
        let sender = self.owner(symbol)?;
        let recipient = self.owner(recipient_symbol)?;
        if !self.delegation_rules.iter().any(|rule| rule.permits(std::path::Path::new(&sender), std::path::Path::new(&recipient), start, len)) {
            return Err(denied());
        }
        self.table.delegate_range(&sender, handle, &recipient, start, len)
    }

    pub(crate) fn revoke(&mut self, symbol: &str, parent: SnapshotHandle,
        child: SnapshotHandle) -> io::Result<()> {
        let owner = self.owner(symbol)?;
        self.table.revoke(&owner, parent, child)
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
    fn owner_quota_cannot_be_bypassed_by_clones_or_zero_length_values() {
        let mut table = SnapshotTable::with_owner_limits(12, 4, 3, 2);
        let a = table.insert("app", data()).unwrap();
        assert!(table.duplicate("app", a).is_err());
        let empty = table.insert("app", ResourceBytes::new(vec![]).unwrap()).unwrap();
        assert!(table.insert("app", ResourceBytes::new(vec![]).unwrap()).is_err());
        let b = table.insert("lib", data()).unwrap();
        assert_eq!(table.bytes, 6);
        assert!(table.release("lib", a).is_err());
        assert_eq!(table.owner_usage["app"], Usage { bytes: 3, handles: 2 });
        table.release("app", a).unwrap();
        table.release("app", empty).unwrap();
        assert!(!table.owner_usage.contains_key("app"));
        assert!(table.insert("app", data()).is_ok());
        assert_eq!(table.len("lib", b).unwrap(), 3);
    }

    #[test]
    fn global_quota_applies_even_when_each_owner_is_under_limit() {
        let mut table = SnapshotTable::with_owner_limits(6, 3, 6, 3);
        table.insert("a", data()).unwrap();
        table.insert("b", data()).unwrap();
        assert!(table.insert("c", data()).is_err());
        assert!(!table.owner_usage.contains_key("c"));
        assert_eq!(table.bytes, 6);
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

#[cfg(test)]
mod quota_transaction_tests {
    use super::*;
    #[test]
    fn denied_duplicate_preserves_accounting_and_handle_sequence() {
        let mut table = SnapshotTable::with_owner_limits(16, 8, 3, 2);
        let h = table.insert("app", ResourceBytes::new(vec![1, 2, 3]).unwrap()).unwrap();
        let next = table.next;
        assert!(table.duplicate("app", h).is_err());
        assert_eq!(table.next, next);
        assert_eq!(table.bytes, 3);
        assert_eq!(table.owner_usage["app"], Usage { bytes: 3, handles: 1 });
        assert_eq!(table.byte("app", h, 2).unwrap(), Some(3));
    }
}

#[cfg(test)]
mod broker_duplication_tests {
    use super::*;
    use crate::security_provenance::{FunctionOrigin, Provenance};
    use crate::security_scopes::ScopedSet;
    use std::path::PathBuf;

    #[test]
    fn broker_duplicates_only_for_the_lexical_owner() {
        let mut provenance = Provenance::default();
        for (symbol, module) in [("reader", "files.sal"), ("other", "net.sal")] {
            provenance.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        provenance.derive("reader", "reader_specialized").unwrap();
        let declarations = BTreeMap::from([
            (PathBuf::from("files.sal"), ScopedSet::default()),
            (PathBuf::from("net.sal"), ScopedSet::default()),
        ]);
        let mut broker = SnapshotBroker::new(&provenance, &declarations);
        let h = broker.table.insert("files.sal", ResourceBytes::new(vec![42]).unwrap()).unwrap();
        assert!(broker.duplicate("other", h).is_err());
        assert!(broker.duplicate("unknown", h).is_err());
        let copy = broker.duplicate("reader_specialized", h).unwrap();
        assert_ne!(h, copy);
        broker.release("reader", h).unwrap();
        assert_eq!(broker.byte("reader", copy, 0).unwrap(), Some(42));
        assert!(broker.duplicate("reader", h).is_err());
        assert!(broker.byte("other", copy, 0).is_err());
    }
}

#[cfg(test)]
mod delegation_tests {
    use super::*;
    #[test]
    fn delegated_range_is_attenuated_nontransferable_and_revocable() {
        let mut table = SnapshotTable::new(32, 8);
        let root = table.insert("files", ResourceBytes::new(vec![10, 20, 30, 40]).unwrap()).unwrap();
        let child = table.delegate_range("files", root, "net", 1, 2).unwrap();
        assert_eq!(table.len("net", child).unwrap(), 2);
        assert_eq!(table.byte("net", child, 0).unwrap(), Some(20));
        assert_eq!(table.byte("net", child, 2).unwrap(), None);
        assert!(table.len("net", root).is_err());
        assert!(table.duplicate("net", child).is_err());
        assert!(table.delegate_range("net", child, "third", 0, 1).is_err());
        assert!(table.revoke("net", root, child).is_err());
        assert!(table.delegate_range("files", root, "net", usize::MAX, 2).is_err());
        table.revoke("files", root, child).unwrap();
        assert!(table.len("net", child).is_err());
        let next = table.delegate_range("files", root, "net", 0, 1).unwrap();
        assert_ne!(child, next);
        table.release("files", root).unwrap();
        assert!(table.len("net", next).is_err());
        assert_eq!(table.bytes, 0);
        assert!(table.owner_usage.is_empty());
    }
}

#[cfg(test)]
mod reviewed_delegation_tests {
    use super::*;
    use crate::security_provenance::{FunctionOrigin, Provenance};
    use crate::security_scopes::ScopedSet;
    use std::path::PathBuf;

    #[test]
    fn broker_checks_both_lexical_owners_and_reviewed_range() {
        let mut provenance = Provenance::default();
        for (symbol, module) in [("read", "files.sal"), ("send", "net.sal"), ("other", "other.sal")] {
            provenance.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        provenance.derive("send", "send_specialized").unwrap();
        let declarations = ["files.sal", "net.sal", "other.sal"].into_iter()
            .map(|name| (PathBuf::from(name), ScopedSet::default())).collect();
        let mut broker = SnapshotBroker::new(&provenance, &declarations);
        let root = broker.table.insert("files.sal", ResourceBytes::new(vec![10, 20, 30, 40]).unwrap()).unwrap();
        let rule = SnapshotDelegationRule { sender: "files.sal".into(), recipient: "net.sal".into(),
            start: 1, end: 4, max_len: 2 };
        assert!(broker.delegate_reviewed("read", root, "send", 1, 2).is_err());
        let mut broker = broker.with_reviewed_rules(vec![rule]);
        for (sender, recipient, start, len) in [
            ("read", "other", 1, 2), ("other", "send", 1, 2),
            ("read", "unknown", 1, 2), ("read", "send", 0, 2),
            ("read", "send", 1, 3), ("read", "send", 3, 2),
            ("read", "send", usize::MAX, 2),
        ] {
            assert!(broker.delegate_reviewed(sender, root, recipient, start, len).is_err());
        }
        assert_eq!(broker.table.entries.len(), 1);
        let child = broker.delegate_reviewed("read", root, "send_specialized", 1, 2).unwrap();
        assert_eq!(broker.byte("send", child, 0).unwrap(), Some(20));
        assert!(broker.byte("other", child, 0).is_err());
        assert!(broker.revoke("send", root, child).is_err());
        broker.revoke("read", root, child).unwrap();
        assert!(broker.len("send", child).is_err());
    }
}

#[cfg(test)]
mod delegation_policy_replacement_tests {
    use super::*;
    use crate::security_provenance::{FunctionOrigin, Provenance};
    use crate::security_scopes::ScopedSet;
    use std::path::PathBuf;
    #[test]
    fn replacing_rules_revokes_all_existing_views_but_not_originals() {
        let mut provenance = Provenance::default();
        for (symbol, module) in [("read", "files.sal"), ("send", "net.sal")] {
            provenance.register(symbol, FunctionOrigin { module: module.into(), original_symbol: symbol.into() }).unwrap();
        }
        let declarations = ["files.sal", "net.sal"].into_iter()
            .map(|name| (PathBuf::from(name), ScopedSet::default())).collect();
        let rule = SnapshotDelegationRule { sender: "files.sal".into(), recipient: "net.sal".into(),
            start: 0, end: 3, max_len: 2 };
        let mut broker = SnapshotBroker::new(&provenance, &declarations).with_reviewed_rules(vec![rule]);
        let root = broker.table.insert("files.sal", ResourceBytes::new(vec![1, 2, 3]).unwrap()).unwrap();
        assert!(broker.delegate_reviewed("read", root, "send", 0, 0).is_err());
        let a = broker.delegate_reviewed("read", root, "send", 0, 2).unwrap();
        let b = broker.delegate_reviewed("read", root, "send", 1, 2).unwrap();
        let mut broker = broker.with_reviewed_rules(vec![]);
        assert!(broker.len("send", a).is_err());
        assert!(broker.len("send", b).is_err());
        assert!(broker.delegate_reviewed("read", root, "send", 0, 1).is_err());
        assert_eq!(broker.len("read", root).unwrap(), 3);
        assert_eq!(broker.table.bytes, 3);
        assert!(!broker.table.owner_usage.contains_key("net.sal"));
    }
}

#[cfg(test)]
mod snapshot_origin_tests {
    use super::*;
    use crate::capabilities::Capability;
    use crate::security_scopes::ScopedCapability;
    #[test]
    fn duplication_preserves_resource_identity_without_inventing_one() {
        let mut table = SnapshotTable::default();
        let resource = ScopedCapability::path(Capability::FsRead, "/data/public").unwrap();
        let data = || ResourceBytes::new(vec![42]).unwrap();
        let original = table.insert_resource("files", data(), resource.clone()).unwrap();
        let copy = table.duplicate("files", original).unwrap();
        assert_eq!(table.lookup("files", copy).unwrap().resource.as_ref(), Some(&resource));
        let unknown = table.insert("files", data()).unwrap();
        let copy = table.duplicate("files", unknown).unwrap();
        assert!(table.lookup("files", copy).unwrap().resource.is_none());
    }
}
