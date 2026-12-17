//! Owner-supplied policy for the experimental source audit.
use crate::security_scopes::ScopedSet;
use crate::security_requirements::parse_policy_scope;
use crate::security_graph::{ScopedSecurityModule, verify_scoped_grants};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    allow: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    application: Grant,
    #[serde(default)]
    dependencies: BTreeMap<String, Grant>,
}

fn parse_grant(grant: Grant) -> Result<ScopedSet, String> {
    let mut set = ScopedSet::default();
    for name in grant.allow {
        let cap = parse_policy_scope(&name)?;
        if !set.insert(cap) { return Err(format!("duplicate grant: {name}")); }
    }
    Ok(set)
}

/// Keys are canonical file paths, or paths relative to the explicit project root.
/// Package/version identity is not yet implemented. Never use basename matching.
pub fn check_policy(source: &str, root: &Path, project_root: &Path,
    modules: &BTreeMap<String, ScopedSecurityModule>) -> Result<(), String>
{
    let policy: Policy = toml::from_str(source).map_err(|e| e.to_string())?;
    let ceiling = parse_grant(policy.application)?;
    let canonical = |path: &Path| -> Result<String, String> {
        std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?
            .into_os_string().into_string().map_err(|_| "non-UTF-8 module path".into())
    };
    let root_key = canonical(root)?;
    if !modules.contains_key(&root_key) { return Err("root missing from audited graph".into()); }
    let mut grants = BTreeMap::from([(root_key, ceiling.clone())]);
    for (name, grant) in policy.dependencies {
        let key = canonical(&project_root.join(name))?;
        if !modules.contains_key(&key) { return Err(format!("grant for unaudited module: {key}")); }
        if grants.insert(key.clone(), parse_grant(grant)?).is_some() {
            return Err(format!("duplicate canonical module grant: {key}"));
        }
    }
    verify_scoped_grants(modules, &ceiling, &grants).map_err(|errors| errors.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dependency_cannot_use_root_grant() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("main.sal");
        let leaf = d.path().join("leaf.sal");
        std::fs::write(&root, "").unwrap();
        std::fs::write(&leaf, "").unwrap();
        let key = |p: &Path| std::fs::canonicalize(p).unwrap().to_str().unwrap().to_owned();
        let caps = parse_grant(Grant { allow: vec!["net.connect".into()] }).unwrap();
        let graph = BTreeMap::from([
            (key(&root), ScopedSecurityModule { declared: caps.clone(), imports: vec![key(&leaf)] }),
            (key(&leaf), ScopedSecurityModule { declared: caps.clone(), imports: vec![] }),
        ]);
        let policy = "[application]\nallow = [\"net.connect\"]\n";
        assert!(check_policy(policy, &root, d.path(), &graph).unwrap_err().contains("net.connect"));
        let approved = format!("{policy}\n[dependencies.\"leaf.sal\"]\nallow = [\"net.connect\"]\n");
        assert!(check_policy(&approved, &root, d.path(), &graph).is_ok());
        let alias = format!("{approved}\n[dependencies.\"./leaf.sal\"]\nallow = []\n");
        assert!(check_policy(&alias, &root, d.path(), &graph).is_err());
    }
    #[test]
    fn invalid_grants_fail() {
        assert!(parse_grant(Grant { allow: vec!["fs.*".into()] }).is_err());
        assert!(parse_grant(Grant { allow: vec!["fs.read".into(), "fs.read".into()] }).is_err());
    }
}
