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

/// Experimental delegation contract parser. Kept separate from the active
/// policy until the compiler and native runtime can enforce these contracts.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegationDocument {
    #[serde(default)]
    snapshot_delegations: Vec<RawSnapshotDelegation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSnapshotDelegation {
    sender: String,
    recipient: String,
    start: usize,
    end: usize,
    max_len: usize,
}

pub(crate) fn parse_snapshot_delegations(source: &str, project_root: &Path,
    modules: &BTreeMap<String, ScopedSecurityModule>)
    -> Result<Vec<crate::security_handles::SnapshotDelegationRule>, String>
{
    let document: DelegationDocument = toml::from_str(source).map_err(|e| e.to_string())?;
    let resolve = |name: &str| -> Result<std::path::PathBuf, String> {
        let path = std::fs::canonicalize(project_root.join(name)).map_err(|e| e.to_string())?;
        if !path.to_str().is_some_and(|key| modules.contains_key(key)) {
            return Err(format!("delegation references unaudited module: {name}"));
        }
        Ok(path)
    };
    let mut rules = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw in document.snapshot_delegations {
        let sender = resolve(&raw.sender)?;
        let recipient = resolve(&raw.recipient)?;
        if sender == recipient || raw.start >= raw.end
            || raw.end > crate::security_resources::ResourceBytes::MAX_BYTES
            || raw.max_len == 0 || raw.max_len > raw.end - raw.start {
            return Err("invalid snapshot delegation bounds or owners".into());
        }
        if !seen.insert((sender.clone(), recipient.clone(), raw.start, raw.end, raw.max_len)) {
            return Err("duplicate canonical snapshot delegation".into());
        }
        rules.push(crate::security_handles::SnapshotDelegationRule {
            sender, recipient, start: raw.start, end: raw.end, max_len: raw.max_len,
        });
    }
    Ok(rules)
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

/// A project opts in by placing these files in an ancestor directory.
/// Resolve both the configured project root and the actual source location:
/// changing cwd, using a symlink, or nesting a second policy must not silently
/// select the legacy compiler. The filesystem/project owner is trusted.
pub const POLICY_FILE: &str = "sal.security.toml";
pub const LOCK_FILE: &str = "sal.security.lock";

#[derive(Debug)]
pub struct ProjectSecurity {
    pub root: std::path::PathBuf,
    pub policy: String,
    pub lock: crate::security_lock::SecurityLock,
}

fn marker_exists(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(format!("{}: security marker must be a regular file, not a symlink", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Find the unique opted-in ancestor. An orphan lock is also a marker:
/// deleting only the policy must not silently disable enforcement.
pub fn discover_project(root: &Path, source: Option<&Path>) -> Result<Option<std::path::PathBuf>, String> {
    let canonical = |p: &Path| std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut starts = vec![canonical(root)?];
    if let Some(path) = source {
        let path = canonical(path)?;
        if path.is_dir() { starts.push(path); }
        else if let Some(parent) = path.parent() { starts.push(parent.to_path_buf()); }
    }
    let mut found = std::collections::BTreeSet::new();
    for start in starts {
        for ancestor in start.ancestors() {
            let policy = marker_exists(&ancestor.join(POLICY_FILE))?;
            let lock = marker_exists(&ancestor.join(LOCK_FILE))?;
            if policy || lock { found.insert(ancestor.to_path_buf()); }
        }
    }
    if found.len() > 1 {
        return Err("conflicting security project roots; nested or unrelated policies are not supported".into());
    }
    Ok(found.into_iter().next())
}

pub fn load_project(root: &Path) -> Result<ProjectSecurity, String> {
    let read = |name: &str| -> Result<String, String> {
        let path = root.join(name);
        if !marker_exists(&path)? {
            return Err(format!("{}: required security file missing", path.display()));
        }
        std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
    };
    let policy = read(POLICY_FILE)?;
    let lock = crate::security_lock::SecurityLock::parse(&read(LOCK_FILE)?)?;
    Ok(ProjectSecurity { root: root.to_path_buf(), policy, lock })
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
    fn discovery_covers_source_ancestors_and_orphan_locks() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let nested = project.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let main = nested.join("main.sal");
        std::fs::write(&main, "").unwrap();
        assert!(discover_project(dir.path(), Some(&main)).unwrap().is_none());
        std::fs::write(project.join(POLICY_FILE), "[application]\nallow = []\n").unwrap();
        assert_eq!(discover_project(dir.path(), Some(&main)).unwrap(), Some(project.canonicalize().unwrap()));
        assert!(load_project(&project).is_err());
        std::fs::rename(project.join(POLICY_FILE), project.join(LOCK_FILE)).unwrap();
        assert!(discover_project(&nested, None).unwrap().is_some());
        assert!(load_project(&project).is_err());
        std::fs::write(nested.join(POLICY_FILE), "").unwrap();
        assert!(discover_project(&nested, None).is_err());
    }
    #[test]
    fn invalid_grants_fail() {
        assert!(parse_grant(Grant { allow: vec!["fs.*".into()] }).is_err());
        assert!(parse_grant(Grant { allow: vec!["fs.read".into(), "fs.read".into()] }).is_err());
    }
}

#[cfg(test)]
mod snapshot_delegation_policy_tests {
    use super::*;
    #[test]
    fn resolves_only_audited_modules_and_rejects_invalid_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut modules = BTreeMap::new();
        for name in ["files.sal", "net.sal", "other.sal"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "").unwrap();
            if name != "other.sal" {
                modules.insert(path.canonicalize().unwrap().to_str().unwrap().to_owned(),
                    ScopedSecurityModule { declared: ScopedSet::default(), imports: vec![] });
            }
        }
        let rule = |recipient: &str, start: usize, end: usize, max_len: usize| format!(
            "[[snapshot_delegations]]\nsender = 'files.sal'\nrecipient = '{recipient}'\nstart = {start}\nend = {end}\nmax_len = {max_len}\n");
        let good = rule("net.sal", 1, 4, 2);
        let parsed = parse_snapshot_delegations(&good, dir.path(), &modules).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].recipient, dir.path().join("net.sal").canonicalize().unwrap());
        for bad in [
            rule("other.sal", 1, 4, 2), rule("files.sal", 1, 4, 2),
            rule("net.sal", 4, 1, 2), rule("net.sal", 1, 4, 4),
            rule("net.sal", 1, 4, 0), rule("net.sal", 0, usize::MAX, 1),
            format!("{good}{}", rule("./net.sal", 1, 4, 2)),
        ] {
            assert!(parse_snapshot_delegations(&bad, dir.path(), &modules).is_err(), "{bad}");
        }
    }
}

/// Reference contracts may only be loaded against a separately reviewed
/// graph and the exact ordinary policy plus delegation document. This does
/// not activate delegation in the native compiler.
pub(crate) fn reviewed_snapshot_delegations(
    source: &str, ordinary_policy: &str, project_root: &Path,
    modules: &BTreeMap<String, ScopedSecurityModule>,
    hashes: &BTreeMap<String, String>,
    reviewed: &crate::security_lock::SecurityLock,
) -> Result<Vec<crate::security_handles::SnapshotDelegationRule>, String> {
    let current = crate::security_lock::SecurityLock::from_snapshot(
        modules, hashes, &snapshot_review_payload(ordinary_policy, source))?;
    reviewed.verify(&current)?;
    parse_snapshot_delegations(source, project_root, modules)
}

/// Domain-separated, unambiguous representation for the experimental review.
pub(crate) fn snapshot_review_payload(policy: &str, delegations: &str) -> String {
    format!("SAL-SNAPSHOT-DELEGATION-REVIEW-v1:{}:{}{}", policy.len(), policy, delegations)
}

#[cfg(test)]
mod snapshot_review_tests {
    use super::*;
    #[test]
    fn contract_changes_require_fresh_review_even_if_source_graph_is_identical() {
        let dir = tempfile::tempdir().unwrap();
        let mut modules = BTreeMap::new();
        let mut hashes = BTreeMap::new();
        for name in ["files.sal", "net.sal"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "").unwrap();
            let key = path.canonicalize().unwrap().to_str().unwrap().to_owned();
            modules.insert(key.clone(), ScopedSecurityModule {
                declared: ScopedSet::default(), imports: vec![],
            });
            hashes.insert(key, "test-hash".to_owned());
        }
        let policy = "[application]\nallow = []\n";
        let rules = "[[snapshot_delegations]]\nsender = 'files.sal'\nrecipient = 'net.sal'\nstart = 0\nend = 4\nmax_len = 2\n";
        let lock = crate::security_lock::SecurityLock::from_snapshot(
            &modules, &hashes, &snapshot_review_payload(policy, rules)).unwrap();
        assert_eq!(reviewed_snapshot_delegations(rules, policy, dir.path(),
            &modules, &hashes, &lock).unwrap().len(), 1);
        let changed = rules.replace("max_len = 2", "max_len = 3");
        assert!(reviewed_snapshot_delegations(&changed, policy, dir.path(),
            &modules, &hashes, &lock).is_err());
        assert!(reviewed_snapshot_delegations(rules, "", dir.path(),
            &modules, &hashes, &lock).is_err());
        let ordinary_lock = crate::security_lock::SecurityLock::from_snapshot(
            &modules, &hashes, policy).unwrap();
        assert!(reviewed_snapshot_delegations(rules, policy, dir.path(),
            &modules, &hashes, &ordinary_lock).is_err());
        assert_ne!(snapshot_review_payload("ab", "c"), snapshot_review_payload("a", "bc"));
    }
}
