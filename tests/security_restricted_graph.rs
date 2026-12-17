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

fn compile_opts(root: &std::path::Path, skip_link: bool) -> sal_compiler::compile::CompileOptions {
    sal_compiler::compile::CompileOptions {
        toolchain: sal_compiler::target::Toolchain::new(sal_compiler::target::Target::Linux),
        output: Some(root.join("restricted-test")),
        release: false, instrument: false, device: "cpu".into(),
        project_root: root.to_path_buf(), skip_link,
    }
}

#[test]
fn compilation_rejects_stale_review_before_emission() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    fs::write(&main, "fn main() -> Int\n    1\n").unwrap();
    let errors = compile_restricted_file(&main, &compile_opts(dir.path(), true), EMPTY_POLICY, &lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("source changed")));
    assert!(!dir.path().join("target").exists());
}

#[test]
fn native_manifest_is_rejected_before_invoking_toolchain() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    fs::write(dir.path().join("Sal.toml"), "[rust.untrusted]\npath = \"no-such-crate\"\n").unwrap();
    let mut opts = compile_opts(dir.path(), false);
    opts.toolchain.cc = dir.path().join("no-such-compiler");
    let errors = compile_restricted_file(&main, &opts, EMPTY_POLICY, &lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("Rust build hooks")));
    assert!(!dir.path().join("target").exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_scalar_binary_ignores_project_runtime_and_returns_status() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    // Native execution is exercised when the configured toolchain is installed.
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping native restricted execution: clang unavailable");
        return;
    }
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    42\n").unwrap();
    // The ordinary linker would attempt to compile this intentionally invalid
    // project-controlled runtime. Restricted linking must never consult it.
    fs::create_dir(dir.path().join("runtime")).unwrap();
    fs::write(dir.path().join("runtime/sal_runtime.c"), "#error untrusted runtime\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, EMPTY_POLICY, &lock).unwrap();
    let status = std::process::Command::new(artifacts.binary.unwrap()).status().unwrap();
    assert_eq!(status.code(), Some(42));
}
