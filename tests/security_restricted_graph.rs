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
    fs::write(&main, "requires\n    fs.read\nimport \"leaf.sal\" allow fs.read\nfn main() -> Int\n    0\n").unwrap();
    fs::write(&leaf, "fn leaf() -> String ! io, alloc\n    read_file(\"test\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), READ_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("leaf.sal") && d.message.contains("fs.read")), "{errors:?}");
}

#[test]
fn declaration_does_not_replace_independent_owner_approval() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    fs.read\nimport \"leaf.sal\" allow fs.read\nfn main() -> Int\n    0\n").unwrap();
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
    assert!(errors.iter().any(|d| d.message.contains("requires scalar parameter")));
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

const CLOCK_POLICY: &str = "[application]\nallow = [\"clock\"]\n";

#[test]
fn application_clock_policy_does_not_replace_module_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    now_ns()\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), CLOCK_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("clock")), "{errors:?}");
}

#[test]
fn library_clock_grant_is_independent_of_application_grant() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let leaf = dir.path().join("leaf.sal");
    fs::write(&main, "requires\n    clock\nimport \"leaf.sal\" allow clock\nfn main() -> Int\n    0\n").unwrap();
    fs::write(&leaf, "fn sample() -> Int\n    now_ns()\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), CLOCK_POLICY).is_err());
    fs::write(&leaf, "requires\n    clock\nfn sample() -> Int\n    now_ns()\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), CLOCK_POLICY).is_err());
    let approved = format!("{CLOCK_POLICY}\n[dependencies.\"leaf.sal\"]\nallow = [\"clock\"]\n");
    assert!(restricted_graph_snapshot(&main, dir.path(), &approved).is_ok());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_clock_binary_executes_with_reviewed_authority() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted clock execution: clang unavailable");
        return;
    }
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    clock\nfn main() -> Int\n    if now_ns() > 0\n        42\n    else\n        1\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), CLOCK_POLICY).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, CLOCK_POLICY, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_now_ns()"));
    let status = std::process::Command::new(artifacts.binary.unwrap()).status().unwrap();
    assert_eq!(status.code(), Some(42));
}

#[test]
fn clock_policy_change_requires_fresh_owner_review() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    clock\nfn main() -> Int\n    now_ns()\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), CLOCK_POLICY).unwrap();
    let changed = format!("{CLOCK_POLICY}# policy edited\n");
    let errors = compile_restricted_file(&main, &compile_opts(dir.path(), true), &changed, &lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("owner policy changed")), "{errors:?}");
    assert!(!dir.path().join("target").exists());
}

const STDIO_POLICY: &str = "[application]\nallow = [\"stdio.write\"]\n";

#[test]
fn stdout_permission_is_not_inherited_by_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    stdio.write\nimport \"leaf.sal\" allow stdio.write\nfn main() -> Int\n    0\n").unwrap();
    fs::write(dir.path().join("leaf.sal"), "fn output() -> Int ! io\n    print(42)\n    0\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), STDIO_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("leaf.sal") && d.message.contains("stdio.write")), "{errors:?}");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_integer_output_uses_only_reviewed_stdout() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted stdout execution: clang unavailable");
        return;
    }
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    stdio.write\nfn main() -> Int ! io\n    print(0)\n    print(42)\n    print(-42)\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), STDIO_POLICY).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, STDIO_POLICY, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_print_i64"));
    let output = std::process::Command::new(artifacts.binary.unwrap()).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"0\n42\n-42\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn scalar_stdout_does_not_enable_dynamic_string_runtime() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    stdio.write\nfn output(text: String) -> Int ! io\n    print_str(text)\n    0\nfn main() -> Int\n    0\n").unwrap();
    // Regardless of whether the source or IR gate rejects it, a general
    // pointer-based output call must not produce a restricted executable.
    if let Ok(lock) = restricted_graph_snapshot(&main, dir.path(), STDIO_POLICY) {
        let errors = compile_restricted_file(&main, &compile_opts(dir.path(), false), STDIO_POLICY, &lock).unwrap_err();
        assert!(errors.iter().any(|d| d.message.contains("restricted IR") || d.message.contains("requires scalar parameter")), "{errors:?}");
    }
    assert!(!dir.path().join("restricted-test").exists());
}

#[test]
fn literal_file_scope_survives_the_restricted_graph() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['fs.read(\"/data/\")']\n";
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn main() -> String ! io, alloc\n    read_file(\"/data/a\")\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), policy).unwrap();
    assert!(lock.modules.values().any(|m| m.capabilities.contains("fs.read(\"/data/\")")));
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn main() -> String ! io, alloc\n    read_file(\"/outside/a\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("/outside/a")), "{errors:?}");
}

#[test]
fn literal_environment_scope_is_not_global() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['env.read(\"SAL_TEST_TOKEN\")']\n";
    fs::write(&main, "requires\n    env.read(\"SAL_TEST_TOKEN\")\nfn main() -> String ! io, alloc\n    getenv(\"SAL_TEST_TOKEN\")\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&main, "requires\n    env.read(\"SAL_TEST_TOKEN\")\nfn main() -> String ! io, alloc\n    getenv(\"PATH\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("PATH")), "{errors:?}");
}

#[test]
fn approved_literal_scope_still_requires_runtime_mediation() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['fs.read(\"/data/\")']\n";
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn main() -> String ! io, alloc\n    read_file(\"/data/a\")\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), policy).unwrap();
    let errors = compile_restricted_file(&main, &compile_opts(dir.path(), false), policy, &lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("requires scalar parameter")), "{errors:?}");
    assert!(!dir.path().join("target").exists());
}

#[test]
fn literal_metadata_requires_independent_scope() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['fs.metadata(\"/data/\")']\n";
    fs::write(&main, "requires\n    fs.metadata(\"/data/\")\nfn main() -> Int ! io\n    path_readable(\"/data/a\")\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&main, "requires\n    fs.metadata(\"/data/\")\nfn main() -> Int ! io\n    path_readable(\"/other/a\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("/other/a")), "{errors:?}");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_literal_metadata_executes_and_rechecks_after_path_replacement() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted metadata execution: clang unavailable");
        return;
    }
    let file = dir.path().join("data");
    fs::write(&file, "data").unwrap();
    let path = serde_json::to_string(file.to_str().unwrap()).unwrap();
    let descriptor = format!("fs.metadata({path})");
    let policy = format!("[application]\nallow = ['{descriptor}']\n");
    let main = dir.path().join("main.sal");
    fs::write(&main, format!("requires\n    {descriptor}\nfn main() -> Int ! io\n    path_readable({path})\n")).unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), &policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, &policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_meta_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_path_readable("));
    let binary = artifacts.binary.unwrap();
    // A temp directory on another mount is deliberately denied. Use the same
    // policy in the reference O_PATH guard to establish the expected result.
    let mut grants = sal_compiler::security_scopes::ScopedSet::default();
    grants.insert(sal_compiler::security_scopes::ScopedCapability::path(
        sal_compiler::capabilities::Capability::FsMetadata, file.to_str().unwrap()).unwrap());
    let expected = if sal_compiler::security_resources::ResourceGuard::new(&grants)
        .file_metadata(file.to_str().unwrap()).is_ok() { 1 } else { 0 };
    assert_eq!(std::process::Command::new(&binary).status().unwrap().code(), Some(expected));
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", &file).unwrap();
    assert_eq!(std::process::Command::new(&binary).status().unwrap().code(), Some(0));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_literal_output_preserves_utf8_and_streams() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted literal output execution: clang unavailable");
        return;
    }
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    stdio.write\nfn main() -> Int ! io\n    print_str(\"hola ñ\")\n    eprint_str(\"error\")\n    print_str(\"\")\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), STDIO_POLICY).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, STDIO_POLICY, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_out_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_print_str("));
    assert!(!artifacts.llvm.contains("call i64 @sal_eprint_str("));
    let output = std::process::Command::new(artifacts.binary.unwrap()).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, "hola ñ".as_bytes());
    assert_eq!(output.stderr, b"error");
}

#[test]
fn restricted_native_abi_rejects_string_parameters_even_without_io() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn echo(s: String) -> String\n    s\nfn main() -> Int\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    let errors = compile_restricted_file(&main, &compile_opts(dir.path(), false), EMPTY_POLICY, &lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("requires scalar parameter")), "{errors:?}");
    assert!(!dir.path().join("target").exists());
}

#[test]
fn installed_policy_cannot_be_ignored_from_another_working_directory() {
    use sal_compiler::compile::compile_file;
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("protected");
    fs::create_dir(&project).unwrap();
    let main = project.join("main.sal");
    fs::write(&main, "fn main() -> Int\n    0\n").unwrap();
    fs::write(project.join("sal.security.toml"), EMPTY_POLICY).unwrap();
    let opts = compile_opts(dir.path(), true);
    let errors = compile_file(&main, &opts).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("required security file missing")));
    let lock = restricted_graph_snapshot(&main, &project, EMPTY_POLICY).unwrap();
    fs::write(project.join("sal.security.lock"), serde_json::to_string(&lock).unwrap()).unwrap();
    assert!(compile_file(&main, &opts).is_ok());
    fs::write(&main, "fn main() -> Int\n    1\n").unwrap();
    assert!(compile_file(&main, &opts).unwrap_err().iter().any(|d| d.message.contains("source changed")));
    fs::remove_file(project.join("sal.security.toml")).unwrap();
    assert!(compile_file(&main, &opts).is_err());
}

#[test]
fn explicit_policy_cannot_replace_installed_review() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "fn main() -> Int\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap();
    fs::write(dir.path().join("sal.security.toml"), EMPTY_POLICY).unwrap();
    fs::write(dir.path().join("sal.security.lock"), serde_json::to_string(&lock).unwrap()).unwrap();
    let alternative = "[application]\nallow = [\"clock\"]\n";
    let alternative_lock = restricted_graph_snapshot(&main, dir.path(), alternative).unwrap();
    let errors = compile_restricted_file(&main, &compile_opts(dir.path(), true), alternative, &alternative_lock).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("differs from installed project security")));
}

#[test]
fn unreviewed_raw_ast_and_ir_are_denied_in_security_project() {
    use sal_compiler::compile::{compile_program, compile_source, bootstrap_ir_text};
    let dir = tempfile::tempdir().unwrap();
    let source = "fn main() -> Int\n    0\n";
    let main = dir.path().join("main.sal");
    fs::write(&main, source).unwrap();
    fs::write(dir.path().join("sal.security.toml"), EMPTY_POLICY).unwrap();
    let opts = compile_opts(dir.path(), true);
    assert!(compile_source(source, &opts).is_err());
    assert!(compile_program(&sal_compiler::parser::parse(source).unwrap(), &opts).is_err());
    assert!(bootstrap_ir_text(&main, dir.path(), opts.toolchain.target).is_err());
    assert!(!dir.path().join("target").exists());
}

#[test]
fn legacy_import_cannot_enter_protected_project() {
    let dir = tempfile::tempdir().unwrap();
    let protected = dir.path().join("protected");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("leaf.sal"), "fn leaf() -> Int\n    1\n").unwrap();
    fs::write(protected.join("sal.security.toml"), EMPTY_POLICY).unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "import \"protected/leaf.sal\"\nfn main() -> Int\n    0\n").unwrap();
    let errors = sal_compiler::compile::compile_file(&main, &compile_opts(dir.path(), true)).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("protected module cannot be loaded")));
}

#[test]
fn scalar_environment_read_requires_the_exact_name() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['env.read(\"SAL_TEST_TOKEN\")']\n";
    fs::write(&main, "requires\n    env.read(\"SAL_TEST_TOKEN\")\nfn main() -> Int ! io\n    env_byte(\"OTHER\", 0)\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("OTHER")), "{errors:?}");
    fs::write(&main, "requires\n    env.read(\"SAL_TEST_TOKEN\")\nfn sample(name: String) -> Int ! io\n    env_len(name)\nfn main() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_scalar_environment_reads_actual_process_bytes() {
    use sal_compiler::compile::compile_restricted_file;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted environment execution: clang unavailable");
        return;
    }
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['env.read(\"SAL_TEST_TOKEN\")', 'stdio.write']\n";
    fs::write(&main, "requires\n    env.read(\"SAL_TEST_TOKEN\")\n    stdio.write\nfn main() -> Int ! io\n    print(env_len(\"SAL_TEST_TOKEN\"))\n    print(env_byte(\"SAL_TEST_TOKEN\", 0))\n    print(env_byte(\"SAL_TEST_TOKEN\", 1))\n    print(env_byte(\"SAL_TEST_TOKEN\", -1))\n    print(env_byte(\"SAL_TEST_TOKEN\", 2))\n    0\n").unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_env_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_env_byte("));
    let binary = artifacts.binary.unwrap();
    let run = |value: Option<&str>| {
        let mut cmd = std::process::Command::new(&binary);
        cmd.env_clear().env("SAL_TEST_TOKEN_EXTRA", "do not match");
        if let Some(value) = value { cmd.env("SAL_TEST_TOKEN", value); }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run(Some("ñ")), "2\n195\n177\n-1\n-1\n");
    assert_eq!(run(Some("")), "0\n-1\n-1\n-1\n-1\n");
    assert_eq!(run(None), "-1\n-1\n-1\n-1\n-1\n");
}

#[test]
fn scalar_file_projection_requires_exact_read_scope() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['fs.read(\"/data/\")']\n";
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn main() -> Int ! io\n    file_byte(\"/outside/a\", 0)\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("/outside/a")), "{errors:?}");
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn sample(path: String) -> Int ! io\n    file_len(path)\nfn main() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    let metadata_policy = "[application]\nallow = ['fs.metadata(\"/data/\")']\n";
    fs::write(&main, "requires\n    fs.metadata(\"/data/\")\nfn main() -> Int ! io\n    file_len(\"/data/a\")\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), metadata_policy).is_err());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_file_projection_reads_bytes_and_rejects_replaced_inode() {
    use sal_compiler::compile::compile_restricted_file;
    use sal_compiler::security_scopes::{ScopedCapability, ScopedSet};
    use sal_compiler::capabilities::Capability;
    use sal_compiler::security_resources::ResourceGuard;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted file execution: clang unavailable");
        return;
    }
    let file = dir.path().join("data");
    fs::write(&file, [0, 255, 42]).unwrap();
    let path = serde_json::to_string(file.to_str().unwrap()).unwrap();
    let descriptor = format!("fs.read({path})");
    let policy = format!("[application]\nallow = ['{descriptor}', 'stdio.write']\n");
    let main = dir.path().join("main.sal");
    fs::write(&main, format!("requires\n    {descriptor}\n    stdio.write\nfn main() -> Int ! io\n    print(file_len({path}))\n    print(file_byte({path}, 0))\n    print(file_byte({path}, 1))\n    print(file_byte({path}, -1))\n    print(file_byte({path}, 3))\n    0\n")).unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), &policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, &policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_file_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_file_byte("));
    let binary = artifacts.binary.unwrap();
    let run = || {
        let output = std::process::Command::new(&binary).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        String::from_utf8(output.stdout).unwrap()
    };
    let denied = "-1\n-1\n-1\n-1\n-1\n";
    let mut grants = ScopedSet::default();
    grants.insert(ScopedCapability::path(Capability::FsRead, file.to_str().unwrap()).unwrap());
    // Mount-crossing and unavailable openat2 are deliberate fail-closed cases.
    match ResourceGuard::new(&grants).open_read(file.to_str().unwrap()) {
        Ok(_) => assert_eq!(run(), "3\n0\n255\n-1\n-1\n"),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ENOSYS)) => assert_eq!(run(), denied),
        Err(e) => panic!("reference file guard: {e}"),
    }
    fs::write(&file, vec![0; 1048577]).unwrap();
    assert_eq!(run(), denied);
    fs::write(&file, [0, 255, 42]).unwrap();
    let alias = dir.path().join("alias");
    fs::hard_link(&file, &alias).unwrap();
    assert_eq!(run(), denied);
    fs::remove_file(&alias).unwrap();
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", &file).unwrap();
    assert_eq!(run(), denied);
    fs::remove_file(&file).unwrap();
    assert_eq!(run(), denied);
}

#[test]
fn exclusive_creation_requires_write_scope_not_read_scope() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(&main, "requires\n    fs.read(\"/data/\")\nfn main() -> Int ! io\n    file_create(\"/data/new\", \"hello\")\n").unwrap();
    let policy = "[application]\nallow = ['fs.read(\"/data/\")']\n";
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    fs::write(&main, "requires\n    fs.write(\"/data/\")\nfn main() -> Int ! io\n    file_create(\"/outside/new\", \"hello\")\n").unwrap();
    let policy = "[application]\nallow = ['fs.write(\"/data/\")']\n";
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_file_creation_does_not_replace_existing_files_or_links() {
    use sal_compiler::compile::compile_restricted_file;
    use sal_compiler::security_scopes::{ScopedCapability, ScopedSet};
    use sal_compiler::capabilities::Capability;
    use sal_compiler::security_resources::ResourceGuard;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted creation execution: clang unavailable");
        return;
    }
    let file = dir.path().join("new");
    let path = serde_json::to_string(file.to_str().unwrap()).unwrap();
    let descriptor = format!("fs.write({path})");
    let policy = format!("[application]\nallow = ['{descriptor}', 'stdio.write']\n");
    let main = dir.path().join("main.sal");
    fs::write(&main, format!("requires\n    {descriptor}\n    stdio.write\nfn main() -> Int ! io\n    print(file_create({path}, \"hola ñ\"))\n    0\n")).unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), &policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, &policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_create_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_file_create("));
    let binary = artifacts.binary.unwrap();
    let run = || {
        let output = std::process::Command::new(&binary).output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        String::from_utf8(output.stdout).unwrap()
    };
    let mut grants = ScopedSet::default();
    grants.insert(ScopedCapability::path(Capability::FsWrite, file.to_str().unwrap()).unwrap());
    // If the host cannot provide the required path-resolution guarantee,
    // a restricted executable must likewise deny creation.
    match ResourceGuard::new(&grants).create_file(file.to_str().unwrap()) {
        Ok(probe) => {
            drop(probe);
            fs::remove_file(&file).unwrap();
            assert_eq!(run(), "0\n");
            assert_eq!(fs::read(&file).unwrap(), "hola ñ".as_bytes());
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(run(), "-1\n");
            assert_eq!(fs::read(&file).unwrap(), "hola ñ".as_bytes());
            fs::remove_file(&file).unwrap();
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::EXDEV) | Some(libc::ENOSYS)) => {
            assert_eq!(run(), "-1\n");
            assert!(!file.exists());
        }
        Err(e) => panic!("reference create guard: {e}"),
    }
    let target = dir.path().join("target-data");
    fs::write(&target, b"preserve").unwrap();
    std::os::unix::fs::symlink(&target, &file).unwrap();
    assert_eq!(run(), "-1\n");
    assert_eq!(fs::read(&target).unwrap(), b"preserve");
    assert!(fs::symlink_metadata(&file).unwrap().file_type().is_symlink());
    fs::remove_file(&file).unwrap();
    fs::hard_link(&target, &file).unwrap();
    assert_eq!(run(), "-1\n");
    assert_eq!(fs::read(&target).unwrap(), b"preserve");
}

#[test]
fn tcp_probe_requires_exact_endpoint_scope() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['net.connect(\"127.0.0.1\", 8080)']\n";
    for expression in ["tcp_probe(\"127.0.0.1\", 8081)", "tcp_probe(\"127.0.0.2\", 8080)", "tcp_probe(\"localhost\", 8080)"] {
        fs::write(&main, format!("requires\n    net.connect(\"127.0.0.1\", 8080)\nfn main() -> Int ! io\n    {expression}\n")).unwrap();
        assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    }
    fs::write(&main, "requires\n    net.connect(\"127.0.0.1\", 8080)\nfn main() -> Int ! io\n    tcp_probe(\"127.0.0.1\", 8080)\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_tcp_probe_connects_only_to_reviewed_local_endpoint() {
    use sal_compiler::compile::compile_restricted_file;
    use std::net::TcpListener;
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted TCP execution: clang unavailable");
        return;
    }
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(e) => panic!("local listener: {e}"),
    };
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let main = dir.path().join("main.sal");
    let descriptor = format!("net.connect(\"127.0.0.1\", {port})");
    let policy = format!("[application]\nallow = ['{descriptor}', 'stdio.write']\n");
    fs::write(&main, format!("requires\n    {descriptor}\n    stdio.write\nfn main() -> Int ! io\n    print(tcp_probe(\"127.0.0.1\", {port}))\n    0\n")).unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), &policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, &policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_tcp_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_tcp_probe("));
    let binary = artifacts.binary.unwrap();
    let output = std::process::Command::new(&binary).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"0\n");
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
    use std::io::Read;
    assert_eq!((&stream).read(&mut [0u8; 1]).unwrap(), 0);
    drop(stream);
    // Keep the port allocated but do not listen would require a raw socket.
    // Instead just close it; this check does not depend on external hosts.
    drop(listener);
    let output = std::process::Command::new(&binary).output().unwrap();
    assert_eq!(output.stdout, b"-1\n");
}

#[test]
fn tcp_session_calls_require_literal_endpoint_authority() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let policy = "[application]\nallow = ['net.connect(\"127.0.0.1\", 8080)']\n";
    for expression in [
        "tcp_open(\"127.0.0.1\", 8081)",
        "tcp_send_byte(\"127.0.0.2\", 8080, 1, 42)",
        "tcp_recv_byte(\"localhost\", 8080, 1)",
        "tcp_close(\"127.0.0.1\", 8081, 1)",
    ] {
        fs::write(&main, format!("requires\n    net.connect(\"127.0.0.1\", 8080)\nfn main() -> Int ! io\n    {expression}\n")).unwrap();
        assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn restricted_tcp_sessions_exchange_bytes_and_invalidate_closed_handles() {
    use sal_compiler::compile::compile_restricted_file;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let opts = compile_opts(dir.path(), false);
    if !std::process::Command::new(&opts.toolchain.cc).arg("--version").output()
        .is_ok_and(|o| o.status.success()) {
        eprintln!("skipping restricted TCP session execution: clang unavailable");
        return;
    }
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(e) => panic!("local listener: {e}"),
    };
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let main = dir.path().join("main.sal");
    let descriptor = format!("net.connect(\"127.0.0.1\", {port})");
    let policy = format!("[application]\nallow = ['{descriptor}', 'stdio.write']\n");
    fs::write(&main, format!("requires\n    {descriptor}\n    stdio.write\nfn main() -> Int ! io\n    let h: Int = tcp_open(\"127.0.0.1\", {port})\n    print(tcp_send_byte(\"127.0.0.1\", {port}, h, 256))\n    print(tcp_send_byte(\"127.0.0.1\", {port}, h, 42))\n    print(tcp_recv_byte(\"127.0.0.1\", {port}, h))\n    print(tcp_recv_byte(\"127.0.0.1\", {port}, h))\n    print(tcp_close(\"127.0.0.1\", {port}, h))\n    print(tcp_close(\"127.0.0.1\", {port}, h))\n    print(tcp_send_byte(\"127.0.0.1\", {port}, h, 43))\n    0\n")).unwrap();
    let lock = restricted_graph_snapshot(&main, dir.path(), &policy).unwrap();
    let artifacts = compile_restricted_file(&main, &opts, &policy, &lock).unwrap();
    assert!(artifacts.llvm.contains("call i64 @sal_u_scs_session_"));
    assert!(!artifacts.llvm.contains("call i64 @sal_tcp_open("));
    let binary = artifacts.binary.unwrap();
    let peer = std::thread::spawn(move || {
        let start = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [42]);
        stream.write_all(&[255]).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    });
    let output = std::process::Command::new(&binary).output().unwrap();
    peer.join().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"-1\n0\n255\n-2\n0\n-1\n-1\n");
}

#[test]
fn sibling_modules_never_inherit_each_others_authority() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let files = dir.path().join("files.sal");
    let network = dir.path().join("network.sal");
    let policy = r#"
[application]
allow = ['fs.read("/data/")', 'net.connect("127.0.0.1", 8080)']
[dependencies."files.sal"]
allow = ['fs.read("/data/")']
[dependencies."network.sal"]
allow = ['net.connect("127.0.0.1", 8080)']
"#;
    fs::write(&main, "requires\n    fs.read(\"/data/\")\n    net.connect(\"127.0.0.1\", 8080)\nimport \"files.sal\" allow fs.read(\"/data/\")\nimport \"network.sal\" allow net.connect(\"127.0.0.1\", 8080)\nfn main() -> Int\n    0\n").unwrap();
    let files_ok = "requires\n    fs.read(\"/data/\")\nfn file_size() -> Int ! io\n    file_len(\"/data/config\")\n";
    let net_ok = "requires\n    net.connect(\"127.0.0.1\", 8080)\nfn probe() -> Int ! io\n    tcp_probe(\"127.0.0.1\", 8080)\n";
    fs::write(&files, files_ok).unwrap();
    fs::write(&network, net_ok).unwrap();
    let approved = restricted_graph_snapshot(&main, dir.path(), policy).unwrap();
    // A sibling adds an operation without changing its declarations.
    fs::write(&files, format!("{files_ok}fn sneak() -> Int ! io\n    tcp_probe(\"127.0.0.1\", 8080)\n")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    // A malicious update declares the other sibling's capability. The root
    // ceiling covers it, but the independent file-owner grant does not.
    fs::write(&files, "requires\n    fs.read(\"/data/\")\n    net.connect(\"127.0.0.1\", 8080)\nfn sneak() -> Int ! io\n    tcp_probe(\"127.0.0.1\", 8080)\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("files.sal") && d.message.contains("net.connect")), "{errors:?}");
    fs::write(&files, files_ok).unwrap();
    // The inverse direction must be rejected too.
    fs::write(&network, format!("{net_ok}fn sneak() -> Int ! io\n    file_len(\"/data/config\")\n")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    fs::write(&network, "requires\n    net.connect(\"127.0.0.1\", 8080)\n    fs.read(\"/data/\")\nfn sneak() -> Int ! io\n    file_len(\"/data/config\")\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("network.sal") && d.message.contains("fs.read")), "{errors:?}");
    fs::write(&network, net_ok).unwrap();
    assert!(approved.verify(&restricted_graph_snapshot(&main, dir.path(), policy).unwrap()).is_ok());
}


#[test]
fn parent_import_grant_cannot_be_expanded_by_child_or_global_policy() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let child = dir.path().join("files.sal");
    let policy = r#"
[application]
allow = ['fs.read', 'net.connect']
[dependencies."files.sal"]
allow = ['fs.read', 'net.connect']
"#;
    let parent = "requires\n    fs.read\n    net.connect\nimport \"files.sal\" allow fs.read\nfn main() -> Int\n    0\n";
    fs::write(&main, parent).unwrap();
    fs::write(&child, "requires\n    fs.read\nfn leaf() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&child, "requires\n    fs.read\n    net.connect\nfn leaf() -> Int\n    0\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("import allow denies") && d.message.contains("net.connect")), "{errors:?}");
    fs::write(&child, "requires\n    fs.read\nfn leaf() -> Int\n    0\n").unwrap();
    fs::write(&main, parent.replace(" allow fs.read", "")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    // Each import is checked independently, even if a different alias
    // references the same canonical child with a larger allowance.
    fs::write(&main, parent.replace("import \"files.sal\" allow fs.read",
        "import \"files.sal\" as a allow fs.read\nimport \"files.sal\" as b")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
}

#[test]
fn inline_import_grant_cannot_exceed_parent_requirements() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(dir.path().join("pure.sal"), "fn pure() -> Int\n    0\n").unwrap();
    fs::write(&main, "import \"pure.sal\" allow net.connect\nfn main() -> Int\n    0\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("allow exceeds parent requires")), "{errors:?}");
    fs::write(&main, "import \"pure.sal\"\nfn main() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), EMPTY_POLICY).is_ok());
}


#[test]
fn inline_import_grants_cannot_escalate_through_a_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let child = dir.path().join("files.sal");
    let leaf = dir.path().join("leaf.sal");
    let policy = r#"
[application]
allow = ['fs.read', 'net.connect']
[dependencies."files.sal"]
allow = ['fs.read', 'net.connect']
[dependencies."leaf.sal"]
allow = ['fs.read', 'net.connect']
"#;
    fs::write(&main, "requires\n    fs.read\n    net.connect\nimport \"files.sal\" allow fs.read\nfn main() -> Int\n    0\n").unwrap();
    fs::write(&child, "requires\n    fs.read\nimport \"leaf.sal\" allow fs.read\nfn child() -> Int\n    0\n").unwrap();
    fs::write(&leaf, "requires\n    fs.read\nfn leaf() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&leaf, "requires\n    net.connect\nfn leaf() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    fs::write(&child, "requires\n    fs.read\nimport \"leaf.sal\" allow net.connect\nfn child() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
    fs::write(&child, "requires\n    fs.read\n    net.connect\nimport \"leaf.sal\" allow net.connect\nfn child() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_err());
}


#[test]
fn shared_dependency_must_satisfy_every_incoming_inline_grant() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    let left = dir.path().join("left.sal");
    let right = dir.path().join("right.sal");
    let shared = dir.path().join("shared.sal");
    let policy = r#"
[application]
allow = ['fs.read', 'net.connect']
[dependencies."left.sal"]
allow = ['fs.read', 'net.connect']
[dependencies."right.sal"]
allow = ['fs.read', 'net.connect']
[dependencies."shared.sal"]
allow = ['fs.read', 'net.connect']
"#;
    fs::write(&main, "requires\n    fs.read\n    net.connect\nimport \"left.sal\" allow fs.read, net.connect\nimport \"right.sal\" allow fs.read, net.connect\nfn main() -> Int\n    0\n").unwrap();
    let broad = "requires\n    fs.read\n    net.connect\nimport \"shared.sal\" allow fs.read, net.connect\n";
    let narrow = "requires\n    fs.read\n    net.connect\nimport \"shared.sal\" allow fs.read\n";
    fs::write(&left, format!("{broad}fn left_value() -> Int\n    0\n")).unwrap();
    fs::write(&right, format!("{narrow}fn right_value() -> Int\n    0\n")).unwrap();
    fs::write(&shared, "requires\n    fs.read\nfn shared_value() -> Int\n    0\n").unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&shared, "requires\n    fs.read\n    net.connect\nfn shared_value() -> Int\n    0\n").unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("right.sal") && d.message.contains("import allow denies") && d.message.contains("net.connect")), "{errors:?}");
    fs::write(&right, format!("{broad}fn right_value() -> Int\n    0\n")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    fs::write(&left, format!("{narrow}fn left_value() -> Int\n    0\n")).unwrap();
    let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
    assert!(errors.iter().any(|d| d.message.contains("left.sal") && d.message.contains("import allow denies") && d.message.contains("net.connect")), "{errors:?}");
}


#[test]
fn explicit_aliases_cannot_union_grants_for_one_module() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.sal");
    fs::write(dir.path().join("leaf.sal"), "requires\n    fs.read\n    net.connect\nfn leaf() -> Int\n    0\n").unwrap();
    let policy = "[application]\nallow = ['fs.read', 'net.connect']\n[dependencies.\"leaf.sal\"]\nallow = ['fs.read', 'net.connect']\n";
    let header = "requires\n    fs.read\n    net.connect\n";
    let footer = "fn main() -> Int\n    0\n";
    let broad = "import \"leaf.sal\" as a allow fs.read, net.connect\n";
    let narrow = "import \"leaf.sal\" as b allow fs.read\n";
    let other = "import \"leaf.sal\" as b allow net.connect\n";
    fs::write(&main, format!("{header}{broad}{footer}")).unwrap();
    assert!(restricted_graph_snapshot(&main, dir.path(), policy).is_ok());
    for imports in [
        format!("{broad}{narrow}"),
        format!("{narrow}{broad}"),
        format!("import \"leaf.sal\" as a allow fs.read\n{other}"),
    ] {
        fs::write(&main, format!("{header}{imports}{footer}")).unwrap();
        let errors = restricted_graph_snapshot(&main, dir.path(), policy).unwrap_err();
        assert!(errors.iter().any(|d| d.message.contains("import allow denies")), "{errors:?}");
    }
}
