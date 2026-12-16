//! Resolved import capability validation (SCS06 foundation).
//! Independent of parsing and codegen; callers must supply canonical module identities.
use crate::capabilities::CapabilitySet;
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct SecurityModule {
    pub declared: CapabilitySet,
    pub imports: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecurityViolation {
    UnknownModule { importer: String, imported: String },
    MissingCapabilities { importer: String, imported: String, missing: CapabilitySet },
    DirectCapabilities { module: String, missing: CapabilitySet },
    PolicyDenied { module: String, missing: CapabilitySet },
}

/// Checking every edge implies the transitive subset invariant, including cycles.
/// Do not filter by reachability of exported functions.
pub fn verify_imports(modules: &BTreeMap<String, SecurityModule>) -> Result<(), Vec<SecurityViolation>> {
    let mut errors = Vec::new();
    for (name, module) in modules {
        for imported in &module.imports {
            match modules.get(imported) {
                None => errors.push(SecurityViolation::UnknownModule {
                    importer: name.clone(), imported: imported.clone(),
                }),
                Some(child) if !child.declared.is_subset(module.declared) => {
                    errors.push(SecurityViolation::MissingCapabilities {
                        importer: name.clone(), imported: imported.clone(),
                        missing: child.declared.difference(module.declared),
                    });
                }
                Some(_) => {}
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

/// The scanner must conservatively supply all effects of the module's operations.
pub fn verify_direct(module: &str, declared: CapabilitySet, used: CapabilitySet)
    -> Result<(), SecurityViolation>
{
    if used.is_subset(declared) { Ok(()) } else {
        Err(SecurityViolation::DirectCapabilities {
            module: module.to_owned(), missing: used.difference(declared),
        })
    }
}

/// Grants belong to the application owner, never to the dependency.
pub fn verify_grants(modules: &BTreeMap<String, SecurityModule>,
    root_ceiling: CapabilitySet, grants: &BTreeMap<String, CapabilitySet>)
    -> Result<(), Vec<SecurityViolation>>
{
    let mut errors = Vec::new();
    for (name, module) in modules {
        let grant = grants.get(name).copied().unwrap_or_default();
        let missing = module.declared.difference(grant)
            .union(module.declared.difference(root_ceiling));
        if !missing.is_subset(CapabilitySet::empty()) {
            errors.push(SecurityViolation::PolicyDenied { module: name.clone(), missing });
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::Capability::{FsRead, NetConnect};
    fn module(caps: &[crate::capabilities::Capability], imports: &[&str]) -> SecurityModule {
        SecurityModule { declared: caps.iter().copied().collect(),
            imports: imports.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn rejects_indirect_escalation_even_if_root_has_permission() {
        let graph = BTreeMap::from([
            ("app".into(), module(&[FsRead, NetConnect], &["middle"])),
            ("middle".into(), module(&[FsRead], &["leaf"])),
            ("leaf".into(), module(&[FsRead, NetConnect], &[])),
        ]);
        assert_eq!(verify_imports(&graph), Err(vec![SecurityViolation::MissingCapabilities {
            importer: "middle".into(), imported: "leaf".into(),
            missing: [NetConnect].into_iter().collect(),
        }]));
    }

    #[test]
    fn accepts_covered_edges_and_rejects_missing_modules() {
        let mut graph = BTreeMap::from([
            ("app".into(), module(&[FsRead], &["leaf"])),
            ("leaf".into(), module(&[FsRead], &[])),
        ]);
        assert!(verify_imports(&graph).is_ok());
        graph.remove("leaf");
        assert!(matches!(&verify_imports(&graph).unwrap_err()[0],
            SecurityViolation::UnknownModule { .. }));
    }

    #[test]
    fn caller_authority_is_not_inherited() {
        assert!(verify_direct("leaf", CapabilitySet::empty(),
            [FsRead].into_iter().collect()).is_err());
    }

    #[test]
    fn independent_grants_reject_new_capability_even_with_root_authority() {
        let graph = BTreeMap::from([
            ("app".into(), module(&[FsRead, NetConnect], &["leaf"])),
            ("leaf".into(), module(&[FsRead, NetConnect], &[])),
        ]);
        let ceiling = [FsRead, NetConnect].into_iter().collect();
        let grants = BTreeMap::from([
            ("app".into(), ceiling),
            ("leaf".into(), [FsRead].into_iter().collect()),
        ]);
        assert!(verify_imports(&graph).is_ok());
        assert_eq!(verify_grants(&graph, ceiling, &grants), Err(vec![
            SecurityViolation::PolicyDenied { module: "leaf".into(),
                missing: [NetConnect].into_iter().collect() }
        ]));
        assert!(verify_grants(&graph, ceiling, &BTreeMap::new()).is_err());
    }
}
