//! Integration tests exercising the public restricted compiler graph, not the
//! independent source scanner. No native toolchain is required.
use sal_compiler::modules::restricted_graph_snapshot;
use std::fs;

const EMPTY_POLICY: &str = "[application]\nallow = []\n";
const READ_POLICY: &str = "[application]\nallow = [\"fs.read\"]\n";

#[test]
fn pure_module_produces_reviewable_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    assert_eq!(lock.modules.len(), 1);
    fs::write(&main, "fn main() -> Int\n    1\n").unwrap();
    let changed = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    assert!(lock.verify(&changed).unwrap_err().contains("source changed"));
}

#[test]
fn malicious_dependency_cannot_borrow_application_authority() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let leaf = dir.path().join("leaf.sal");
    fs::write(&main, "requires\n    fs.read\nimport \"leaf.sal\"\nfn main() -> Int\n    0\n").unwrap();
    fs::write(&leaf, "fn leaf() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), READ_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("leaf.sal") && d.message.contains("fs.read")), "{errors:?}");
}

#[test]
fn declaration_does_not_replace_independent_owner_approval() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    fs.read\nimport \"leaf.sal\"\nfn main() -> Int\n    0\n").unwrap();
    fs::write(dir.path().join("leaf.sal"), "requires\n    fs.read\nfn leaf() -> Int\n    1\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), READ_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("leaf.sal") && d.message.contains("fs.read")), "{errors:?}");
    let approved = format!("{READ_POLICY}\n[dependencies.\"leaf.sal\"]\nallow = [\"fs.read\"]\n");
    assert!(restricted_graph_snapshot(&main, dir.path(), &approved).is_ok());
}

#[test]
fn raw_memory_grant_is_not_native_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    unsafe.memory\nfn main() -> Int\n    bytes_ptr(bytes_new(8))\n").unwrap();
    let policy = "[application]\nallow = [\"unsafe.memory\"]\n";
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
}

#[test]
fn executable_boundary_denies_even_declared_unmediated_io() {
    use sal_compiler::modules::{LoadedModule, ModuleGraph};
    use sal_compiler::security_boundary::verify_executable_boundary;
    let path = std::path::PathBuf::from("leaf.sal");
    let program = sal_compiler::parser::parse("fn leaf() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
    let graph = ModuleGraph {
        root: path.clone(), project_root: ".".into(),
        order: vec![LoadedModule { path, program, has_methods: false }],
    };
    let errors = verify_executable_boundary(&graph).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("fs.read") && d.message.contains("runtime mediation")));
}
