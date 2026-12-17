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
