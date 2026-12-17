//! Reviewable source snapshot lock for the experimental auditor.
use crate::security_graph::ScopedSecurityModule;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockedModule {
    pub sha256: String,
    pub capabilities: BTreeSet<String>,
    pub imports: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityLock {
    pub version: u32,
    pub policy_sha256: String,
    pub modules: BTreeMap<String, LockedModule>,
}

impl SecurityLock {
    pub fn from_snapshot(graph: &BTreeMap<String, ScopedSecurityModule>,
        hashes: &BTreeMap<String, String>, policy: &str) -> Result<Self, String>
    {
        if graph.keys().ne(hashes.keys()) {
            return Err("audited graph and source hashes differ".into());
        }
        let modules = graph.iter().map(|(key, m)| (key.clone(), LockedModule {
            sha256: hashes[key].clone(),
            capabilities: m.declared.iter().map(|c| c.to_string()).collect(),
            imports: m.imports.iter().cloned().collect(),
        })).collect();
        Ok(Self { version: 1, policy_sha256: hex::encode(Sha256::digest(policy.as_bytes())), modules })
    }

    pub fn parse(source: &str) -> Result<Self, String> {
        let lock: Self = serde_json::from_str(source).map_err(|e| e.to_string())?;
        if lock.version != 1 { return Err("unsupported security lock version".into()); }
        Ok(lock)
    }

    /// Report every change, including source edits without new permissions.
    pub fn diff(&self, current: &Self) -> Vec<String> {
        let mut changes = Vec::new();
        if self.version != current.version { changes.push("lock version changed".into()); }
        if self.policy_sha256 != current.policy_sha256 { changes.push("owner policy changed".into()); }
        for (name, old) in &self.modules {
            match current.modules.get(name) {
                None => changes.push(format!("{name}: module removed")),
                Some(new) => {
                    for cap in new.capabilities.difference(&old.capabilities) {
                        changes.push(format!("{name}: + {cap}"));
                    }
                    for cap in old.capabilities.difference(&new.capabilities) {
                        changes.push(format!("{name}: - {cap}"));
                    }
                    if old.sha256 != new.sha256 { changes.push(format!("{name}: source changed")); }
                    if old.imports != new.imports { changes.push(format!("{name}: imports changed")); }
                }
            }
        }
        for (name, new) in &current.modules {
            if !self.modules.contains_key(name) {
                changes.push(format!("{name}: module added"));
                for cap in &new.capabilities { changes.push(format!("{name}: + {cap}")); }
            }
        }
        changes
    }

    pub fn verify(&self, current: &Self) -> Result<(), String> {
        let changes = self.diff(current);
        if changes.is_empty() { Ok(()) } else { Err(changes.join("\n")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::Capability;
    use crate::security_scopes::{ScopedSet, ScopedCapability};
    #[test]
    fn rejects_changes_even_when_capabilities_are_unchanged() {
        let mut graph = BTreeMap::from([("app".into(), ScopedSecurityModule {
            declared: { let mut s = ScopedSet::default(); s.insert(ScopedCapability::unrestricted(Capability::FsRead)); s }, imports: vec![],
        })]);
        let mut hashes = BTreeMap::from([("app".into(), "hash1".into())]);
        let old = SecurityLock::from_snapshot(&graph, &hashes, "policy").unwrap();
        let encoded = serde_json::to_string(&old).unwrap();
        assert_eq!(SecurityLock::parse(&encoded).unwrap(), old);
        hashes.insert("app".into(), "hash2".into());
        let new = SecurityLock::from_snapshot(&graph, &hashes, "policy").unwrap();
        assert!(old.verify(&new).unwrap_err().contains("source changed"));
        graph.get_mut("app").unwrap().declared.insert(ScopedCapability::unrestricted(Capability::NetConnect));
        let new = SecurityLock::from_snapshot(&graph, &hashes, "policy2").unwrap();
        let error = old.verify(&new).unwrap_err();
        assert!(error.contains("+ net.connect"));
        assert!(error.contains("owner policy changed"));
        assert!(old.verify(&old).is_ok());
    }
    #[test]
    fn rejects_incomplete_snapshot() {
        let graph = BTreeMap::from([("app".into(), ScopedSecurityModule {
            declared: Default::default(), imports: vec![],
        })]);
        assert!(SecurityLock::from_snapshot(&graph, &BTreeMap::new(), "").is_err());
    }
}

/// Bind the validated graph, compiler identity and provenance to a distinct
/// cache namespace. A legacy cache key must never be accepted here.
pub fn compilation_identity(lock: &SecurityLock, provenance: &str) -> Result<String, String> {
    let encoded = serde_json::to_vec(&(env!("SAL_COMPILER_ID"), lock, provenance))
        .map_err(|e| e.to_string())?;
    Ok(hex::encode(Sha256::digest(encoded)))
}

/// Integrity record for objects produced within a trusted build directory.
/// This is not a signature and does not defend against an attacker who can
/// rewrite both the object and its metadata or race the linker.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObjectSecurityMeta {
    version: u32,
    compilation: String,
    cache_key: String,
    sha256: String,
}
impl ObjectSecurityMeta {
    pub fn capture(path: &std::path::Path, compilation: &str, cache_key: &str) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self { version: 1, compilation: compilation.into(), cache_key: cache_key.into(),
            sha256: hex::encode(Sha256::digest(bytes)) })
    }
    fn sidecar(path: &std::path::Path) -> std::path::PathBuf {
        let mut name = path.as_os_str().to_os_string();
        name.push(".security.json");
        name.into()
    }
    pub fn store(&self, path: &std::path::Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::incremental::write_atomic(&Self::sidecar(path), &bytes).map_err(|e| e.to_string())
    }
    pub fn verify(path: &std::path::Path, compilation: &str, cache_key: &str) -> Result<(), String> {
        let bytes = std::fs::read(Self::sidecar(path)).map_err(|e| format!("missing security metadata for {}: {e}", path.display()))?;
        let expected: Self = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let actual = Self::capture(path, compilation, cache_key)?;
        if expected != actual { return Err(format!("security metadata mismatch: {}", path.display())); }
        Ok(())
    }
}
#[cfg(test)]
mod object_tests {
    use super::*;
    #[test]
    fn rejects_missing_stale_and_modified_objects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("module.o");
        std::fs::write(&path, b"object").unwrap();
        assert!(ObjectSecurityMeta::verify(&path, "policy1", "key").is_err());
        ObjectSecurityMeta::capture(&path, "policy1", "key").unwrap().store(&path).unwrap();
        assert!(ObjectSecurityMeta::verify(&path, "policy1", "key").is_ok());
        assert!(ObjectSecurityMeta::verify(&path, "policy2", "key").is_err());
        std::fs::write(&path, b"changed").unwrap();
        assert!(ObjectSecurityMeta::verify(&path, "policy1", "key").is_err());
    }
}
