use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use sal_compiler::compile::{compile_file, device_toolchain_present, CompileOptions};
use sal_compiler::modules::resolve_import_path_with_manifest;
use sal_compiler::packages::{fetch_packages, install_packages, read_lock};
use sal_compiler::incremental::{
    cache_key, cache_key_with_deps, cache_path, file_mtime, import_graph_digest, is_cache_hit,
    ll_cache_path, load_cached_meta, obj_cache_path, CompileFlags,
};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sal_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sal"))
}

fn isolated_root() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    // Cache under temp; runtime resolved via CARGO_MANIFEST_DIR fallback in compile.rs.
    tmp
}

#[test]
fn incremental_cache_reuses_object_and_skips_ll_rewrite() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let file = root().join("examples/hello.sal");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: false,
    };

    let a = compile_file(&file, &opts).expect("first build");
    assert!(!a.cache_hit);
    assert!(a.binary.is_some());

    let flags = CompileFlags {
        toolchain: opts.toolchain.identity(),
        release: false,
        instrument: false,
        device: "cpu".into(),
        emit_entry_main: true,
    };
    let key = cache_key(&a.program, &a.typed, &flags);
    let meta_path = cache_path(&project, &key);
    let ll = ll_cache_path(&project, &key);
    let obj = obj_cache_path(&project, &key);

    assert!(ll.is_file(), "cached .ll must exist");
    assert!(obj.is_file(), "cached object must exist");
    let meta1 = load_cached_meta(&meta_path).expect("meta after first");
    assert_eq!(meta1.llvm_writes, 1);
    let mtime1 = file_mtime(&ll).expect("ll mtime");

    let b = compile_file(&file, &opts).expect("second build");
    assert!(b.cache_hit, "second build must hit cache");
    assert!(obj.is_file());

    let meta2 = load_cached_meta(&meta_path).expect("meta after second");
    assert_eq!(
        meta2.llvm_writes, 1,
        "second build must not regenerate .ll (llvm_writes stays 1)"
    );
    let mtime2 = file_mtime(&ll).expect("ll mtime after second");
    assert_eq!(mtime1, mtime2, "second build must not rewrite .ll");
}

#[test]
fn check_accepts_gpu_without_physical_device() {
    // Ensure we are not forcing a fake GPU for this assertion.
    assert!(
        !device_toolchain_present("gpu") || std::env::var_os("SAL_HAVE_GPU").is_none(),
        "test assumes no forced GPU; unset SAL_HAVE_GPU if set"
    );

    // hello.sal is enough: check must not require a physical GPU for --device gpu.
    // (gpu_roundtrip.sal may still fail elsewhere in the pipeline while other agents land.)
    let out = Command::new(sal_bin())
        .current_dir(root())
        .args([
            "check",
            "--device",
            "gpu",
            root().join("examples/hello.sal").to_str().unwrap(),
        ])
        .output()
        .expect("sal check");
    assert!(
        out.status.success(),
        "sal check --device gpu should accept program without GPU: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn build_gpu_fails_with_device_missing() {
    if device_toolchain_present("gpu") {
        // Real GPU present — cannot assert E_DEVICE_MISSING.
        return;
    }

    let out = Command::new(sal_bin())
        .current_dir(root())
        .env_remove("SAL_HAVE_GPU")
        .args([
            "build",
            "--device",
            "gpu",
            "--error-format",
            "json",
            root().join("examples/hello.sal").to_str().unwrap(),
        ])
        .output()
        .expect("sal build");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("E_DEVICE_MISSING") || err.contains("EDeviceMissing"),
        "expected E_DEVICE_MISSING in json diagnostics, got: {err}"
    );
}

#[test]
fn build_tpu_fails_with_device_missing() {
    if device_toolchain_present("tpu") {
        return;
    }

    let out = Command::new(sal_bin())
        .current_dir(root())
        .env_remove("SAL_HAVE_TPU")
        .args([
            "build",
            "--device",
            "tpu",
            "--error-format",
            "json",
            root().join("examples/hello.sal").to_str().unwrap(),
        ])
        .output()
        .expect("sal build");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("E_DEVICE_MISSING"),
        "expected E_DEVICE_MISSING, got: {err}"
    );
}

#[test]
fn error_format_json_on_check_parse_error() {
    let tmp = tempfile::tempdir().expect("tmp");
    let bad = tmp.path().join("bad.sal");
    fs::write(&bad, "fn main( -> Int\n    0\n").expect("write");

    let out = Command::new(sal_bin())
        .current_dir(root())
        .args([
            "check",
            "--error-format",
            "json",
            bad.to_str().unwrap(),
        ])
        .output()
        .expect("sal check");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    // Diagnostic JSON should include a code field.
    assert!(
        err.contains("\"code\"") || err.contains("E_PARSE"),
        "expected JSON diagnostic, got: {err}"
    );
}

#[test]
fn emit_ast_and_compile_from_ast() {
    let hello = root().join("examples/hello.sal");
    let tmp = tempfile::tempdir().expect("tmp");
    let ast_json = tmp.path().join("hello.ast.json");

    let emit = Command::new(sal_bin())
        .current_dir(root())
        .args(["emit", "ast", hello.to_str().unwrap()])
        .output()
        .expect("emit");
    assert!(emit.status.success(), "{}", String::from_utf8_lossy(&emit.stderr));
    fs::write(&ast_json, &emit.stdout).expect("write ast");

    // Round-trip: Program deserializes (compile --ast).
    let compile = Command::new(sal_bin())
        .current_dir(root())
        .args([
            "compile",
            "--ast",
            ast_json.to_str().unwrap(),
        ])
        .output()
        .expect("compile --ast");
    assert!(
        compile.status.success(),
        "sal compile --ast failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
}

#[test]
fn skip_link_second_build_marks_cache_hit() {
    let tmp = isolated_root();
    let file = root().join("examples/hello.sal");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: tmp.path().to_path_buf(),
        skip_link: true,
    };
    let _a = compile_file(&file, &opts).expect("first");
    let b = compile_file(&file, &opts).expect("second");
    assert!(b.cache_hit);
}

#[test]
fn import_change_invalidates_importer_cache() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let b_path = project.join("b.sal");
    let a_path = project.join("a.sal");

    fs::write(
        &b_path,
        "fn helper() -> Int\n    1\n",
    )
    .expect("write b");
    fs::write(
        &a_path,
        "import \"./b.sal\"\n\nfn main() -> Int\n    42\n",
    )
    .expect("write a");

    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: false,
    };
    let flags = CompileFlags {
        toolchain: opts.toolchain.identity(),
        release: false,
        instrument: false,
        device: "cpu".into(),
        emit_entry_main: true,
    };

    let first = compile_file(&a_path, &opts).expect("first build of A");
    assert!(!first.cache_hit);
    assert!(first.binary.is_some());

    let deps1 = import_graph_digest(&first.program, &a_path, &project);
    assert!(
        !deps1.is_empty(),
        "A imports B so the import digest must be non-empty"
    );
    let key1 = cache_key_with_deps(&first.program, &first.typed, &flags, &deps1);
    let obj1 = obj_cache_path(&project, &key1);
    assert!(obj1.is_file(), "first build must store object for A");

    // Change only B — A's source is unchanged, but its cache key must move.
    fs::write(
        &b_path,
        "fn helper() -> Int\n    2\n",
    )
    .expect("rewrite b");

    let second = compile_file(&a_path, &opts).expect("second build after B change");
    assert!(
        !second.cache_hit,
        "changing imported B must miss A's object cache"
    );
    let deps2 = import_graph_digest(&second.program, &a_path, &project);
    let key2 = cache_key_with_deps(&second.program, &second.typed, &flags, &deps2);
    assert_ne!(key1, key2, "importer cache key must change when B's typed AST changes");
    let obj2 = obj_cache_path(&project, &key2);
    assert!(obj2.is_file(), "miss path must write a new object");
    assert_ne!(obj1, obj2);

    // Unchanged B → hit under the post-invalidation key.
    let third = compile_file(&a_path, &opts).expect("third build with B unchanged");
    assert!(third.cache_hit, "unchanged import graph must be a cache hit");
    assert!(obj2.is_file());
    // Stale object under key1 must not be the lookup target after B changed.
    assert!(!is_cache_hit(&cache_path(&project, &key1), &key2));
}

/// The layout of `Pool` (in `p.sal`) depends on a module that imports it: once `main.sal`
/// stores a `&'a mut Pool` in a struct, `Pool` stays a heap block. `p.sal` imports nothing, so
/// only that graph-wide fact in its cache key keeps its old (scalarised) object from being
/// reused with the new layout (it gave 1 instead of 5).
#[test]
fn importer_held_by_ref_invalidates_imported_layout() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    fs::write(
        project.join("p.sal"),
        "struct Pool\n    n: Int\n    m: Int\n\nfn pool_make() -> Pool ! alloc\n    Pool(0, 0)\n\n\
         fn pool_bump(p: &mut Pool) -> Int ! alloc\n    p.n = p.n + 1\n    p.n\n\n\
         fn pool_n(p: &Pool) -> Int\n    p.n\n",
    )
    .expect("write p");
    let main = project.join("main.sal");
    fs::write(
        &main,
        "import \"./p.sal\"\n\nfn main() -> Int ! alloc\n    p = pool_make()\n    pool_bump(&mut p)\n    pool_n(&p)\n",
    )
    .expect("write main v1");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: false,
    };
    let first = compile_file(&main, &opts).expect("first build");
    let st = Command::new(first.binary.as_ref().expect("binary")).status().expect("run v1");
    assert_eq!(st.code(), Some(1));

    fs::write(
        &main,
        "import \"./p.sal\"\n\nstruct Tc['a]\n    pool: &'a mut Pool\n    k: Int\n\n\
         fn use_tc(tc: &mut Tc) -> Int ! alloc\n    pool_bump(tc.pool)\n\n\
         fn main() -> Int ! alloc\n    p = pool_make()\n    tc = Tc(&mut p, 1)\n    a = use_tc(&mut tc)\n    \
         b = use_tc(&mut tc)\n    a + b + pool_n(&p)\n",
    )
    .expect("write main v2");
    let second = compile_file(&main, &opts).expect("second build");
    let st = Command::new(second.binary.as_ref().expect("binary")).status().expect("run v2");
    assert_eq!(st.code(), Some(5), "a stale scalarised `Pool` object was reused");
}

#[test]
fn import_as_two_modules_run() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let left = project.join("left.sal");
    let right = project.join("right.sal");
    let main = project.join("main.sal");
    fs::write(&left, "fn helper() -> Int\n    10\n").expect("write left");
    fs::write(&right, "fn helper() -> Int\n    32\n").expect("write right");
    fs::write(
        &main,
        "import \"./left.sal\" as L\nimport \"./right.sal\" as R\n\nfn main() -> Int\n    _ = L.helper()\n    0\n",
    )
    .expect("write main");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project,
        skip_link: false,
    };
    let art = compile_file(&main, &opts).expect("compile import-as graph");
    let bin = art.binary.expect("binary");
    let out = std::process::Command::new(&bin)
        .output()
        .expect("run");
    assert!(out.status.success());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn import_two_modules_run() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let b_path = project.join("b.sal");
    let a_path = project.join("a.sal");
    fs::write(&b_path, "fn helper() -> Int\n    42\n").expect("write b");
    fs::write(
        &a_path,
        "import \"./b.sal\"\n\nfn main() -> Int\n    helper()\n",
    )
    .expect("write a");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project,
        skip_link: false,
    };
    let art = compile_file(&a_path, &opts).expect("compile import graph");
    let bin = art.binary.expect("binary");
    let out = std::process::Command::new(&bin)
        .output()
        .expect("run");
    assert_eq!(out.status.code(), Some(42));
}

/// The root's `Symbol.from` table lists the symbols of every module (subplan 19). Changing a
/// symbol only in the imported module leaves the root's source as it was, but its table must
/// follow: `:beta` is found once `b.sal` writes it.
#[test]
fn symbol_table_follows_imported_module_change() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let b_path = project.join("b.sal");
    let a_path = project.join("a.sal");
    let main = "import \"./b.sal\"\n\nenum Option[T]\n    None\n    Some(T)\n\nfn main() -> Int ! alloc\n    tag()\n    match Symbol.from(&d\"beta\")\n        Some(s) => 1\n        None => 2\n";
    fs::write(&a_path, main).expect("write a");
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project,
        skip_link: false,
    };
    let run = |body: &str| {
        fs::write(&b_path, body).expect("write b");
        let art = compile_file(&a_path, &opts).expect("compile import graph");
        let bin = art.binary.expect("binary");
        std::process::Command::new(&bin).output().expect("run").status.code()
    };
    assert_eq!(run("fn tag() -> Symbol\n    :alfa\n"), Some(2), "no module writes :beta yet");
    assert_eq!(run("fn tag() -> Symbol\n    :beta\n"), Some(1), "b.sal now writes :beta");
}

static PACKAGE_ENV_LOCK: Mutex<()> = Mutex::new(());

fn run_git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_dep_repo(repo_dir: &Path) -> String {
    fs::write(
        repo_dir.join("pkg.sal"),
        "fn dep_value() -> Int\n    7\n",
    )
    .expect("write pkg");
    run_git(repo_dir, &["init"]);
    run_git(repo_dir, &["config", "user.email", "t@test"]);
    run_git(repo_dir, &["config", "user.name", "t"]);
    run_git(repo_dir, &["add", "."]);
    run_git(repo_dir, &["commit", "-m", "v1"]);
    run_git(repo_dir, &["tag", "v0.1.0"]);
    fs::write(
        repo_dir.join("pkg.sal"),
        "fn dep_value() -> Int\n    9\n",
    )
    .expect("write pkg2");
    run_git(repo_dir, &["add", "."]);
    run_git(repo_dir, &["commit", "-m", "v2"]);
    run_git(repo_dir, &["tag", "v0.2.0"]);
    format!(
        "file://{}",
        repo_dir.canonicalize().expect("canonical").display()
    )
}

struct PackageConsumer {
    project: PathBuf,
    _project: tempfile::TempDir,
    _repo: tempfile::TempDir,
    _cache: tempfile::TempDir,
    _env_guard: std::sync::MutexGuard<'static, ()>,
}

fn setup_package_consumer() -> PackageConsumer {
    let repo = tempfile::tempdir().expect("repo");
    let url = init_git_dep_repo(repo.path());
    let cache = tempfile::tempdir().expect("cache");
    let project = tempfile::tempdir().expect("project");
    let project_root = project.path().to_path_buf();
    fs::write(
        project_root.join("Sal.toml"),
        format!(
            "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n[dependencies]\ndep = {{ git = \"{url}\", version = \"0.2\" }}\n"
        ),
    )
    .expect("manifest");
    fs::write(
        project_root.join("main.sal"),
        "import \"dep/pkg\"\n\nfn main() -> Int\n    dep_value()\n",
    )
    .expect("main");
    let _guard = PACKAGE_ENV_LOCK.lock().expect("package env lock");
    std::env::set_var("SAL_PACKAGES", cache.path());
    fetch_packages(&project_root, false).expect("fetch");
    assert!(
        project_root.join("Sal.lock").is_file(),
        "Sal.lock missing under {}",
        project_root.display()
    );
    PackageConsumer {
        _env_guard: _guard,
        project: project_root,
        _project: project,
        _repo: repo,
        _cache: cache,
    }
}

#[test]
fn fetch_writes_lock_and_check_resolves_git_package() {
    let fx = setup_package_consumer();
    let lock = read_lock(&fx.project);
    assert_eq!(lock.package.len(), 1);
    assert_eq!(lock.package[0].name, "dep");
    assert_eq!(lock.package[0].version, "0.2.0");

    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: fx.project.clone(),
        skip_link: false,
    };
    let art = compile_file(&fx.project.join("main.sal"), &opts).expect("build with package");
    let bin = art.binary.expect("binary");
    let run = Command::new(&bin).output().expect("run");
    assert_eq!(run.status.code(), Some(9));
}

#[test]
fn fetch_fails_when_no_matching_tag() {
    let repo = tempfile::tempdir().expect("repo");
    let url = init_git_dep_repo(repo.path());
    let cache = tempfile::tempdir().expect("cache");
    let project = tempfile::tempdir().expect("project");
    fs::write(
        project.path().join("Sal.toml"),
        format!(
            "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n[dependencies]\ndep = {{ git = \"{url}\", version = \"99.0\" }}\n"
        ),
    )
    .expect("manifest");
    let _guard = PACKAGE_ENV_LOCK.lock().expect("package env lock");
    std::env::set_var("SAL_PACKAGES", cache.path());
    let err = fetch_packages(project.path(), false).unwrap_err();
    drop(_guard);
    assert!(err.contains("no tag matching"), "{err}");
}

#[test]
fn import_not_found_when_lock_package_missing_from_cache() {
    let fx = setup_package_consumer();
    fs::remove_dir_all(
        sal_compiler::packages::package_cache_path("dep", "0.2.0"),
    )
    .expect("rm cache");
    let main = fx.project.join("main.sal");
    let hit = resolve_import_path_with_manifest("dep/pkg", &main, &fx.project);
    assert!(hit.is_none());
}

#[test]
fn sal_modules_import_resolves_inside_the_project() {
    let project = tempfile::tempdir().expect("project");
    let project_root = project.path().to_path_buf();
    let io = project_root.join("sal_modules/io");
    fs::create_dir_all(&io).expect("sal_modules");
    fs::write(io.join("io.sal"), "fn ping() -> Int\n    1\n").expect("io.sal");
    fs::write(
        project_root.join("main.sal"),
        "import \"io/io.sal\"\n\nfn main() -> Int\n    ping()\n",
    )
    .expect("main");
    let main = project_root.join("main.sal");
    let hit = resolve_import_path_with_manifest("io/io.sal", &main, &project_root);
    assert_eq!(hit, Some(io.join("io.sal")));
    let missed = resolve_import_path_with_manifest("std/prelude.sal", &main, &project_root);
    assert!(missed.is_none());
}

#[test]
fn install_git_dep_links_cache_into_sal_modules() {
    let fx = setup_package_consumer();
    let list = install_packages(&fx.project, false).expect("install");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].0, "dep");
    let link = fx.project.join("sal_modules/dep");
    assert!(link.symlink_metadata().expect("meta").file_type().is_symlink());
    assert!(link.join("pkg.sal").is_file());
    // Re-running replaces the symlink instead of failing.
    install_packages(&fx.project, false).expect("reinstall");
    let main = fx.project.join("main.sal");
    let hit = resolve_import_path_with_manifest("dep/pkg", &main, &fx.project);
    assert!(hit.is_some());
}

#[test]
fn install_path_dep_links_directory() {
    let lib = tempfile::tempdir().expect("lib");
    fs::write(lib.path().join("pkg.sal"), "fn lib_value() -> Int\n    5\n").expect("pkg");
    let project = tempfile::tempdir().expect("project");
    fs::write(
        project.path().join("Sal.toml"),
        format!(
            "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n[dependencies]\nlibx = {{ path = \"{}\" }}\n",
            lib.path().display()
        ),
    )
    .expect("manifest");
    fs::write(
        project.path().join("main.sal"),
        "import \"libx/pkg\"\n\nfn main() -> Int\n    lib_value()\n",
    )
    .expect("main");
    let list = install_packages(project.path(), false).expect("install");
    assert_eq!(list[0].0, "libx");
    assert!(project.path().join("sal_modules/libx/pkg.sal").is_file());
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.path().to_path_buf(),
        skip_link: false,
    };
    let art = compile_file(&project.path().join("main.sal"), &opts).expect("build");
    let run = Command::new(art.binary.expect("binary")).output().expect("run");
    assert_eq!(run.status.code(), Some(5));
}

#[test]
fn install_std_dep_links_compiler_std() {
    let project = tempfile::tempdir().expect("project");
    fs::write(
        project.path().join("Sal.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n[dependencies]\nio = { std = \"io\" }\n",
    )
    .expect("manifest");
    let _guard = PACKAGE_ENV_LOCK.lock().expect("package env lock");
    std::env::remove_var("SAL_STD");
    install_packages(project.path(), false).expect("install");
    assert!(project.path().join("sal_modules/io/io.sal").is_file());
}

#[test]
fn install_rejects_real_directory_and_bad_spec() {
    let project = tempfile::tempdir().expect("project");
    fs::create_dir_all(project.path().join("sal_modules/io")).expect("real dir");
    fs::write(
        project.path().join("Sal.toml"),
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\n\n[dependencies]\nio = { std = \"io\" }\n",
    )
    .expect("manifest");
    let err = install_packages(project.path(), false).unwrap_err();
    assert!(err.contains("not a symlink"), "{err}");
    fs::write(
        project.path().join("Sal.toml"),
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\n\n[dependencies]\nx = {}\n",
    )
    .expect("manifest2");
    let err = install_packages(project.path(), false).unwrap_err();
    assert!(err.contains("needs `path`"), "{err}");
}

#[test]
fn sal_selfhost_builds_stage2() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let stage2 = project.join("stage2-bin");
    let output = Command::new(sal_bin())
        .args([
            "selfhost",
            "--out",
            stage2.to_str().expect("utf8 path"),
        ])
        .current_dir(root())
        .output()
        .expect("sal selfhost");
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{stdout}");
        eprintln!("{stderr}");
        if let Some(token) = stderr
            .lines()
            .flat_map(str::split_whitespace)
            .find(|token| token.contains("module.ll:"))
        {
            let mut parts = token.trim_end_matches(':').rsplitn(3, ':');
            let _column = parts.next();
            let line_no = parts.next().and_then(|n| n.parse::<usize>().ok());
            let path = parts.next().map(PathBuf::from);
            if let (Some(line_no), Some(path)) = (line_no, path) {
                if let Ok(module) = fs::read_to_string(&path) {
                    let lines: Vec<&str> = module.lines().collect();
                    let start = line_no.saturating_sub(16);
                    let end = (line_no + 16).min(lines.len());
                    let function = lines[..line_no.min(lines.len())]
                        .iter()
                        .rposition(|line| line.starts_with("define "));
                    if let Some(index) = function {
                        eprintln!("LLVM function containing duplicate block: {}", lines[index]);
                    }
                    eprintln!("LLVM IR context ({start}..{end}) from {}:", path.display());
                    for (index, line) in lines[start..end].iter().enumerate() {
                        eprintln!("{}: {}", start + index + 1, line);
                    }
                }
            }
        }
    }
    assert!(output.status.success(), "sal selfhost failed");
    if std::env::var_os("SAL_SELFHOST_TIMING").is_some_and(|v| v == "1") {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprint!("{stderr}");
        assert!(stderr.contains("selfhost stage1 (including link):"), "missing stage1 timing");
        assert!(stderr.contains("selfhost stage2 (including link):"), "missing stage2 timing");
    }
    assert!(stage2.is_file(), "stage2 binary missing");
    let nm = Command::new("nm").arg(&stage2).output().expect("nm");
    let txt = String::from_utf8_lossy(&nm.stdout);
    assert!(
        !txt.contains("sal_emit_ir"),
        "stage2 must not link legacy sal_emit_ir"
    );
}

/// Fake GitHub API served from a `file://` root: releases list plus one tarball per tag.
fn fake_github(api: &Path, repo: &str, releases: &[(&str, bool, &str)]) {
    let base = api.join("repos").join(repo);
    fs::create_dir_all(base.join("tarball")).expect("api dirs");
    let mut list = Vec::new();
    for (tag, prerelease, marker) in releases {
        let src = tempfile::tempdir().expect("src");
        let top = src.path().join(format!("owner-repo-{tag}"));
        fs::create_dir_all(&top).expect("top");
        fs::write(top.join("pkg.sal"), format!("fn lib_value() -> Int\n    {marker}\n")).expect("pkg");
        let st = Command::new("tar")
            .arg("czf")
            .arg(base.join("tarball").join(tag))
            .arg("-C")
            .arg(src.path())
            .arg(top.file_name().unwrap())
            .status()
            .expect("tar");
        assert!(st.success());
        list.push(format!(
            "{{\"tag_name\":\"{tag}\",\"draft\":false,\"prerelease\":{prerelease}}}"
        ));
    }
    fs::write(base.join("releases"), format!("[{}]", list.join(","))).expect("releases");
}

#[test]
fn install_github_release_dep_picks_highest_matching_release() {
    let api = tempfile::tempdir().expect("api");
    fake_github(
        api.path(),
        "owner/repo",
        &[("v0.1.0", false, "1"), ("v0.1.4", false, "14"), ("v0.2.0", false, "20"), ("v0.1.9", true, "19")],
    );
    let cache = tempfile::tempdir().expect("cache");
    let project = tempfile::tempdir().expect("project");
    fs::write(
        project.path().join("Sal.toml"),
        "[package]\nname = \"consumer\"\nversion = \"0.1.0\"\n\n[dependencies]\nlibx = { github = \"owner/repo\", version = \"0.1\" }\n",
    )
    .expect("manifest");
    let _guard = PACKAGE_ENV_LOCK.lock().expect("package env lock");
    std::env::set_var("SAL_PACKAGES", cache.path());
    std::env::set_var("SAL_GITHUB_API", format!("file://{}", api.path().display()));
    install_packages(project.path(), false).expect("install");
    let pkg = fs::read_to_string(project.path().join("sal_modules/libx/pkg.sal")).expect("pkg");
    assert!(pkg.contains("14"), "expected 0.1.4 (not the prerelease 0.1.9 or 0.2.0): {pkg}");
    let lock = fs::read_to_string(project.path().join("Sal.lock")).expect("lock");
    assert!(lock.contains("github:owner/repo") && lock.contains("sha256"), "{lock}");

    // A cache wipe re-downloads the same release and verifies the locked checksum.
    fs::remove_dir_all(cache.path().join("libx-0.1.4")).expect("wipe");
    install_packages(project.path(), false).expect("reinstall from lock");
    assert!(project.path().join("sal_modules/libx/pkg.sal").is_file());

    // A tampered tarball is rejected.
    fs::remove_dir_all(cache.path().join("libx-0.1.4")).expect("wipe");
    fake_github(api.path(), "owner/repo", &[("v0.1.4", false, "666")]);
    let err = install_packages(project.path(), false).unwrap_err();
    std::env::remove_var("SAL_GITHUB_API");
    drop(_guard);
    assert!(err.contains("checksum mismatch"), "{err}");
}

/// Every `.o` under `target/incremental` of `project`, by file name.
fn incremental_objects(project: &Path, name: &str) -> Vec<PathBuf> {
    let dir = project.join("target").join("incremental");
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
        let obj = entry.path().join(name);
        if obj.is_file() {
            out.push(obj);
        }
    }
    out
}

/// `--release` links by LTO (see `lto_enabled`): the module object is LLVM bitcode, kept apart
/// from the native `module.o` of a debug build, and the program still computes the same value.
#[test]
fn release_build_links_runtime_by_lto() {
    let tmp = isolated_root();
    let project = tmp.path().to_path_buf();
    let file = project.join("sum.sal");
    fs::write(
        &file,
        "fn main() -> Int ! alloc\n    xs = List.new[Int]()\n    i = 0\n    while i < 1000\n        \
         xs.push(i)\n        i = i + 1\n    total = 0\n    i = 0\n    while i < xs.len()\n        \
         total = total + xs.get(i)\n        i = i + 1\n    total & 255\n",
    )
    .expect("write sum.sal");
    let mut opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: true,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: false,
    };
    if !sal_compiler::compile::lto_enabled(&opts) {
        eprintln!("skip: the C compiler cannot link LLVM bitcode (-flto)");
        return;
    }
    let rel = compile_file(&file, &opts).expect("release build");
    // 0 + 1 + … + 999 = 499500, and 499500 & 255 = 44.
    let st = Command::new(rel.binary.as_ref().expect("binary")).status().expect("run release");
    assert_eq!(st.code(), Some(44));
    let lto = incremental_objects(&project, "module.lto.o");
    assert_eq!(lto.len(), 1, "one bitcode object for the release build");
    let head = fs::read(&lto[0]).expect("read module.lto.o");
    assert!(head.starts_with(b"BC\xC0\xDE"), "module.lto.o must be LLVM bitcode");
    assert!(incremental_objects(&project, "module.o").is_empty());

    opts.release = false;
    let dbg = compile_file(&file, &opts).expect("debug build");
    let st = Command::new(dbg.binary.as_ref().expect("binary")).status().expect("run debug");
    assert_eq!(st.code(), Some(44));
    let native = incremental_objects(&project, "module.o");
    assert_eq!(native.len(), 1, "the debug build keeps a native object");
    assert!(fs::read(&native[0]).expect("read module.o").starts_with(b"\x7fELF"));
}

/// The release package (`scripts/paquete-linux.sh`) uses its own `runtime/`, `std/` and
/// `standard/`, not those of the tree it was built in. The packaged files are broken on purpose:
/// a fallback to the source tree would succeed and fail this test.
#[test]
fn linux_package_uses_its_own_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let tar = tmp.path().join("sal-pkg.tar.gz");
    let ok = Command::new(root().join("scripts/paquete-linux.sh"))
        .arg(sal_bin().parent().unwrap())
        .arg(&tar)
        .status()
        .expect("package script");
    assert!(ok.success());
    let ok = Command::new("tar").arg("xzf").arg(&tar).arg("-C").arg(tmp.path()).status().expect("tar");
    assert!(ok.success());
    let pkg = tmp.path().join("sal-pkg").canonicalize().expect("package root");

    let project = tmp.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::copy(root().join("examples/hello.sal"), project.join("hello.sal")).unwrap();
    fs::write(
        project.join("Sal.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\n[dependencies]\nio = { std = \"io\" }\n",
    )
    .unwrap();
    let run = |bin: &str, args: &[&str]| {
        Command::new(pkg.join("bin").join(bin))
            .args(args)
            .current_dir(&project)
            .env_remove("SAL_STD")
            .env_remove("SAL_HOME")
            .output()
            .expect("run packaged binary")
    };

    let out = run("sal", &["run", "hello.sal"]);
    assert_eq!(out.status.code(), Some(42), "{}", String::from_utf8_lossy(&out.stderr));

    let out = run("sal", &["install"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read_link(project.join("sal_modules/io")).unwrap(), pkg.join("std/io"));

    fs::write(pkg.join("runtime/sal_runtime.c"), "#error packaged runtime\n").unwrap();
    let out = run("sal", &["build", "hello.sal"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("packaged runtime"));

    fs::write(pkg.join("standard/main.sal"), "fn main( -> Int\n    0\n").unwrap();
    let out = run("standard", &["check", "hello.sal"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("E_PARSE"));
}
