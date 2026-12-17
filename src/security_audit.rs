//! Experimental source-level import audit, not a sandbox or compiler security mode.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use crate::ast::Item;
use crate::diag::{Diagnostic, ErrorCode};
use crate::security_graph::{ScopedSecurityModule, verify_scoped_imports};

pub fn audit_imports(root: &Path, project_root: &Path) -> Result<(), Vec<Diagnostic>> {
    audited_graph(root, project_root).map(|_| ())
}

pub fn audited_graph(root: &Path, project_root: &Path) -> Result<BTreeMap<String, ScopedSecurityModule>, Vec<Diagnostic>> {
    audited_snapshot(root, project_root).map(|(graph, _)| graph)
}

pub fn audited_snapshot(root: &Path, project_root: &Path) -> Result<(BTreeMap<String, ScopedSecurityModule>, BTreeMap<String, String>), Vec<Diagnostic>> {
    let mut modules = BTreeMap::new();
    let mut hashes = BTreeMap::new();
    let mut visiting = BTreeSet::new();
    visit(root, project_root, &mut modules, &mut hashes, &mut visiting)?;
    verify_scoped_imports(&modules).map_err(|errors| errors.into_iter().map(|message| {
        Diagnostic::new(ErrorCode::EEffect, message, Default::default())
    }).collect::<Vec<_>>())?;
    Ok((modules, hashes))
}

fn visit(path: &Path, project_root: &Path, modules: &mut BTreeMap<String, ScopedSecurityModule>,
    hashes: &mut BTreeMap<String, String>, visiting: &mut BTreeSet<PathBuf>) -> Result<String, Vec<Diagnostic>>
{
    let fail = |message: String| vec![Diagnostic::new(ErrorCode::EEffect, message, Default::default())];
    let path = std::fs::canonicalize(path).map_err(|e| fail(format!("{}: {e}", path.display())))?;
    let key = path.to_str().ok_or_else(|| fail("non-UTF-8 module path".into()))?.to_owned();
    if visiting.contains(&path) {
        return Err(fail(format!("import cycle: {key}")));
    }
    if modules.contains_key(&key) { return Ok(key); }
    visiting.insert(path.clone());
    let source = std::fs::read_to_string(&path).map_err(|e| fail(format!("{key}: {e}")))?;
    use sha2::{Digest, Sha256};
    hashes.insert(key.clone(), hex::encode(Sha256::digest(source.as_bytes())));
    let (requirements, _) = crate::security_requirements::audit_source(&source)
        .map_err(|mut d| { d.message = format!("{key}: {}", d.message); vec![d] })?;
    let program = crate::parser::parse_source_module(&source)
        .map_err(|mut d| { d.message = format!("{key}: {}", d.message); vec![d] })?;
    let used = crate::security_scan::source_requests(&program.program);
    let missing = used.missing_from(&requirements.scoped);
    if !missing.is_empty() {
        let names = missing.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ");
        return Err(fail(format!("{key}: sensitive source operations without declaration: {names}")));
    }
    let mut imports = Vec::new();
    for item in &program.program.items {
        if let Item::Import(imp) = item {
            let resolved = crate::modules::resolve_import_path_with_manifest(&imp.path, &path, project_root)
                .ok_or_else(|| vec![Diagnostic::new(ErrorCode::EType,
                    format!("{key}: import not found: {}", imp.path), imp.span)])?;
            let child = visit(&resolved, project_root, modules, hashes, visiting)?;
            let allowance = crate::security_requirements::import_grant(&program, imp).map_err(|d| vec![d])?;
            crate::security_graph::verify_import_allowance(&key, &child,
                &requirements.scoped, &modules[&child].declared, &allowance)
                .map_err(|message| vec![Diagnostic::new(ErrorCode::EEffect, message, imp.span)])?;
            imports.push(child);
        }
    }
    visiting.remove(&path);
    modules.insert(key.clone(), ScopedSecurityModule { declared: requirements.scoped, imports });
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_files_reject_missing_transitive_grant() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("leaf.sal"), "requires\n    net.connect\nfn leaf() -> Int\n    0\n").unwrap();
        std::fs::write(p.join("middle.sal"), "import \"leaf.sal\"\nfn middle() -> Int\n    0\n").unwrap();
        std::fs::write(p.join("main.sal"), "requires\n    net.connect\nimport \"middle.sal\" allow net.connect\nfn main() -> Int\n    0\n").unwrap();
        let errors = audit_imports(&p.join("main.sal"), p).unwrap_err();
        assert!(errors.iter().any(|d| d.message.contains("middle.sal") && d.message.contains("net.connect")));
        std::fs::write(p.join("middle.sal"), "requires\n    net.connect\nimport \"leaf.sal\" allow net.connect\nfn middle() -> Int\n    0\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_ok());
    }
    #[test]
    fn privileged_parent_does_not_authorize_child_operations() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("leaf.sal"), "fn leaf() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
        std::fs::write(p.join("main.sal"), "requires\n    fs.read\nimport \"leaf.sal\" allow fs.read\nfn main() -> Int\n    0\n").unwrap();
        let errors = audit_imports(&p.join("main.sal"), p).unwrap_err();
        assert!(errors.iter().any(|d| d.message.contains("leaf.sal") && d.message.contains("fs.read")));
        std::fs::write(p.join("leaf.sal"), "requires\n    fs.read\nfn leaf() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_ok());
    }
    #[test]
    fn scoped_imports_preserve_resource_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("leaf.sal"), "requires\n    fs.read(\"/data/private/\")\nfn leaf() -> Int\n    0\n").unwrap();
        std::fs::write(p.join("main.sal"), "requires\n    fs.read(\"/data/images/\")\nimport \"leaf.sal\" allow fs.read(\"/data/images/\")\nfn main() -> Int\n    0\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_err());
        std::fs::write(p.join("main.sal"), "requires\n    fs.read(\"/data/\")\nimport \"leaf.sal\" allow fs.read(\"/data/\")\nfn main() -> Int\n    0\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_ok());
    }
    #[test]
    fn scoped_grant_covers_only_matching_literal_operation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("main.sal"), "requires\n    fs.read(\"/data/\")\nfn main() -> String ! io, alloc\n    read_file(\"/data/a\")\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_ok());
        std::fs::write(p.join("main.sal"), "requires\n    fs.read(\"/data/\")\nfn main() -> String ! io, alloc\n    read_file(\"/outside/a\")\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_err());
    }
    #[test]
    fn unresolved_import_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::write(p.join("main.sal"), "import \"absent.sal\"\n").unwrap();
        assert!(audit_imports(&p.join("main.sal"), p).is_err());
    }
}
