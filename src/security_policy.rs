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
