use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, RwLock};

use sal_compiler::compile::compile_file;
use sal_compiler::CompileOptions;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn sal_out() -> PathBuf {
    root().join("target").join("sal-out")
}

/// `compile_file` links to a shared `target/sal-out/a.out` when `output` is unset.
static LINK_LOCK: Mutex<()> = Mutex::new(());

/// A selfhost run over the compiler's own sources (stage2 from `selfhost/main.sal`, the IR of
/// `selfhost/emit/emit.sal`) peaks near 2 GB RSS; one over a small program takes a few MB. The
/// small runs share this lock, so `--test-threads=N` runs N of them at once; a big one takes it
/// alone, so two of those never overlap (nor with the small ones).
static STAGE1_LOCK: RwLock<()> = RwLock::new(());

/// A CI shard is zero-based; without either variable the full corpus still runs locally.
fn shard_spec(index: Option<&str>, count: Option<&str>) -> Result<Option<(usize, usize)>, String> {
    match (index, count) {
        (None, None) => Ok(None),
        (Some(index), Some(count)) => {
            let index = index.parse::<usize>().map_err(|_| "invalid shard index")?;
            let count = count.parse::<usize>().map_err(|_| "invalid shard count")?;
            if count == 0 || index >= count {
                return Err("shard index must be smaller than a positive count".into());
            }
            Ok(Some((index, count)))
        }
        _ => Err("both SAL_SELFHOST_SHARD_INDEX and SAL_SELFHOST_SHARD_COUNT are required".into()),
    }
}

fn select_shard<T>(items: Vec<T>, shard: Option<(usize, usize)>) -> Vec<T> {
    let Some((index, count)) = shard else { return items };
    assert!(items.len() >= count, "more selfhost shards than inputs");
    items.into_iter().enumerate().filter_map(|(i, item)| (i % count == index).then_some(item)).collect()
}

fn selfhost_shard<T>(items: Vec<T>) -> Vec<T> {
    let index = std::env::var("SAL_SELFHOST_SHARD_INDEX").ok();
    let count = std::env::var("SAL_SELFHOST_SHARD_COUNT").ok();
    let shard = shard_spec(index.as_deref(), count.as_deref()).expect("invalid selfhost shard configuration");
    let total = items.len();
    let selected = select_shard(items, shard);
    if let Some((index, count)) = shard {
        eprintln!("selfhost shard {index}/{count}: {} of {total} files", selected.len());
    }
    selected
}

#[test]
fn selfhost_shards_cover_each_input_once() {
    for len in [101, PARITY_FILES.len(), language_files().len()] {
        let inputs: Vec<_> = (0..len).collect();
        let mut selected = Vec::new();
        for index in 0..8 {
            let part = select_shard(inputs.clone(), Some((index, 8)));
            assert!(!part.is_empty());
            selected.extend(part);
        }
        selected.sort_unstable();
        assert_eq!(selected, inputs);
    }
    assert!(shard_spec(Some("8"), Some("8")).is_err());
    assert!(shard_spec(Some("0"), None).is_err());
    assert!(shard_spec(Some("0"), Some("0")).is_err());
    assert!(shard_spec(Some("invalid"), Some("8")).is_err());
    assert_eq!(shard_spec(None, None), Ok(None));
    assert_eq!(select_shard(vec![1, 2, 3], None), vec![1, 2, 3]);
}

/// Workers a test that walks many files uses (`par_map`): `SAL_TEST_INNER_JOBS`, or a quarter of
/// the cores. With `--test-threads=N` up to N such tests run at once.
fn inner_jobs() -> usize {
    std::env::var("SAL_TEST_INNER_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() / 4))
        .max(1)
}

/// `f` over every item, `inner_jobs()` at a time; the results come back in the items' order.
/// Each worker thread is named `<test>#<k>`, so `shared_cache_dir` gives it a cache of its own.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let jobs = inner_jobs().min(items.len()).max(1);
    let test = std::thread::current().name().unwrap_or("test").to_string();
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for k in 0..jobs {
            let (next, slots, f) = (&next, &slots, &f);
            std::thread::Builder::new()
                .name(format!("{test}#{k}"))
                .stack_size(64 << 20)
                .spawn_scoped(scope, move || loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= items.len() {
                        break;
                    }
                    let r = f(&items[i]);
                    *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                })
                .expect("spawn worker");
        }
    });
    slots
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()).expect("every item ran"))
        .collect()
}

/// Whether a selfhost run reads the compiler's own sources: an argument under `selfhost/`.
fn stage1_run_is_big(cmd: &std::process::Command) -> bool {
    cmd.get_args().any(|a| {
        let a = a.to_string_lossy();
        a.starts_with("selfhost/") || a.contains("/selfhost/")
    })
}

/// Runs `cmd`. A test that has just written the binary it runs (a copy of stage1) can see
/// `ETXTBSY`: another thread forked while the copy's write descriptor was open, and the child
/// holds it until its `exec`. That clears in an instant, so the run is retried.
fn output_retrying_busy(cmd: &mut std::process::Command) -> std::process::Output {
    let mut tries = 0;
    loop {
        match cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 50 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            r => return r.expect("run stage1"),
        }
    }
}

/// Runs `cmd` and kills it once `secs` pass. A walk of a recursive type without its `seen` set
/// (`ty_holds_any`) does not return: it must fail a test, not hang the suite.
fn output_within(mut cmd: Command, secs: u64) -> std::process::Output {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn compiler");
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if child.try_wait().expect("wait compiler").is_some() {
            return child.wait_with_output().expect("compiler output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let out = child.wait_with_output().expect("compiler output");
            panic!(
                "compiler did not finish within {secs}s (a recursive type walked without `seen`?): {:?}, stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stage1_output(mut cmd: std::process::Command) -> std::process::Output {
    std::thread::Builder::new()
        .name("sal-stage1".into())
        .stack_size(256 << 20)
        .spawn(move || {
            if stage1_run_is_big(&cmd) {
                let _guard = STAGE1_LOCK.write().unwrap_or_else(|e| e.into_inner());
                output_retrying_busy(&mut cmd)
            } else {
                let _guard = STAGE1_LOCK.read().unwrap_or_else(|e| e.into_inner());
                output_retrying_busy(&mut cmd)
            }
        })
        .expect("spawn stage1")
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

/// Cross-process lock so Cursor (one test per process) and CI share the same
/// `target/sal-out/selfhost-stage{1,2}` builds instead of each recompiling.
fn with_selfhost_build_lock<T>(f: impl FnOnce() -> T) -> T {
    let dir = sal_out();
    fs::create_dir_all(&dir).expect("sal-out");
    let lock_path = dir.join("selfhost-build.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("selfhost build lock");
    let fd = file.as_raw_fd();
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
    assert_eq!(rc, 0, "flock LOCK_EX failed");
    let out = f();
    let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
    // Keep `file` alive until after unlock.
    drop(file);
    out
}

fn selfhost_fingerprint(instrument: bool) -> u64 {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, files);
            } else if p.extension().is_some_and(|x| x == "sal") {
                files.push(p);
            }
        }
    }

    let root = root();
    let mut files = Vec::new();
    walk(&root.join("selfhost"), &mut files);
    files.push(root.join("std/prelude.sal"));
    files.push(root.join("runtime/sal_runtime.c"));
    files.push(root.join("runtime/sal_threads.c"));
    files.sort();

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    instrument.hash(&mut hasher);
    for path in files {
        path.strip_prefix(&root)
            .expect("source path under repository")
            .hash(&mut hasher);
        fs::read(path).expect("read selfhost build input").hash(&mut hasher);
    }
    fs::read(env!("CARGO_BIN_EXE_sal"))
        .expect("read bootstrap binary")
        .hash(&mut hasher);
    hasher.finish()
}

fn stage2_fingerprint(stage1: &Path) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    fs::read(stage1)
        .expect("read stage1 build input")
        .hash(&mut hasher);
    hasher.finish()
}

fn fingerprint_path(bin: &Path) -> PathBuf {
    bin.with_extension("fingerprint")
}

fn fingerprint_matches(bin: &Path, fingerprint: u64) -> bool {
    bin.is_file()
        && fs::read_to_string(fingerprint_path(bin))
            .is_ok_and(|stored| stored == fingerprint.to_string())
}

fn write_fingerprint(bin: &Path, fingerprint: u64) {
    fs::write(fingerprint_path(bin), fingerprint.to_string()).expect("write build fingerprint");
}

fn corpus_files() -> Vec<PathBuf> {
    let root = root();
    [
        "corpus/moves.sal",
        "corpus/effects.sal",
        "corpus/drop_ro_params.sal",
        "corpus/drop_flags.sal",
        "corpus/drop_list_struct.sal",
        "corpus/drop_temporaries.sal",
        "corpus/enum_match.sal",
        "corpus/param_modes.sal",
        "corpus/drop_struct_inline_list.sal",
        "corpus/places.sal",
        "corpus/forward_fused.sal",
        "corpus/load_salt.sal",
        "corpus/instrument_oob.sal",
        "corpus/instrument_leak.sal",
        "corpus/string_plus.sal",
        "corpus/string_concat_n.sal",
        "corpus/arena.sal",
        "corpus/column_ops.sal",
        "corpus/newtypes.sal",
        "corpus/early_return.sal",
        "corpus/drop_rebind.sal",
        "corpus/handle_containers.sal",
        "examples/hello.sal",
        "examples/forward.sal",
    ]
    .into_iter()
    .map(|p| root.join(p))
    .collect()
}

/// The text of `sal emit ir`: the whole bootstrap pipeline, with the moves the borrow checker
/// publishes (SPEC «Memoria»), not a bare `lower_program`.
fn bootstrap_ir(path: &Path) -> String {
    sal_compiler::compile::bootstrap_ir_text(path, &root(), Default::default())
        .unwrap_or_else(|d| panic!("bootstrap failed on {}: {:?}", path.display(), d))
}

/// Stage1 lives at `target/sal-out/selfhost-stage1{,-inst}`: once per process (OnceLock)
/// and shared across local Cursor runs / CI processes via the file lock + mtime check.
fn compile_selfhost(instrument: bool) -> PathBuf {
    static PLAIN: OnceLock<PathBuf> = OnceLock::new();
    static INST: OnceLock<PathBuf> = OnceLock::new();
    let cell = if instrument { &INST } else { &PLAIN };
    cell.get_or_init(|| ensure_stage1(instrument)).clone()
}

/// CI prepares this once and distributes it to the independent corpus shards.
#[test]
#[ignore]
fn ci_prepare_selfhost_stage1() {
    assert!(compile_selfhost(false).is_file());
}

fn stage1_path(instrument: bool) -> PathBuf {
    sal_out().join(if instrument {
        "selfhost-stage1-inst"
    } else {
        "selfhost-stage1"
    })
}

fn ensure_stage1(instrument: bool) -> PathBuf {
    let out = stage1_path(instrument);
    with_selfhost_build_lock(|| {
        let fingerprint = selfhost_fingerprint(instrument);
        if fingerprint_matches(&out, fingerprint) {
            return out.clone();
        }
        let dest = out.clone();
        // The debug compile of the selfhost recurses deeper than the default thread stack.
        std::thread::Builder::new()
            .name("sal-selfhost".into())
            .stack_size(256 << 20)
            .spawn(move || compile_selfhost_to(&dest, instrument))
            .expect("spawn selfhost compile")
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        write_fingerprint(&out, fingerprint);
        out
    })
}

fn compile_selfhost_to(out: &Path, instrument: bool) {
    let _guard = LINK_LOCK.lock().expect("link lock");
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).expect("sal-out");
    }
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: Some(out.to_path_buf()),
        release: false,
        instrument,
        device: "cpu".into(),
        project_root: root(),
        skip_link: false,
    };
    let art = compile_file(&root().join("selfhost/main.sal"), &opts).expect("compile selfhost");
    if instrument {
        let mut current = String::new();
        let mut calls: Vec<(String, usize, usize)> = Vec::new();
        for line in art.llvm.lines() {
            if line.starts_with("define ") {
                current = line.split('@').nth(1).and_then(|s| s.split('(').next())
                    .unwrap_or("").to_string();
            }
            if line.contains("call void @sal_arena_enter") || line.contains("call void @sal_arena_leave") {
                if let Some((_, enters, leaves)) = calls.iter_mut().find(|(name, _, _)| *name == current) {
                    if line.contains("@sal_arena_enter") { *enters += 1; } else { *leaves += 1; }
                } else {
                    let enters = if line.contains("@sal_arena_enter") { 1 } else { 0 };
                    let leaves = if line.contains("@sal_arena_leave") { 1 } else { 0 };
                    calls.push((current.clone(), enters, leaves));
                }
            }
        }
        eprintln!("SELFHOST ARENA CALL COUNTS: {:?}", calls);
    }
    assert_eq!(
        art.binary.as_deref(),
        Some(out),
        "stage1 must be written to {}",
        out.display()
    );
}

fn run_emit_ir(bin: &Path, input: &Path) -> String {
    let current = std::thread::current();
    let test = current.name().unwrap_or("unknown");
    run_emit_ir_in(bin, input, &root(), &format!("emit-{test}"))
}

fn run_emit_ir_in(bin: &Path, input: &Path, project: &Path, cache_tag: &str) -> String {
    let cache = shared_cache_dir(cache_tag);
    let input = input.strip_prefix(project).unwrap_or(input);
    let mut cmd = Command::new(bin);
    cmd.arg(input)
        .env("SAL_SELFHOST_CACHE", &cache)
        .env("SAL_PROJECT_ROOT", project)
        .current_dir(project);
    let out = stage1_output(cmd);
    assert_eq!(
        out.status.code(),
        Some(0),
        "selfhost failed on {} ({:?}): stderr={}",
        input.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 ir")
}

fn compile_stage2(stage1: &Path) -> PathBuf {
    static STAGE2: OnceLock<PathBuf> = OnceLock::new();
    let stage1 = stage1.to_path_buf();
    STAGE2
        .get_or_init(|| ensure_stage2(&stage1))
        .clone()
}

fn stage2_path() -> PathBuf {
    sal_out().join("selfhost-stage2")
}

fn ensure_stage2(stage1: &Path) -> PathBuf {
    let out = stage2_path();
    with_selfhost_build_lock(|| {
        let fingerprint = stage2_fingerprint(stage1);
        if fingerprint_matches(&out, fingerprint) {
            return out;
        }
        compile_stage2_to(stage1, &out);
        write_fingerprint(&out, fingerprint);
        out
    })
}

fn compile_stage2_to(stage1: &Path, out: &Path) {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).expect("sal-out");
    }
    let mut cmd = Command::new(stage1);
    cmd.arg("selfhost/main.sal")
        .arg("-o")
        .arg(out)
        .current_dir(root());
    let status = stage1_output(cmd);
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 failed to produce stage2 ({:?}): stderr={}",
        status.status,
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(out.is_file(), "stage2 binary missing at {}", out.display());
}

fn write_temp_sal(body: &str) -> PathBuf {
    let path = PathBuf::from(format!(
        "/tmp/sal-prog-{}-{}.sal",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&path, body).expect("write temp sal");
    path
}

/// One cache directory per tag, test and process. A unique stamp per call used to leave
/// thousands of dirs on tmpfs (RAM); reuse keeps the footprint flat. The test's name (libtest
/// names each test's thread after it) keeps tests that run at once out of each other's cache.
fn shared_cache_dir(tag: &str) -> PathBuf {
    static RUN_ID: OnceLock<u64> = OnceLock::new();
    let run_id = RUN_ID.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_secs()
    });
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut hasher);
    std::thread::current().name().unwrap_or("").hash(&mut hasher);
    let tag_hash = hasher.finish();
    let dir = PathBuf::from(format!(
        "/tmp/s{:016x}-{:x}-{:x}",
        tag_hash,
        std::process::id(),
        run_id
    ));
    std::fs::create_dir_all(&dir).expect("cache dir");
    dir
}

fn unique_cache_dir(tag: &str) -> PathBuf {
    shared_cache_dir(tag)
}

#[test]
fn corpus_ir_matches_bootstrap_stage1_stage2() {
    assert!(
        !root().join("runtime/sal_selfhost.c").exists(),
        "runtime/sal_selfhost.c must not exist"
    );
    let main_sal = std::fs::read_to_string(root().join("selfhost/main.sal")).unwrap();
    assert!(
        !main_sal.contains("typedef struct"),
        "selfhost/main.sal must not embed C (typedef struct)"
    );
    assert!(
        !main_sal.contains("sal_emit_ir(const char"),
        "selfhost/main.sal must not embed C sal_emit_ir"
    );

    let stage1 = compile_selfhost(false);
    let stage2 = compile_stage2(&stage1);

    // stage1 must not depend on sal_emit_ir (C selfhost removed from link)
    let nm = Command::new("nm").arg(&stage1).output().expect("nm stage1");
    let nm_txt = String::from_utf8_lossy(&nm.stdout);
    assert!(
        !nm_txt.contains("sal_emit_ir"),
        "stage1 must not reference sal_emit_ir (got nm hit)"
    );

    // stage2 must be a real recompile, not a byte copy of stage1
    let b1 = std::fs::read(&stage1).expect("read stage1");
    let b2 = std::fs::read(&stage2).expect("read stage2");
    assert_ne!(
        b1, b2,
        "stage2 must not be a byte-for-byte copy of stage1 (sal_copy_self shortcut)"
    );

    let mut files = corpus_files();
    files.extend(
        [
            "tests/lang/ownership/mut_ref_local_parameter.sal",
            "tests/lang/ownership/mut_ref_local_parameter_reborrow.sal",
            "tests/lang/ownership/mut_ref_local_parameter_struct.sal",
            "tests/lang/ownership/mut_ref_local_write_through.sal",
            "tests/lang/ownership/mut_ref_local_loop.sal",
            "tests/lang/ownership/mut_ref_local_reborrow.sal",
            "tests/lang/ownership/mut_ref_local_one_field.sal",
            "tests/lang/ownership/mut_ref_local_string_field.sal",
            "tests/lang/ownership/mut_ref_local_shared_reborrow.sal",
            "tests/lang/ownership/mut_ref_local_shared_field.sal",
            "tests/lang/ownership/mut_ref_in_struct_field.sal",
            "tests/lang/ownership/mut_ref_local_return.sal",
            "tests/lang/ownership/mut_ref_local_multiple.sal",
            "tests/lang/ownership/mut_ref_local_inferred_expr.sal",
            "tests/lang/ownership/mut_ref_local_inferred_builtin.sal",
            "tests/lang/ownership/mut_ref_local_string_reassign.sal",
            "tests/lang/ownership/mut_ref_local_bool_float.sal",
            "tests/lang/ownership/mut_ref_local_arena.sal",
        ]
        .iter()
        .map(|rel| root().join(rel)),
    );
    for file in files {
        let boot = bootstrap_ir(&file);
        let ir1 = run_emit_ir(&stage1, &file);
        let ir2 = run_emit_ir(&stage2, &file);
        assert_eq!(
            boot,
            ir1,
            "bootstrap vs stage1 IR mismatch for {}",
            file.display()
        );
        assert_eq!(
            boot,
            ir2,
            "bootstrap vs stage2 IR mismatch for {}",
            file.display()
        );
        assert_eq!(ir1, ir2, "stage1 vs stage2 for {}", file.display());
    }
}

#[test]
fn emit_ir_parses_unknown_literal_seven() {
    // Anti-table: a program the fixed string table never knew.
    let prog = write_temp_sal("fn main() -> Int\n    7\n");
    let boot = bootstrap_ir(&prog);
    assert!(
        boot.contains("value: 7"),
        "bootstrap IR must mention ConstInt 7, got:\n{boot}"
    );
    assert!(
        !boot.contains("value: 42"),
        "bootstrap IR for 7 must not be hello's 42:\n{boot}"
    );

    let stage1 = compile_selfhost(false);
    let ir1 = run_emit_ir(&stage1, &prog);
    assert!(
        ir1.contains("value: 7"),
        "stage1 IR must contain value: 7 (not a hello/empty table hit), got:\n{ir1}"
    );
    assert_eq!(boot, ir1, "bootstrap vs stage1 for literal 7");

    let stage2 = compile_stage2(&stage1);
    let ir2 = run_emit_ir(&stage2, &prog);
    assert!(
        ir2.contains("value: 7"),
        "stage2 IR must contain value: 7, got:\n{ir2}"
    );
    assert_eq!(boot, ir2, "bootstrap vs stage2 for literal 7");
}

#[test]
fn grouped_newlines_match_bootstrap_ir() {
    let prog = write_temp_sal(
        "fn add(a: Int, b: Int) -> Int\n    a + b\n\nfn main() -> Int\n    add(\n        (\n            1\n            + 2\n        ),\n        4\n    )\n",
    );
    let boot = bootstrap_ir(&prog);
    let stage1 = compile_selfhost(false);
    let ir1 = run_emit_ir(&stage1, &prog);
    assert_eq!(
        boot, ir1,
        "bootstrap vs stage1 for a call split inside parentheses"
    );
    let stage2 = compile_stage2(&stage1);
    let ir2 = run_emit_ir(&stage2, &prog);
    assert_eq!(
        boot, ir2,
        "bootstrap vs stage2 for a call split inside parentheses"
    );

    let bin = PathBuf::from(format!(
        "/tmp/sal-grouped-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&prog);
        cmd.arg("-o");
        cmd.arg(&bin);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 failed to compile grouped newlines: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&bin).output().expect("run grouped bin");
    assert_eq!(
        run.status.code(),
        Some(7),
        "add((1 + 2), 4) split across lines must exit 7; stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// stage1 compiles this through its C backend. The string must be the one the bootstrap prints:
/// a call in the middle of a concatenation is a fresh string, not a freed literal reused.
#[test]
fn stage1_c_path_prints_call_inside_concat() {
    let stage1 = compile_selfhost(false);
    let src = root().join("tests/lang/drops/drop_call_in_string_concat.sal");
    let bin = PathBuf::from(format!(
        "/tmp/sal-concat-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&src);
        cmd.arg("-o");
        cmd.arg(&bin);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 failed to compile the concat program: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&bin).output().expect("run concat bin");
    assert_eq!(
        run.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim_end(),
        "(b == 0LL);"
    );
}

#[test]
fn stage1_minus_o_compiles_not_copies() {
    let stage1 = compile_selfhost(false);

    // hello -> exit 42
    let hello_bin = PathBuf::from(format!(
        "/tmp/sal-hello-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(root().join("examples/hello.sal"));
        cmd.arg("-o");
        cmd.arg(&hello_bin);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 -o hello failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&hello_bin).output().expect("run hello bin");
    assert_eq!(run.status.code(), Some(42), "compiled hello must exit 42");

    // main returning 7 -> exit 7
    let seven_src = write_temp_sal("fn main() -> Int\n    7\n");
    let seven_bin = PathBuf::from(format!(
        "/tmp/sal-seven-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&seven_src);
        cmd.arg("-o");
        cmd.arg(&seven_bin);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 -o seven failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&seven_bin).output().expect("run seven bin");
    assert_eq!(run.status.code(), Some(7), "compiled seven must exit 7");

    // Must not be a copy of stage1 itself
    let stage1_bytes = std::fs::read(&stage1).unwrap();
    let hello_bytes = std::fs::read(&hello_bin).unwrap();
    let seven_bytes = std::fs::read(&seven_bin).unwrap();
    assert_ne!(
        stage1_bytes, hello_bytes,
        "hello bin must not be copy of stage1"
    );
    assert_ne!(
        stage1_bytes, seven_bytes,
        "seven bin must not be copy of stage1"
    );
    assert_ne!(hello_bytes, seven_bytes, "hello and seven bins must differ");
}

#[test]
fn selfhost_import_two_modules_run() {
    let project = root().join("tests/import_graph");
    let a_path = project.join("a.sal");

    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: true,
    };
    let boot_ir = {
        let _guard = LINK_LOCK.lock().expect("link lock");
        compile_file(&a_path, &opts)
            .expect("bootstrap compile import graph")
            .ir_text
    };

    let stage1 = compile_selfhost(false);
    let ir1 = run_emit_ir_in(&stage1, &a_path, &project, "import-ir-s1");
    assert_eq!(boot_ir, ir1, "bootstrap vs stage1 IR for import graph");

    let bin = PathBuf::from(format!(
        "/tmp/sal-import-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&a_path);
        cmd.arg("-o");
        cmd.arg(&bin);
        cmd.env("SAL_PROJECT_ROOT", &project);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 -o import failed: stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&bin).output().expect("run import bin");
    assert_eq!(
        run.status.code(),
        Some(42),
        "import graph must return helper(): stderr={} stdout={}",
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );

    let stage2 = compile_stage2(&stage1);
    let ir2 = run_emit_ir_in(&stage2, &a_path, &project, "import-ir-s2");
    assert_eq!(boot_ir, ir2, "bootstrap vs stage2 IR for import graph");
    assert_eq!(ir1, ir2, "stage1 vs stage2 IR for import graph");
}

#[test]
fn selfhost_import_alias_ir_and_run() {
    let project = root();
    let main_path = project.join("examples/import_alias.sal");

    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: project.clone(),
        skip_link: true,
    };
    let boot_ir = {
        let _guard = LINK_LOCK.lock().expect("link lock");
        compile_file(&main_path, &opts)
            .expect("bootstrap compile import_alias")
            .ir_text
    };

    let stage1 = compile_selfhost(false);
    let ir1 = run_emit_ir_in(&stage1, &main_path, &project, "import-alias-ir-s1");
    assert_eq!(
        boot_ir, ir1,
        "bootstrap vs stage1 IR for import alias example"
    );

    let bin = PathBuf::from(format!(
        "/tmp/sal-import-alias-bin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let status = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&main_path);
        cmd.arg("-o");
        cmd.arg(&bin);
        cmd.env("SAL_PROJECT_ROOT", &project);
        cmd.current_dir(&project);
        stage1_output(cmd)
    };
    assert_eq!(
        status.status.code(),
        Some(0),
        "stage1 -o import_alias failed: stderr={}",
        String::from_utf8_lossy(&status.stderr)
    );
    let run = Command::new(&bin).output().expect("run import_alias bin");
    assert_eq!(
        run.status.code(),
        Some(10),
        "import_alias must return L.helper() == 10: stderr={} stdout={}",
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );

    let stage2 = compile_stage2(&stage1);
    let ir2 = run_emit_ir_in(&stage2, &main_path, &project, "import-alias-ir-s2");
    assert_eq!(
        boot_ir, ir2,
        "bootstrap vs stage2 IR for import alias example"
    );
    assert_eq!(ir1, ir2, "stage1 vs stage2 IR for import alias example");
}

#[test]
fn selfhost_instrumented_clean_on_hello() {
    let bin = compile_selfhost(true);
    let hello = root().join("examples/hello.sal");
    let out = {
        let mut cmd = Command::new(&bin);
        cmd.arg(&hello);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("inst"));
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "instrumented selfhost exit != 0: stderr={stderr}"
    );
    for ev in [
        "LEAK",
        "OOB",
        "USE_AFTER_FREE",
        "DOUBLE_FREE",
        "BAD_PLACE",
        "NAN",
        "INF",
    ] {
        assert!(
            !stderr.contains(ev),
            "instrumented stderr contains {ev}: {stderr}"
        );
    }
    let boot = bootstrap_ir(&hello);
    let got = String::from_utf8(out.stdout).expect("utf8");
    assert_eq!(boot, got, "instrumented emit IR must still match bootstrap");
}

#[test]
fn selfhost_instrumented_releases_assignment_nodes() {
    let bin = compile_selfhost(true);
    let program = write_temp_sal("fn main() -> Int\n    x = 1\n    x\n");
    let out = {
        let mut cmd = Command::new(&bin);
        cmd.arg(&program)
            .env("SAL_SELFHOST_CACHE", unique_cache_dir("inst-assignment"))
            .current_dir(root());
        stage1_output(cmd)
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "instrumented selfhost failed: {stderr}");
    assert!(!stderr.contains("LEAK"), "assignment leaked: {stderr}");
    assert_eq!(bootstrap_ir(&program), String::from_utf8(out.stdout).unwrap());
}

/// The passes that rewrite the body of every function (`desugar_break`, `qualify`, `lower_fns`)
/// must release the old body instead of leaving it behind by the overwrite. Several functions,
/// a `while` and a `break` exercise them.
#[test]
fn selfhost_instrumented_releases_rewritten_fn_bodies() {
    let bin = compile_selfhost(true);
    let program = write_temp_sal(
        "fn first(n: Int) -> Int\n    n + 1\n\nfn second(n: Int) -> Int\n    i = 0\n    while i < n\n        if i == 3\n            break\n        i = i + 1\n    i\n\nfn main() -> Int\n    first(second(5))\n",
    );
    let out = {
        let mut cmd = Command::new(&bin);
        cmd.arg(&program);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("inst-bodies"));
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "instrumented selfhost exit != 0: stderr={stderr}");
    assert!(!stderr.contains("LEAK"), "rewritten bodies leak: {stderr}");
    let boot = bootstrap_ir(&program);
    let got = String::from_utf8(out.stdout).expect("utf8");
    assert_eq!(boot, got, "instrumented emit IR must still match bootstrap");
    let _ = fs::remove_file(&program);
}

/// Programs with imports go through `qualify`, the module graph, monomorphization and the
/// lambda specialization: the prelude with lambdas (`each`, `map`) and a generic from another
/// module. The instrumented selfhost builds them with no event: no `LEAK` of the copies those
/// passes make, and no `DOUBLE_FREE` of a `TProgram` handed by value (`sp_run`).
fn instrumented_clean_on_import(rel: &str) {
    let bin = compile_selfhost(true);
    let program = root().join(rel);
    let exe = PathBuf::from(format!(
        "/tmp/sal-inst-imports-{}-{}",
        std::process::id(),
        program.file_stem().unwrap().to_string_lossy()
    ));
    let out = {
        let mut cmd = Command::new(&bin);
        cmd.arg(&program)
            .arg("-o")
            .arg(&exe)
            .env("SAL_SELFHOST_CACHE", unique_cache_dir("inst-imports"))
            .current_dir(root());
        stage1_output(cmd)
    };
    let _ = fs::remove_file(&exe);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{rel}: instrumented selfhost failed: {stderr}");
    for ev in ["LEAK", "OOB", "USE_AFTER_FREE", "DOUBLE_FREE", "BAD_PLACE"] {
        assert!(!stderr.contains(ev), "{rel}: instrumented stderr contains {ev}: {stderr}");
    }
}

// One test per program: the instrumented stage1 takes minutes on each, and CI runs them in
// separate jobs (`scripts/test-area.sh selfhost-inst-*`).
#[test]
fn selfhost_instrumented_clean_on_imports_list_each() {
    instrumented_clean_on_import("tests/lang/collections/list_each.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_list_map_strings() {
    instrumented_clean_on_import("tests/lang/collections/list_map_strings.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_generic_cross_module() {
    instrumented_clean_on_import("tests/lang/generics/generic_cross_module.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_generic_struct_cross_module() {
    instrumented_clean_on_import("tests/lang/generics/generic_struct_cross_module.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_list_prelude_map_reduce() {
    instrumented_clean_on_import("tests/lang/collections/list_prelude_map_reduce.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_const_import() {
    instrumented_clean_on_import("tests/lang/modules/const_import.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_method_module() {
    instrumented_clean_on_import("tests/lang/modules/method_module.sal");
}

#[test]
fn selfhost_instrumented_clean_on_imports_channel_producer() {
    instrumented_clean_on_import("tests/lang/threads/channel_producer.sal");
}

/// SPEC «Enlace con Rust»: stage1 lowers `extern fn` to the bootstrap's IR (the `extern fn … =
/// @sym(…)` lines, the moves to Rust, the caller's `String` result), builds the `[rust]` crate of
/// `tests/ffi/basic` with cargo and links it. The outputs are those `tests/rust_ffi.rs` fixes
/// from the SPEC and `rs/src/lib.rs`.
#[test]
fn selfhost_links_rust_extern_fns() {
    let stage1 = compile_selfhost(false);
    let project = root().join("tests/ffi/basic");
    for (file, want) in [
        (
            "main.sal",
            "add 42\nscale 60\nnot true\nlen 4\nhola, sal!\nSAL!\nkept 10\nbytes 12 10 4\n",
        ),
        ("more.sal", "sum 6\nAB-X C\nR\nkept 14\n"),
    ] {
        let src = project.join(file);
        let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
            .args(["emit", "ir"])
            .arg(&src)
            .current_dir(&project)
            .output()
            .expect("bootstrap emit ir");
        assert!(boot.status.success(), "{file}: bootstrap emit ir failed");
        let got = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&src)
                .env("SAL_PROJECT_ROOT", &project)
                .env("SAL_SELFHOST_CACHE", unique_cache_dir("ffi-ir"))
                .current_dir(root());
            stage1_output(cmd)
        };
        let boot_ir = String::from_utf8_lossy(&boot.stdout).to_string();
        assert!(boot_ir.contains("extern fn rs_shout = @rs_shout(ptr) -> ptr"), "{file}: {boot_ir}");
        assert_eq!(boot_ir, String::from_utf8_lossy(&got.stdout), "{file}: selfhost IR differs");

        let bin = sal_out().join(format!("selfhost-ffi-{}-{file}.bin", std::process::id()));
        let built = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&src)
                .arg("-o")
                .arg(&bin)
                .env("SAL_PROJECT_ROOT", &project)
                .env("SAL_SELFHOST_CACHE", unique_cache_dir("ffi-build"))
                .current_dir(root());
            stage1_output(cmd)
        };
        assert!(
            built.status.success() && bin.is_file(),
            "{file}: selfhost build failed: {}{}",
            String::from_utf8_lossy(&built.stdout),
            String::from_utf8_lossy(&built.stderr)
        );
        let run = Command::new(&bin).output().expect("run");
        let _ = fs::remove_file(&bin);
        assert_eq!(run.status.code(), Some(0), "{file}: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(String::from_utf8_lossy(&run.stdout), want, "{file}");
    }
}

/// The checks of an `extern fn` in the selfhost, each with the message of its rule (the
/// conformance run only asks that these programs are rejected).
#[test]
fn selfhost_rejects_bad_extern_fns() {
    let stage1 = compile_selfhost(false);
    for (file, needle) in [
        ("err_extern_attr.sal", "an `extern fn` takes no attributes"),
        ("err_extern_body.sal", "an `extern fn` has no body"),
        ("err_extern_type_params.sal", "an `extern fn` has no type parameters"),
        ("err_extern_list_param.sal", "E_TYPE: an `extern fn` parameter is"),
        ("err_extern_mut_string.sal", "E_TYPE: an `extern fn` parameter is"),
        ("err_extern_unit_param.sal", "E_TYPE: an `extern fn` parameter is"),
        ("err_extern_layout_struct.sal", "E_TYPE: an `extern fn` parameter is"),
        ("err_extern_ref_return.sal", "E_TYPE: an `extern fn` returns"),
        ("err_extern_spawn.sal", "is an `extern fn`, which is only called"),
        ("err_extern_parallel.sal", "is an `extern fn`, which is only called"),
        ("err_extern_missing_symbol.sal", "E_TYPE: `extern fn rs_nowhere` has no definition"),
        ("err_extern_moves_string.sal", "use of moved value `s`"),
        ("err_extern_borrow_mut_shared.sal", "E_BORROW"),
        ("err_extern_effect.sal", "uses effect `io`"),
    ] {
        let out = std::env::temp_dir().join(format!("sal-ffi-err-{}-{file}", std::process::id()));
        let res = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(root().join("tests/lang/ffi").join(file))
                .arg("-o")
                .arg(&out)
                .env("SAL_SELFHOST_CACHE", unique_cache_dir("ffi-err"))
                .current_dir(root());
            stage1_output(cmd)
        };
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
        assert!(!out.is_file(), "{file}: selfhost built a program it must reject");
        assert!(text.contains(needle), "{file}: expected `{needle}`, got: {text}");
    }
}

#[test]
fn selfhost_clones_and_drops_enum_struct_payload() {
    let stage1 = compile_selfhost(false);
    let program = root().join("tests/memory/enum_struct_clone.sal");
    let bin = PathBuf::from(format!("/tmp/sal-enum-struct-clone-{}", std::process::id()));
    let ir = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&program).current_dir(root());
        stage1_output(cmd)
    };
    assert!(ir.status.success(), "selfhost IR: {}", String::from_utf8_lossy(&ir.stderr));
    assert_eq!(bootstrap_ir(&program), String::from_utf8(ir.stdout).unwrap());
    let built = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&program).arg("-o").arg(&bin).current_dir(root());
        stage1_output(cmd)
    };
    assert!(built.status.success(), "selfhost build: {}", String::from_utf8_lossy(&built.stderr));
    let run = Command::new(&bin).output().expect("run enum struct clone");
    assert_eq!(run.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&run.stderr));
}

#[test]
fn undeclared_effect_is_rejected_like_bootstrap() {
    let stage1 = compile_selfhost(false);
    let cases = [
        ("io", "fn main() -> Int\n    print_str(d\"x\")\n    0\n"),
        ("alloc", "fn main() -> Int\n    s = strdup(d\"x\")\n    0\n"),
        ("gpu", "fn main() -> Int ! alloc\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    g = to gpu t\n    0\n"),
    ];
    for (effect, src) in cases {
        let prog = write_temp_sal(src);
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&prog);
            cmd.args(["-o", "/tmp/sal-fx-bad.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("fx-bad"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        assert_ne!(
            out.status.code(),
            Some(0),
            "`{effect}` use must be rejected"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("uses effect `{effect}`")),
            "stderr for {effect}: {stderr}"
        );
    }
    let ok = write_temp_sal("fn main() -> Int ! io, alloc\n    print_str(d\"x\")\n    0\n");
    let out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&ok);
        cmd.args(["-o", "/tmp/sal-fx-ok.out"]);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("fx-ok"));
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn parse_failure_returns_result_err_nonzero() {
    let stage1 = compile_selfhost(false);
    let bad = write_temp_sal("this is not a sal program !!!\n");
    let cache = unique_cache_dir("parse-err");
    let out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&bad);
        cmd.env("SAL_SELFHOST_CACHE", &cache);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_ne!(
        out.status.code(),
        Some(0),
        "invalid source must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Err("),
        "stderr must show Result Err, got: {stderr}"
    );
    assert!(
        out.stdout.is_empty() || !String::from_utf8_lossy(&out.stdout).contains("fn main:"),
        "parse failure must not emit IR"
    );

    // Valid source still exits 0 and emits IR
    let good = write_temp_sal("fn main() -> Int\n    7\n");
    let out_ok = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&good);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("parse-ok"));
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(out_ok.status.code(), Some(0));
    let ir = String::from_utf8_lossy(&out_ok.stdout);
    assert!(ir.contains("value: 7"), "got: {ir}");
}

#[test]
fn incremental_ir_cache_hit_on_second_emit() {
    let stage1 = compile_selfhost(false);
    let prog = write_temp_sal("fn main() -> Int\n    11\n");
    let cache = unique_cache_dir("inc");

    let out1 = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&prog);
        cmd.env("SAL_SELFHOST_CACHE", &cache);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        out1.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let ir1 = String::from_utf8(out1.stdout).expect("utf8");
    assert!(ir1.contains("value: 11"));

    let metas: Vec<_> = std::fs::read_dir(&cache)
        .expect("cache dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("meta"))
        .collect();
    assert!(!metas.is_empty(), "expected cache meta after first emit");
    let meta0 = std::fs::read_to_string(&metas[0]).expect("meta0");
    assert!(meta0.contains("hit=0"), "first emit must be miss: {meta0}");

    let out2 = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&prog);
        cmd.env("SAL_SELFHOST_CACHE", &cache);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(out2.status.code(), Some(0));
    let ir2 = String::from_utf8(out2.stdout).expect("utf8");
    assert_eq!(ir1, ir2, "cached IR must match");
    let meta1 = std::fs::read_to_string(&metas[0]).expect("meta1");
    assert!(meta1.contains("hit=1"), "second emit must be hit: {meta1}");

    // Source change must miss
    std::fs::write(&prog, "fn main() -> Int\n    12\n").expect("rewrite");
    let out3 = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&prog);
        cmd.env("SAL_SELFHOST_CACHE", &cache);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(out3.status.code(), Some(0));
    let ir3 = String::from_utf8(out3.stdout).expect("utf8");
    assert!(ir3.contains("value: 12"), "got: {ir3}");
    assert_ne!(ir1, ir3);
    let metas2: Vec<_> = std::fs::read_dir(&cache)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("meta"))
        .collect();
    let any_miss = metas2.iter().any(|p| {
        std::fs::read_to_string(p)
            .map(|s| s.contains("hit=0"))
            .unwrap_or(false)
    });
    assert!(any_miss, "changed source must create a miss meta");
}

/// The cache key names the compiler binary (mtime and size): rebuilding stage1 in place must not
/// reuse IR emitted by the previous binary.
#[test]
fn ir_cache_is_invalidated_when_the_compiler_binary_changes() {
    let stage1 = compile_selfhost(false);
    let prog = write_temp_sal("fn main() -> Int\n    17\n");
    let cache = unique_cache_dir("bin-change");
    let bin = std::env::temp_dir().join(format!("sal-stage1-copy-{}", std::process::id()));
    fs::copy(&stage1, &bin).expect("copy stage1");

    let emit = |bin: &Path| {
        let mut cmd = Command::new(bin);
        cmd.arg(&prog)
            .env("SAL_SELFHOST_CACHE", &cache)
            .current_dir(root());
        let out = stage1_output(cmd);
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8 ir")
    };
    let metas = |count: usize| -> Vec<String> {
        let m: Vec<String> = fs::read_dir(&cache)
            .expect("cache dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("meta"))
            .map(|p| fs::read_to_string(p).expect("meta"))
            .collect();
        assert_eq!(m.len(), count, "meta files: {m:?}");
        m
    };

    let ir = emit(&bin);
    assert!(metas(1)[0].contains("hit=0"), "first emit must miss");
    assert_eq!(emit(&bin), ir, "cached IR must match");
    assert!(metas(1)[0].contains("hit=1"), "same binary must hit");

    // Same path, new binary: one appended byte changes its size (and its mtime).
    let mut added = OpenOptions::new().append(true).open(&bin).expect("open copy");
    added.write_all(b"\0").expect("append byte");
    drop(added);

    assert_eq!(emit(&bin), ir, "rebuilt binary must emit the same IR");
    let m = metas(2);
    assert!(
        m.iter().any(|s| s.contains("hit=0")),
        "rebuilt binary must miss: {m:?}"
    );
    assert_eq!(emit(&bin), ir);
    assert!(
        metas(2).iter().all(|s| s.contains("hit=1")),
        "rebuilt binary must then hit"
    );

    let _ = fs::remove_file(&bin);
}

/// Stage2 runs the selfhost C backend (`emit_c_*`). A regression there once
/// lowered `StrPath.raw + "/" + key` with a bogus left operand, wrote cache
/// paths under `/`, and segfaulted in `write_file`. This test ensures stage2
/// actually populates `SAL_SELFHOST_CACHE` with `.ir`/`.meta` artifacts.
#[test]
fn stage2_emit_ir_writes_selfhost_cache() {
    let stage1 = compile_selfhost(false);
    let stage2 = compile_stage2(&stage1);
    let prog = write_temp_sal("fn main() -> Int\n    13\n");
    let cache = unique_cache_dir("stage2-cache");

    let out = Command::new(&stage2)
        .arg(&prog)
        .env("SAL_SELFHOST_CACHE", &cache)
        .env("SAL_PROJECT_ROOT", root())
        .current_dir(root())
        .output()
        .expect("stage2 emit");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stage2 failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = String::from_utf8(out.stdout).expect("utf8");
    assert!(ir.contains("value: 13"), "got: {ir}");

    let ir_files: Vec<_> = std::fs::read_dir(&cache)
        .expect("cache dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("ir"))
        .collect();
    assert!(
        !ir_files.is_empty(),
        "stage2 must write at least one .ir under SAL_SELFHOST_CACHE ({})",
        cache.display()
    );
    for p in &ir_files {
        assert!(
            p.starts_with(&cache),
            "cache artifact must live under SAL_SELFHOST_CACHE: {}",
            p.display()
        );
        let body = std::fs::read_to_string(p).expect("read cached ir");
        assert!(
            body.contains("fn main:"),
            "cached .ir must contain lowered IR: {}",
            p.display()
        );
    }

    let metas: Vec<_> = std::fs::read_dir(&cache)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("meta"))
        .collect();
    assert!(!metas.is_empty(), "expected .meta after stage2 emit");
    let meta0 = std::fs::read_to_string(&metas[0]).expect("meta");
    assert!(meta0.contains("hit=0"), "first emit must be miss: {meta0}");
}

#[test]
fn selfhost_model_package_tests_exit_zero() {
    let models_src =
        std::fs::read_to_string(root().join("selfhost/models.sal")).expect("models.sal");
    assert!(
        models_src.contains("on gpu")
            && models_src.contains("on tpu")
            && models_src.contains("matmul"),
        "models.sal must run matmul inside on gpu/on tpu"
    );
    assert!(
        models_src.contains("1.0")
            && models_src.contains("2.0")
            && models_src.contains("3.0")
            && models_src.contains("4.0"),
        "A×I coefficients must live in models.sal, not a C builtin"
    );
    assert!(
        !models_src.contains("place_matmul_ai_sum"),
        "models.sal must not call place_matmul_ai_sum"
    );

    // Compile models.sal with the bootstrap LLVM path and require real place launches.
    // No stale .o to drop: the incremental key hashes `src/` and `runtime/` (`SAL_COMPILER_ID`
    // in build.rs), so a codegen change gets a new entry. Wiping `target/incremental` here
    // raced the bootstrap builds of the tests running alongside (a vanished `module.o` at link).
    let opts = CompileOptions {
        toolchain: Default::default(),
        output: None,
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: root(),
        skip_link: false,
    };
    let _guard = LINK_LOCK.lock().expect("link lock");
    let art = compile_file(&root().join("selfhost/models.sal"), &opts).expect("compile models.sal");
    assert!(
        art.llvm.contains("call void @sal_matmul_f32")
            && art.llvm.contains("call void @sal_on_enter(i64 1)")
            && art.llvm.contains("call void @sal_on_enter(i64 2)"),
        "expected gpu/tpu on-enter + matmul in LLVM:\n{}",
        art.llvm
    );
    assert!(
        !art.llvm.contains("sal_place_matmul_ai_sum"),
        "LLVM must not call removed place_matmul_ai_sum builtin"
    );
    let models_bin = art.binary.expect("models binary");
    let models_out = Command::new(&models_bin).output().expect("run models");
    assert_eq!(
        models_out.status.code(),
        Some(0),
        "models.sal returns its last expression (0): stderr={} stdout={}",
        String::from_utf8_lossy(&models_out.stderr),
        String::from_utf8_lossy(&models_out.stdout)
    );
    let models_stdout = String::from_utf8_lossy(&models_out.stdout);
    assert!(
        models_stdout.contains("argmax=3"),
        "expected argmax=3 from on-gpu/tpu matmul, got: {models_stdout}"
    );
    assert!(
        models_stdout.contains("gpu=1") && models_stdout.contains("tpu=1"),
        "expected gpu=1 tpu=1 place launches, got: {models_stdout}"
    );
    drop(_guard);

    let stage1 = compile_selfhost(false);
    let bootstrap = env!("CARGO_BIN_EXE_sal");
    let out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg("test");
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("models"));
        cmd.env("SAL_BOOTSTRAP", bootstrap);
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert_eq!(
        out.status.code(),
        Some(0),
        "model package tests failed: stderr={} stdout={}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("argmax=3"),
        "expected argmax=3 from gpu/tpu place matmul, got: {stdout}"
    );
    assert!(
        stdout.contains("gpu=1") && stdout.contains("tpu=1"),
        "expected gpu=1 tpu=1 place launches, got: {stdout}"
    );
    assert!(
        stdout.contains("model_tests_ok"),
        "expected model_tests_ok, got: {stdout}"
    );
}

#[test]
fn selfhost_resolves_git_package_import() {
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;

    static PACKAGE_ENV_LOCK: Mutex<()> = Mutex::new(());

    fn run_git(cwd: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}");
    }

    let repo = tempfile::tempdir().expect("repo");
    fs::write(
        repo.path().join("pkg.sal"),
        "fn dep_value() -> Int\n    9\n",
    )
    .expect("pkg");
    run_git(repo.path(), &["init"]);
    run_git(repo.path(), &["config", "user.email", "t@test"]);
    run_git(repo.path(), &["config", "user.name", "t"]);
    run_git(repo.path(), &["add", "."]);
    run_git(repo.path(), &["commit", "-m", "v1"]);
    run_git(repo.path(), &["tag", "v0.2.0"]);
    let url = format!(
        "file://{}",
        repo.path().canonicalize().expect("canonical").display()
    );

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
    sal_compiler::packages::fetch_packages(&project_root, false).expect("fetch");

    let stage1 = compile_selfhost(false);
    let out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(project_root.join("main.sal"));
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("pkg-selfhost"));
        cmd.env("SAL_PROJECT_ROOT", &project_root);
        cmd.env("SAL_PACKAGES", cache.path());
        cmd.current_dir(&project_root);
        stage1_output(cmd)
    };
    assert_eq!(
        out.status.code(),
        Some(0),
        "selfhost package import failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = String::from_utf8(out.stdout).expect("utf8 ir");
    assert!(
        ir.contains("dep_value") || ir.contains("main"),
        "expected lowered IR, got: {ir}"
    );
}

/// IR text from the bootstrap CLI, which resolves imports like the selfhost does.
fn bootstrap_cli_ir(path: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["emit", "ir"])
        .arg(path)
        .current_dir(root())
        .output()
        .expect("run sal emit ir");
    assert_eq!(
        out.status.code(),
        Some(0),
        "bootstrap emit ir failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf8 ir")
}

/// Files where the selfhost already emits the same IR as the bootstrap. Grow this
/// list as the selfhost closes gaps; never shrink it.
const PARITY_FILES: &[&str] = &[
    "benches/framebuffer/fill_copy.sal",
    "benches/speed/work.sal",
    "corpus/bytes_if_phi.sal",
    "corpus/column_ops.sal",
    "corpus/early_return.sal",
    "corpus/effects.sal",
    "corpus/forward_fused.sal",
    "corpus/load_salt.sal",
    "corpus/moves.sal",
    "corpus/newtypes.sal",
    "corpus/drop_ro_params.sal",
    "corpus/drop_flags.sal",
    "corpus/drop_list_struct.sal",
    "corpus/drop_temporaries.sal",
    "corpus/drop_rebind.sal",
    "corpus/enum_match.sal",
    "corpus/param_modes.sal",
    "corpus/drop_struct_inline_list.sal",
    "corpus/places.sal",
    "corpus/string_plus.sal",
    "corpus/string_concat_n.sal",
    "corpus/arena.sal",
    "examples/column_cpu.sal",
    "examples/column_gpu.sal",
    "examples/forward.sal",
    "examples/forward_salt.sal",
    "examples/gpu_roundtrip.sal",
    "examples/hello.sal",
    "examples/import_alias_left.sal",
    "examples/import_alias_right.sal",
    "examples/import_alias.sal",
    "examples/infer/tiny_decode.sal",
    "examples/infer/tiny_prefill.sal",
    "examples/instrument_nan.sal",
    "examples/instrument_oob.sal",
    "examples/plot_csv.sal",
    "examples/salt_matmul.sal",
    "examples/std_io_smoke.sal",
    "examples/transformer_gpu.sal",
    "pkg.sal",
    "selfhost/ast/tytext.sal",
    "selfhost/sem/attrs.sal",
    "selfhost/pkg/cache.sal",
    "selfhost/emit/cbuiltin.sal",
    "selfhost/emit/cenv.sal",
    "selfhost/emit/cextern.sal",
    "selfhost/sem/checks.sal",
    "selfhost/emit/cir.sal",
    "selfhost/sem/device.sal",
    "selfhost/ir/desc.sal",
    "selfhost/ir/drops.sal",
    "selfhost/sem/effects.sal",
    "selfhost/emit/emit.sal",
    "selfhost/ir/extern_fns.sal",
    "selfhost/ir/frc.sal",
    "selfhost/ir/fuse.sal",
    "selfhost/ir/fused.sal",
    "selfhost/pkg/str_path.sal",
    "selfhost/sem/infer.sal",
    "selfhost/ir/ir.sal",
    "selfhost/emit/irtext.sal",
    "selfhost/front/lexer.sal",
    "selfhost/main.sal",
    "selfhost/models.sal",
    "selfhost/pkg/modules.sal",
    "selfhost/sem/ownership.sal",
    "selfhost/front/parser.sal",
    "selfhost/pkg/qualify.sal",
    "selfhost/pkg/result.sal",
    "selfhost/pkg/rust_link.sal",
    "selfhost/ast/tast.sal",
    "selfhost/emit/tcstate.sal",
    "selfhost/ir/tensorops.sal",
    "selfhost/ast/tshape.sal",
    "selfhost/ast/ttypes.sal",
    "standard/cop_dupstring.sal",
    "standard/cop_elsif.sal",
    "standard/cop_matchif.sal",
    "standard/cop_plusliteral.sal",
    "standard/cop_stringplus.sal",
    "standard/lexer.sal",
    "standard/main.sal",
    "standard/patch.sal",
    "standard/util.sal",
    "std/http/client.sal",
    "std/http/sse.sal",
    "std/io/abi.sal",
    "std/io/cwd.sal",
    "std/io/env.sal",
    "std/io/fs.sal",
    "std/io/io.sal",
    "std/io/net.sal",
    "std/io/pipe.sal",
    "std/io/process.sal",
    "std/io/rand.sal",
    "std/io/time.sal",
    "std/io/util.sal",
    "std/json/build.sal",
    "std/json/parse.sal",
    "std/prelude.sal",
    "std/text/glob.sal",
    "std/text/pattern.sal",
    "std/text/strutil.sal",
    "tests/fixtures/frame_shop.sal",
    "tests/fixtures/frame_where.sal",
    "tests/glue_escape/alias.sal",
    "tests/glue_escape/branch.sal",
    "tests/glue_escape/chain.sal",
    "tests/glue_escape/ctor.sal",
    "tests/import_graph/a.sal",
    "tests/import_graph/b.sal",
    // P5: `for` over a `Dict` lends it and walks the insertion-order cursor.
    "tests/lang/collections/dict_for_after_removals.sal",
    "tests/lang/collections/dict_for_break_return.sal",
    "tests/lang/collections/dict_for_empty.sal",
    "tests/lang/collections/dict_for_int_symbol_keys.sal",
    "tests/lang/collections/dict_for_items.sal",
    "tests/lang/collections/dict_for_items_lent_values.sal",
    "tests/lang/collections/dict_for_keys.sal",
    "tests/lang/collections/dict_for_nested_same_dict.sal",
    "tests/lang/collections/dict_for_param_ref.sal",
    "tests/lang/collections/dict_for_temporary.sal",
    "tests/lang/control_flow/for_dict_ref.sal",
    // P6: `get`/`pop` with a default, `popitem` (prelude `impl Dict`), `setdefault`, `update`.
    "tests/lang/collections/dict_copy.sal",
    "tests/lang/collections/dict_get_default.sal",
    "tests/lang/collections/dict_p6_temporaries.sal",
    "tests/lang/collections/dict_pop.sal",
    "tests/lang/collections/dict_popitem.sal",
    "tests/lang/collections/dict_setdefault.sal",
    "tests/lang/collections/dict_update.sal",
    "tests/lang/collections/dict_order_clone.sal",
    "tests/lang/collections/dict_int_keys.sal",
    "tests/lang/collections/dict_key_outlives_caller.sal",
    "tests/lang/collections/dict_keys_values.sal",
    "tests/lang/collections/dict_len_remove.sal",
    "tests/lang/collections/dict_symbol_keys.sal",
    // The Rust bootstrap and selfhost compiler must agree on generic protocol
    // shorthand, alias-qualified protocols, and the independent ordered map.
    "tests/lang/modules/protocol_alias_claim.sal",
    "tests/lang/modules/generic_protocol_name_shadow.sal",
    "tests/lang/modules/generic_protocol_bound_arg_shadow.sal",
    "tests/lang/modules/protocol_alias_any.sal",
    "tests/lang/protocols/generic_any_protocol_parameter.sal",
    "tests/lang/protocols/generic_bound_consuming_method.sal",
    "tests/lang/protocols/generic_bound_explicit_type_argument.sal",
    "tests/lang/protocols/generic_bound_forwarding.sal",
    "tests/lang/protocols/generic_bound_mut_method.sal",
    "tests/lang/protocols/generic_bound_static_dispatch.sal",
    "tests/lang/protocols/generic_parameterized_protocol_parameter.sal",
    "tests/lang/protocols/generic_protocol_parameter.sal",
    "tests/lang/protocols/generic_protocol_parameter_effect.sal",
    "tests/lang/protocols/generic_protocol_parameter_independent.sal",
    "tests/lang/protocols/generic_protocol_parameter_ref.sal",
    "tests/lang/protocols/generic_struct_bound.sal",
    "tests/lang/mapping/generic_mapping_builder_dispatch.sal",
    "tests/lang/mapping/generic_static_builder.sal",
    "tests/lang/mapping/dict_mapping_supported_keys.sal",
    "tests/lang/mapping/tree_map_basic.sal",
    "tests/lang/mapping/tree_map_string_values.sal",
    "tests/lang/mapping/tree_map_struct_values.sal",
    "tests/lang/mapping/tree_map_compound.sal",
    "tests/lang/mapping/tree_map_custom_key.sal",
    "tests/lang/mapping/tree_map_custom_key_literal.sal",
    "tests/lang/mapping/tree_map_literal.sal",
    "tests/lang/mapping/tree_map_membership_delete.sal",
    "tests/lang/mapping/tree_map_mutations.sal",
    "tests/lang/mapping/tree_map_ordered_bounds.sal",
    "tests/lang/mapping/tree_map_protocols.sal",
    "tests/lang/mapping/tree_map_stress.sal",
    "tests/lang/drops/reassign_dict_chain.sal",
    "tests/lang/drops/reassign_dict_conditional.sal",
    "tests/lang/drops/reassign_dict_from_local.sal",
    "tests/lang/drops/reassign_dict_from_parameter.sal",
    "tests/lang/drops/reassign_dict_in_loop.sal",
    "tests/lang/drops/reassign_dict_literals.sal",
    "tests/lang/drops/reassign_list_from_local.sal",
    "tests/lang/drops/reassign_string_from_local.sal",
    "tests/lang/drops/discard_struct_from_fn.sal",
    "tests/lang/drops/discard_struct_method_and_loop.sal",
    "tests/lang/drops/discard_struct_ctor_and_generic.sal",
    "tests/lang/drop_impl/discarded_value_drops_at_statement.sal",
    "tests/lang/collections/dict_remove_owned_key.sal",
    "tests/lang/collections/float_to_str_beside_dict_literal.sal",
    "tests/lang/collections/dict_index_float_to_str.sal",
    "tests/lang/collections/dict_keys_loop_put_concat.sal",
    "tests/lang/ownership/for_ref_copied_within_scope.sal",
    "tests/lang/mapping/dict_nested_arena_resize.sal",
    "tests/lang/mapping/dict_nested_owned_list_replacement.sal",
    "tests/lang/mapping/dict_nested_owned_replacement.sal",
    "tests/lang/mapping/dict_nested_scalar_operations.sal",
    "tests/lang/mapping/index_custom_immutable_map.sal",
    "tests/lang/mapping/literal_custom_frozen_bool_map.sal",
    "tests/lang/mapping/membership_custom_frozen_map.sal",
    "tests/lang/mapping/nested_bracket_mixed_keys.sal",
    "tests/lang/mapping/nested_compound_arithmetic.sal",
    "tests/lang/mapping/nested_compound_float.sal",
    "tests/lang/mapping/nested_compound_loan_ends_after_store.sal",
    "tests/lang/mapping/nested_compound_mixed_keys.sal",
    "tests/lang/mapping/nested_compound_rhs_once.sal",
    "tests/lang/mapping/nested_deep_copy_survives_clear.sal",
    "tests/lang/mapping/nested_deep_insert_leaf.sal",
    "tests/lang/mapping/nested_deep_membership_delete.sal",
    "tests/lang/mapping/nested_deep_mixed_keys.sal",
    "tests/lang/mapping/nested_delete_owned_leaf.sal",
    "tests/lang/mapping/nested_dot_read_write.sal",
    "tests/lang/mapping/nested_insert.sal",
    "tests/lang/mapping/nested_mixed_dot_records.sal",
    "tests/lang/mapping/nested_owned_arena_bytes_export.sal",
    "tests/lang/mapping/nested_owned_arena_list_export.sal",
    "tests/lang/mapping/nested_owned_arena_string_export.sal",
    "tests/lang/mapping/nested_owned_bytes_insert_delete.sal",
    "tests/lang/mapping/nested_owned_bytes_replace.sal",
    "tests/lang/mapping/nested_owned_dict_replace.sal",
    "tests/lang/mapping/nested_owned_insert_and_remove.sal",
    "tests/lang/mapping/nested_owned_list_replace.sal",
    "tests/lang/mapping/nested_owned_path_key_retained.sal",
    "tests/lang/mapping/nested_owned_string_replace.sal",
    "tests/lang/mapping/nested_scalar_copy.sal",
    "tests/lang/mapping/nested_shared_bytes.sal",
    "tests/lang/mapping/nested_shared_dict.sal",
    "tests/lang/mapping/nested_shared_key_not_retained.sal",
    "tests/lang/mapping/nested_shared_list.sal",
    "tests/lang/mapping/nested_shared_static_string.sal",
    "tests/lang/mapping/nested_shared_string.sal",
    "tests/lang/mapping/nested_third_level_gated.sal",
    "tests/lang/mapping/comprehension_borrowed_list.sal",
    "tests/lang/mapping/comprehension_dict_keys.sal",
    "tests/lang/mapping/comprehension_duplicate_keys.sal",
    "tests/lang/mapping/comprehension_evaluation_order.sal",
    "tests/lang/mapping/comprehension_filter.sal",
    "tests/lang/mapping/comprehension_ident_key.sal",
    "tests/lang/mapping/comprehension_inverted_index.sal",
    "tests/lang/mapping/comprehension_items.sal",
    "tests/lang/mapping/comprehension_literal_value.sal",
    "tests/lang/mapping/comprehension_nested.sal",
    "tests/lang/mapping/comprehension_nested_for.sal",
    "tests/lang/mapping/comprehension_owned_list.sal",
    "tests/lang/mapping/comprehension_range.sal",
    "tests/lang/mapping/comprehension_return_context.sal",
    "tests/lang/mapping/comprehension_tree_map.sal",
    "tests/lang/mapping/comprehension_typed.sal",
    // Type arguments of `map[U]`/`reduce[U]` bound through a lambda (`x * 10` with `x: &Int`
    // is an `Int`; a local from a generic call has its substituted type).
    "tests/lang/collections/list_map.sal",
    "tests/lang/collections/list_prelude_map_reduce.sal",
    "tests/lang/collections/struct_impl_collection.sal",
    // `any[P]` vtable functions in the IR (`sal_any_drop_<T>`, `<T>__<m>__any`, also for a
    // generic protocol claimed with arguments), and the box of a lent argument numbered before
    // the call and released after it.
    "tests/lang/modules/provided_imported_protocol.sal",
    "tests/lang/modules/provided_mut_ref_imported.sal",
    "tests/lang/modules/static_imported_protocol.sal",
    "tests/lang/protocols/any_enum_payload.sal",
    "tests/lang/protocols/generic_claim.sal",
    "tests/lang/protocols/generic_provided_lambda.sal",
    "tests/lang/protocols/generic_provided.sal",
    "tests/lang/protocols/generic_provided_two_types_one_module.sal",
    "tests/lang/protocols/generic_static_two_types.sal",
    "tests/lang/protocols/impl_foreign_type_any.sal",
    "tests/lang/protocols/impl_foreign_type.sal",
    "tests/lang/protocols/impl_nominal_any.sal",
    "tests/lang/protocols/impl_nominal.sal",
    "tests/lang/protocols/protocol_names_prelude_option.sal",
    "tests/lang/protocols/provided_enum.sal",
    "tests/lang/protocols/provided_method_run.sal",
    "tests/lang/protocols/provided_override.sal",
    "tests/lang/protocols/provided_selfhost.sal",
    "tests/lang/protocols/provided_through_any.sal",
    "tests/lang/protocols/provided_two_types_one_module.sal",
    "tests/lang/protocols/provided_uses_lambda.sal",
    "tests/lang/protocols/static_override.sal",
    "tests/lang/protocols/static_provided.sal",
    "tests/lang/reflect/default_run.sal",
    "tests/lang/reflect/fields_run.sal",
    "tests/lang/reflect/from_dict_run.sal",
    "tests/lang/reflect/get_set_run.sal",
    "tests/lang/reflect/nested_dotted.sal",
    "tests/lang/reflect/own_method_wins.sal",
    "tests/lang/reflect/protocol_over_reflect.sal",
    "tests/lang/reflect/set_struct_and_lists.sal",
    "tests/lang/reflect/to_dict_run.sal",
    "tests/lang/syntax/comments_in_blocks.sal",
    // The copy of a generic fn made for a lambda argument substitutes its type parameters in the
    // body too (`List.new[T]()` in `List.filter`); `let g = x => …` keeps its binding.
    "tests/lang/collections/list_filter_strings.sal",
    "tests/lang/functions/lambda_let.sal",
    // An `any[P]` local owns its box (released behind its flag), a String or enum handed over by a
    // method called through `any` is the caller's, and a constructor argument is boxed right after
    // it is lowered.
    "tests/lang/protocols/any_assign_and_field.sal",
    "tests/lang/protocols/any_let_owned_value.sal",
    "tests/lang/protocols/any_return_statement.sal",
    "tests/lang/protocols/any_show_run.sal",
    "tests/lang/protocols/any_struct_fields_run.sal",
    "tests/lang/reflect/through_any.sal",
    "tests/lang/symbols/sym_colon.sal",
    "tests/lang/symbols/sym_const.sal",
    "tests/lang/symbols/sym_copy.sal",
    "tests/lang/symbols/sym_eq.sal",
    "tests/lang/symbols/sym_from.sal",
    "tests/lang/symbols/sym_match.sal",
    "tests/lang/symbols/sym_to_str.sal",
    "tests/lang/numeric/float_leading_dot.sal",
    "tests/lang/drops/drop_dict_get_int_payload_let.sal",
    "tests/lang/drops/drop_dict_get_int_payload_tail.sal",
    "tests/lang/drops/drop_enum_bytes_payload.sal",
    "tests/lang/ownership/match_arm_without_binding_keeps_value_ok.sal",
    "tests/lang/ownership/mut_ref_local_parameter.sal",
    "tests/lang/ownership/mut_ref_local_parameter_reborrow.sal",
    "tests/lang/ownership/mut_ref_local_parameter_struct.sal",
    "tests/lang/ownership/mut_ref_struct_in_branch.sal",
    // A cell written from a `match` arm and from nested branches inside a loop.
    "tests/lang/ownership/mut_ref_cell_in_match.sal",
    "tests/lang/ownership/mut_ref_cell_in_nested_branches.sal",
    "tests/lang/ownership/mut_ref_local_write_through.sal",
    "tests/lang/ownership/mut_ref_local_loop.sal",
    "tests/lang/ownership/mut_ref_local_reborrow.sal",
    "tests/lang/ownership/mut_ref_local_one_field.sal",
    "tests/lang/ownership/mut_ref_local_string_field.sal",
    "tests/lang/ownership/mut_ref_local_shared_reborrow.sal",
    "tests/lang/ownership/mut_ref_local_shared_field.sal",
    "tests/lang/ownership/mut_ref_in_struct_field.sal",
    "tests/lang/ownership/mut_ref_local_return.sal",
    "tests/lang/ownership/mut_ref_local_multiple.sal",
    "tests/lang/ownership/mut_ref_local_inferred_expr.sal",
    "tests/lang/ownership/mut_ref_local_inferred_builtin.sal",
    "tests/lang/ownership/mut_ref_local_string_reassign.sal",
    "tests/lang/ownership/mut_ref_local_bool_float.sal",
    "tests/lang/ownership/mut_ref_local_arena.sal",
    "tests/lang/strings/get_alias_accumulate.sal",
    "tests/lang/structs/struct_ref_return_field.sal",
    "tests/sal/support/assert.sal",
    "tests/sal/test_glob.sal",
    "tests/sal/test_http_chunk.sal",
    "tests/sal/http_mock_integration.sal",
    "tests/sal/test_json_esc.sal",
    "tests/sal/test_sse.sal",
    "tests/lang/functions/lambda_arg_fn.sal",
    "tests/lang/functions/lambda_arg_multi.sal",
    "tests/lang/functions/lambda_block_body.sal",
    "tests/lang/functions/lambda_capture_int.sal",
    "tests/lang/functions/lambda_effect_inherit.sal",
    "tests/lang/functions/lambda_forward.sal",
    "tests/lang/functions/lambda_generic_ret.sal",
    "tests/lang/functions/lambda_trailing_two_params.sal",
    "tests/lang/ownership/lambda_capture_string.sal",
    "tests/lang/functions/lambda_trailing_method.sal",
    // SPEC «Hilos».
    "tests/lang/threads/spawn_join_sum.sal",
    "tests/lang/threads/spawn_lends_list.sal",
    "tests/lang/threads/spawn_moves_string.sal",
    "tests/lang/threads/thread_drop_joins.sal",
    "tests/lang/threads/thread_join_ends_loan.sal",
    "tests/lang/threads/semaphore_permits.sal",
    "tests/lang/threads/semaphore_workers.sal",
    "tests/lang/threads/mutex_counter.sal",
    "tests/lang/threads/mutex_list.sal",
    "tests/lang/threads/channel_pending_released.sal",
    "tests/lang/threads/channel_producer.sal",
    "tests/lang/threads/channel_recv_match_temp.sal",
    "tests/lang/threads/mutex_string.sal",
    "tests/lang/threads/thread_panic_ends_process.sal",
    "tests/lang/threads/parallel_sum_halves.sal",
    "tests/lang/threads/parallel_moves_strings.sal",
    "tests/lang/threads/parallel_rebinds_name.sal",
    "tests/lang/threads/parallel_in_loop.sal",
    "tests/lang/threads/parallel_unit_block.sal",
    "tests/lang/drops/drop_match_arm_temporaries.sal",
    "tests/lang/control_flow/and_right_operand_after_guard.sal",
    "tests/lang/drops/drop_match_binder_string_concat.sal",
    "tests/lang/drops/drop_match_binder_moved.sal",
    "tests/lang/drops/drop_match_binder_moved_tail.sal",
    "tests/lang/drops/drop_enum_returned_local.sal",
    "tests/lang/drops/drop_enum_if_bound.sal",
    "tests/lang/drops/drop_enum_param_returned.sal",
    "tests/lang/drops/drop_enum_after_loop.sal",
    "tests/lang/drops/drop_bytes_ptr_keeps_owner.sal",
    "tests/lang/drops/drop_bytes_leak_gives_up_buffer.sal",
    "tests/lang/drops/drop_bytes_temp_reader.sal",
    "tests/lang/drops/drop_struct_temp_lent_self.sal",
    "tests/lang/drops/drop_elsif_cond_temporaries.sal",
    "tests/lang/drops/drop_string_recursive_owned.sal",
    "tests/lang/drops/drop_string_concat_imported.sal",
    "tests/lang/drops/drop_struct_temp_field_read.sal",
    "tests/lang/drops/drop_enum_recursive_owned.sal",
    // A cloned enum is a box of its own (payload copies included), a reassigned local releases
    // the old box, and a returned `List[String]` owns its strings.
    "tests/lang/drops/drop_enum_clone_owned_payloads.sal",
    "tests/lang/drops/drop_enum_clone_struct_payload.sal",
    // A list of containers owns, clones and pops its elements with their glue.
    "tests/lang/drops/drop_list_of_dicts.sal",
    "tests/lang/drops/drop_list_of_bytes.sal",
    // A dict of containers owns its values, copies them on `clone`/`get` and rewrites them.
    "tests/lang/drops/drop_dict_of_lists.sal",
    "tests/lang/drops/drop_dict_of_dicts.sal",
    "tests/lang/drops/drop_dict_of_bytes.sal",
    // The address of a `String` a `Dict` value or an enum payload stores: the container keeps
    // an `Int` and the `String` is released in its own scope.
    "tests/lang/drops/drop_string_handle_discarded.sal",
    "tests/lang/drops/drop_string_handle_in_dict.sal",
    "tests/lang/drops/drop_string_handle_in_enum.sal",
    "tests/lang/drops/drop_string_handle_in_list.sal",
    "tests/lang/drops/drop_string_handle_in_local.sal",
    "tests/lang/drops/drop_string_handle_in_operator.sal",
    "tests/lang/drops/drop_string_handle_in_vec.sal",
    // A fresh temporary handed to `str_as_int` only reads it and is released at statement end.
    "tests/lang/drops/drop_string_handle_temp_is_freed.sal",
    // `s.into_raw()` consumes the String and hands over its block: nothing frees it in the
    // scope and the caller releases it by hand (SPEC «Frontera de asas»).
    "tests/lang/drops/drop_string_into_raw_hands_over_block.sal",
    "tests/lang/drops/drop_string_handle_passed_to_call.sal",
    "tests/lang/drops/drop_string_handle_returned.sal",
    // A generic enum box with a Copy payload bound by a pattern: the binder aliases nothing on
    // the heap, so the box is released (`gvf:` and the constructor's arguments in the selfhost,
    // plus `retc:`/`dx_call_is_copy` for a call, `dx_bin_is_bool`/`dx_bin_is_scalar` for an
    // operator, `fcp:` for a field, `dx_if_is_copy` for an `if`, `dx_deref_is_copy` for `*p` and
    // `lcopy:` for `xs.get(i)` of a list of scalars).
    "tests/lang/drops/drop_enum_generic_int_payload.sal",
    "tests/lang/drops/drop_enum_generic_call_payload.sal",
    "tests/lang/drops/drop_enum_generic_bin_payload.sal",
    "tests/lang/drops/drop_enum_generic_field_payload.sal",
    "tests/lang/drops/drop_enum_generic_if_payload.sal",
    "tests/lang/drops/drop_enum_generic_deref_payload.sal",
    "tests/lang/drops/drop_enum_generic_list_get_payload.sal",
    // The field of a struct with type parameters once the instance is fixed (`Box[Int].v`, a
    // struct monomorphized before the drop pass) is a Copy scalar too.
    "tests/lang/drops/drop_enum_generic_struct_field_payload.sal",
    // The constructor of a generic enum fixes its type parameters with the payload (`Yes(s)` is an
    // `Opt[String]`), so a method on the binder (`v.len()`) resolves in both compilers.
    "tests/lang/methods/method_float_tan.sal",
    "tests/lang/methods/method_generic_enum_payload.sal",
    "tests/lang/methods/implicit_shared_self.sal",
    "tests/lang/methods/implicit_protocol_self.sal",
    "tests/lang/methods/implicit_generic_self.sal",
    "tests/lang/drops/drop_enum_reassign_local.sal",
    "tests/lang/drops/drop_list_returned_with_strings.sal",
    "tests/lang/drops/drop_list_returned_inline_strings.sal",
    "tests/lang/drops/drop_string_passthru_owned.sal",
    "tests/lang/drops/drop_match_arm_block_local_tail.sal",
    "tests/lang/modules/prelude_builtin_wrappers.sal",
    // A unit variant arm over a `&Option` (`None`) tests the tag; a `while` tail has no value.
    "tests/lang/drops/drop_match_fresh_enum_call.sal",
    "tests/lang/drops/drop_match_arm_block_local.sal",
    "tests/lang/drops/drop_match_arm_branches.sal",
    "tests/lang/drops/drop_string_moved_by_operator_tail.sal",
    "tests/lang/drops/drop_enum_same_name_sibling_branches.sal",
    "tests/lang/drops/drop_match_arm_moved_param.sal",
    "tests/lang/drops/drop_struct_moved_on_one_branch.sal",
    "tests/lang/control_flow/if_branch_ends_in_while.sal",
    "tests/lang/control_flow/while_tail_has_no_value.sal",
    // A struct of scalar fields in a variant is owned by the enum box (`sal_enum_set_struct_flat`).
    "tests/lang/enums/enum_owns_flat_struct_payload.sal",
    "tests/lang/structs/struct_enum_payload.sal",
    // A struct held by a `List`.
    "tests/lang/structs/struct_in_list.sal",
    // `XField(XIdent(name), field)` binds a nested field like the bootstrap.
    "tests/lang/control_flow/nested_variant_pattern.sal",
    // `for` (`for_loops.rs` / `for_loops.sal`): ranges, `&xs`, a temporary iterable, `break`,
    // `return`, and the loop variable that shadows an outer name; a `let` that shadows in a loop;
    // by value (`for_resolve`: an owned `List` moved, reversed and popped) and the elements that a
    // moved list or `d.keys()` hands out.
    "tests/lang/control_flow/for_range_sum.sal",
    "tests/lang/control_flow/for_range_bounds_once.sal",
    "tests/lang/control_flow/for_range_end_fixed.sal",
    "tests/lang/control_flow/for_var_shadows.sal",
    "tests/lang/control_flow/for_nested_break.sal",
    "tests/lang/control_flow/for_break_return.sal",
    "tests/lang/control_flow/let_shadow_assign_in_loop.sal",
    "tests/lang/collections/for_ref_list.sal",
    "tests/lang/collections/for_ref_temp.sal",
    "tests/lang/collections/for_ref_break_strings.sal",
    "tests/lang/collections/for_value_strings.sal",
    "tests/lang/collections/for_value_ints.sal",
    "tests/lang/collections/for_value_break.sal",
    "tests/lang/collections/for_value_keys.sal",
    "tests/lang/collections/for_value_param.sal",
    "tests/lang/collections/for_value_clone.sal",
    "tests/lang/collections/for_value_dict_param.sal",
    "tests/lang/drops/drop_pop_moved_list.sal",
    "tests/lang/drops/drop_pop_dict_keys.sal",
    "tests/lang/drops/drop_tail_moves_some_paths.sal",
    "tests/lang/drops/drop_if_value_owned.sal",
    "tests/lang/drops/drop_rebind_owned_and_ref.sal",
    "tests/lang/drops/drop_rebind_unit_variant.sal",
    "tests/lang/drops/drop_match_struct_payload_paths.sal",
    "tests/lang/drops/drop_struct_container_fields.sal",
    // Scalar `match` (`lower_match_chain` in src/ir.rs, `lower_match_*` in fuse.sal) and enums
    // with `match`: the same `Switch`/`EnumMake` text.
    "tests/lang/control_flow/match_int.sal",
    "tests/lang/control_flow/match_int_field.sal",
    "tests/lang/control_flow/match_string.sal",
    "tests/lang/control_flow/match_regex.sal",
    "tests/lang/control_flow/match_arm_block.sal",
    "tests/lang/control_flow/match_arm_return.sal",
    "tests/lang/control_flow/match_arm_early_return.sal",
    "tests/lang/control_flow/match_nested_refutable_falls_through.sal",
    "tests/lang/control_flow/match_nested_same_outer.sal",
    "tests/lang/control_flow/match_exhaustive_forms.sal",
    "tests/lang/control_flow/match_name_takes_rest.sal",
    "tests/lang/control_flow/match_unit_variant_assigns.sal",
    "tests/lang/control_flow/match_local_ctor_unit.sal",
    "tests/lang/control_flow/paren_line_after_block.sal",
    "tests/lang/modules/fn_named_where.sal",
    "tests/lang/drops/match_name_moves_scrutinee.sal",
    "tests/lang/ownership/get_mut_lends_element.sal",
    "tests/lang/ownership/match_lent_element_payload.sal",
    "tests/lang/enums/enum_nullary.sal",
    "tests/lang/enums/enum_three_variants.sal",
    "tests/lang/enums/enum_multi_field.sal",
    "tests/lang/enums/enum_wildcard.sal",
    "tests/lang/enums/enum_match.sal",
    "tests/lang/enums/enum_recursive.sal",
    "tests/lang/enums/enum_pass_return.sal",
    "tests/lang/enums/enum_qualified_nullary.sal",
    "tests/lang/enums/enum_box_id.sal",
    "tests/lang/enums/enum_owns.sal",
    "tests/lang/enums/enum_list_moved.sal",
    "tests/lang/enums/match_ref_unit.sal",
    "tests/lang/enums/generic_enum_param_drop.sal",
    "tests/lang/enums/variant_chain_payload_guard.sal",
    // Lambdas (inlined at each call) and `try`/`Result`/`Option` in the IR.
    "tests/lang/functions/lambda.sal",
    "tests/lang/functions/lambda_captures.sal",
    "tests/lang/functions/lambda_twice.sal",
    "tests/lang/functions/trailing_lambda_suite.sal",
    "tests/lang/try/try.sal",
    "tests/lang/try/try_option.sal",
    "tests/lang/try/try_string_payload.sal",
    "tests/lang/try/try_propagates_err.sal",
    "tests/lang/drop_impl/try_failure_releases.sal",
    "tests/lang/drops/drop_copy_struct_assign.sal",
    "tests/lang/drops/drop_copy_struct_payload_local.sal",
    "tests/lang/drops/drop_field_moved_in_branch.sal",
    "tests/lang/drops/drop_method_tail_moves_param.sal",
    "tests/lang/drops/drop_struct_ctor_moved_in_branch.sal",
    "tests/lang/drops/drop_argv_owned.sal",
    "tests/lang/drops/drop_struct_from_string_match.sal",
    "tests/lang/drops/drop_field_moved_in_branch_local.sal",
    "tests/lang/drops/drop_struct_if_value.sal",
    "tests/lang/drops/drop_taken_payload_rewrapped.sal",
    "tests/lang/drops/drop_field_moved_in_expr_arm.sal",
    "tests/lang/drops/drop_return_taken_struct_payload.sal",
    "tests/lang/drops/drop_taken_struct_payload_in_branch.sal",
    "tests/lang/drops/drop_struct_payload_moved_in_branch.sal",
    "tests/lang/drops/drop_struct_payload_rebound.sal",
    "tests/lang/drops/drop_struct_alias_moved_in_branch.sal",
    "tests/lang/drops/drop_read_only_builtin_arg.sal",
    "tests/lang/structs/field_write_in_loop_releases_old_block.sal",
    "tests/lang/structs/copy_struct_clone_has_no_box.sal",
    "tests/lang/structs/copy_struct_deref_copies.sal",
    "tests/lang/enums/copy_struct_payload_is_owned.sal",
    "tests/lang/structs/copy_struct_assign_is_a_value.sal",
    "tests/lang/drops/drop_pop_through_reference.sal",
    "tests/lang/drops/drop_enum_returned_from_owned_field.sal",
    "tests/lang/drops/drop_moved_in_match_arm_value.sal",
    "tests/lang/drops/drop_moved_in_and_operand.sal",
    "tests/lang/drops/drop_moved_in_if_expression.sal",
    "tests/lang/drops/drop_moved_in_loop_return.sal",
    "tests/lang/drops/drop_unit_arm_beside_moving_arm.sal",
    "tests/lang/drops/moved_on_every_path_is_not_released.sal",
    // Fields moved out of a pattern binder or by a `return`, popped enum boxes, arm scopes.
    "tests/lang/drops/match_payload_field_moved.sal",
    "tests/lang/drops/pop_enum_box_released.sal",
    "tests/lang/drops/nested_struct_field_moved_twice.sal",
    "tests/lang/drops/match_arm_struct_local_released.sal",
    "tests/lang/drops/match_local_ctor_binder_concat.sal",
    "tests/lang/drops/return_field_beside_release.sal",
    "tests/lang/drops/payload_from_moved_field.sal",
    "tests/lang/mapping/spread_iterable_source.sal",
    "tests/lang/mapping/union_iterable_source.sal",
    "tests/lang/mapping/union_iterable_struct_value.sal",
    "tests/lang/mapping/walk_break_return.sal",
    "tests/lang/mapping/walk_comprehension.sal",
    "tests/lang/mapping/walk_custom_map.sal",
    "tests/lang/mapping/walk_generic.sal",
    "tests/lang/mapping/walk_struct_value.sal",
    "tests/lang/mapping/walk_tree_map.sal",
    "tests/lang/structs/clone_scalar_wrapper_field.sal",
    "tests/lang/drops/any_param_released.sal",
    "tests/lang/protocols/any_args_boxed_in_order.sal",
    "tests/lang/drops/try_failure_releases_structs.sal",
    "tests/lang/mapping/nested_owned_parameter_root.sal",
    "tests/lang/mapping/nested_computed_string_keys.sal",
    "tests/lang/mapping/nested_owned_field_root.sal",
    "tests/lang/functions/operand_order_beside_temporaries.sal",
    "tests/lang/protocols/any_operand_order.sal",
    "tests/lang/drops/temp_struct_scalar_field_operand.sal",
    "tests/lang/drops/temp_struct_in_condition.sal",
    "tests/lang/generics/method_self_call_consuming.sal",
    "tests/lang/ownership/copied_struct_reference_once_freed.sal",
    "tests/lang/ownership/borrow_field_of_get_ok.sal",
    "tests/lang/ownership/borrow_ends_in_ref_of_call_ok.sal",
    "tests/lang/ownership/borrow_of_binder_in_operator_arm.sal",
    "tests/lang/enums/match_value_method.sal",
    "tests/lang/tensors/tensor_literal_returned.sal",
    "tests/lang/tensors/ops_on_lent_tensor.sal",
    "tests/lang/tensors/tensor_literal_signs.sal",
    "tests/lang/ownership/block_struct_field_store.sal",
    "tests/lang/ownership/copy_block_field_store.sal",
    "tests/lang/ownership/copy_block_field_read.sal",
    "tests/lang/ownership/copy_block_field_copy.sal",
    "tests/lang/ownership/copy_block_field_replaced.sal",
    "tests/lang/ownership/copy_block_param_written.sal",
    "tests/lang/ownership/copy_block_param_lent_mut.sal",
    "tests/lang/ownership/copy_block_if_value.sal",
    "tests/lang/ownership/copy_block_returned.sal",
    "tests/lang/ownership/copy_block_param_returned.sal",
    "tests/lang/ownership/copy_block_in_constructor.sal",
    "tests/lang/ownership/copy_block_deref.sal",
    "tests/lang/ownership/copy_block_temporary.sal",
    "tests/lang/ownership/copy_block_in_list.sal",
    "tests/lang/ownership/copy_block_in_dict.sal",
    "tests/lang/ownership/copy_block_methods.sal",
    "tests/lang/ownership/ref_choice_struct.sal",
    "tests/lang/ownership/ref_choice_struct_elsif.sal",
    "tests/lang/ownership/ref_choice_struct_match.sal",
    "tests/lang/ownership/ref_choice_struct_match_enum.sal",
    "tests/lang/ownership/ref_choice_method.sal",
    "tests/lang/ownership/ref_choice_field.sal",
    "tests/lang/ownership/ref_choice_struct_loop.sal",
    "tests/lang/ownership/ref_choice_nested.sal",
    "tests/lang/ownership/ref_choice_struct_string.sal",
    "tests/lang/ownership/ref_choice_argument.sal",
    "tests/lang/ownership/ref_choice_struct_param.sal",
    "tests/lang/ownership/ref_choice_by_value.sal",
    "tests/lang/ownership/ref_choice_int.sal",
    "tests/lang/ownership/ref_choice_same_place.sal",
    "tests/lang/ownership/ref_choice_int_match.sal",
    "tests/lang/ownership/ref_choice_newtype.sal",
    "tests/lang/ownership/ref_choice_int_param.sal",
    "tests/lang/ownership/ref_choice_int_params_match.sal",
    "tests/lang/ownership/ref_choice_string.sal",
    "tests/lang/ownership/ref_choice_list.sal",
    "tests/lang/ownership/ref_choice_write_in_sibling.sal",
    "tests/lang/ownership/ref_choice_shared.sal",
    "tests/lang/ownership/field_ref_chosen.sal",
    "tests/lang/ownership/field_ref_element.sal",
    "tests/lang/ownership/field_ref_methods.sal",
    "tests/lang/ownership/field_ref_one_field_struct.sal",
    "tests/lang/ownership/field_ref_overwrites_struct.sal",
    "tests/lang/ownership/field_ref_returned.sal",
    "tests/lang/ownership/field_ref_scalar.sal",
    "tests/lang/ownership/field_ref_string.sal",
    "tests/lang/ownership/read_after_last_use_of_mut.sal",
    "tests/lang/modules/module_field_ref.sal",
    "tests/lang/tensors/tensor_argmax_axes.sal",
    "tests/lang/tensors/tensor_argmax_dynamic_matrix_panics.sal",
    "tests/lang/tensors/tensor_shape_of_higher_rank_operand.sal",
    "tests/lang/tensors/frame_where_result.sal",
    "tests/lang/tensors/frame_where_rebound.sal",
    "tests/lang/tensors/frame_where_length_panics.sal",
    "tests/lang/tensors/struct_temp_tensor_field.sal",
    "tests/lang/ownership/deref_whole_list.sal",
    "tests/lang/ownership/deref_whole_struct.sal",
    "tests/lang/ownership/deref_whole_struct_copy_element.sal",
    "tests/lang/ownership/deref_whole_struct_drop.sal",
    "tests/lang/ownership/deref_whole_struct_popped.sal",
    "tests/lang/ownership/deref_whole_struct_slots.sal",
    "tests/lang/protocols/any_whole_write.sal",
    "tests/lang/drops/clone_nested_flat_struct.sal",
    "tests/lang/structs/lifetime_struct_field_write.sal",
    "tests/lang/tensors/struct_tensor_field_clone.sal",
    "tests/lang/tensors/struct_tensor_field_dict_get.sal",
    "tests/lang/tensors/struct_tensor_field_in_option.sal",
    "tests/lang/tensors/struct_tensor_field_list_clone.sal",
    "tests/lang/tensors/struct_tensor_field_list_pop.sal",
    "tests/lang/tensors/struct_tensor_field_moved_in.sal",
    "tests/lang/tensors/struct_tensor_field_moved_out.sal",
    "tests/lang/tensors/struct_tensor_field_nested_in_list.sal",
    "tests/lang/tensors/struct_tensor_field_on_some_path.sal",
    "tests/lang/tensors/struct_tensor_field_reassigned.sal",
    "tests/lang/tensors/struct_tensor_field_replaced.sal",
    "tests/lang/tensors/tensor_matmul_with_prelude.sal",
    "tests/lang/tensors/tensor_ops_with_prelude.sal",
    "tests/lang/tensors/tensor_fn_result_before_return.sal",
    "tests/lang/tensors/tensor_fn_result_in_branches.sal",
    "tests/lang/tensors/tensor_fn_result_in_loop.sal",
    "tests/lang/tensors/tensor_literal_assigned_again.sal",
    "tests/lang/tensors/tensor_local_handed_by_branch.sal",
    "tests/lang/tensors/tensor_loop_moves_on_one_path.sal",
    "tests/lang/tensors/tensor_loop_returns_early.sal",
    "tests/lang/tensors/tensor_moved_on_one_path.sal",
    "tests/lang/tensors/tensor_param_moved_by_to.sal",
    "tests/lang/tensors/tensor_param_moved_by_to_returned.sal",
    "tests/lang/tensors/tensor_to_in_branch.sal",
    "tests/lang/tensors/tensor_broadcast_dynamic_with_static.sal",
    "tests/lang/tensors/tensor_matmul_softmax_of_calls.sal",
    "tests/lang/tensors/tensor_reduce_and_softmax_returned.sal",
    "tests/lang/tensors/tensor_reduce_dynamic_rows.sal",
    "tests/lang/tensors/tensor_reduce_everything.sal",
    "tests/lang/tensors/tensor_reduce_rank3.sal",
    "tests/lang/tensors/tensor_reduce_then_op.sal",
    "tests/lang/tensors/tensor_rope_keeps_operand.sal",
    "tests/lang/tensors/tensor_softmax_by_axis.sal",
    "tests/lang/tensors/tensor_softmax_dynamic_rows.sal",
    "tests/lang/tensors/tensor_softmax_keeps_operand.sal",
    "tests/lang/tensors/tensor_softmax_of_param_returned.sal",
    "tests/lang/tensors/tensor_transpose_dynamic_rows.sal",
    "tests/lang/tensors/tensor_transpose_rank3.sal",
    "tests/lang/tensors/tensor_broadcast_both_operands.sal",
    "tests/lang/tensors/tensor_broadcast_column.sal",
    "tests/lang/tensors/tensor_broadcast_compare_not.sal",
    "tests/lang/tensors/tensor_broadcast_dynamic_mismatch_panics.sal",
    "tests/lang/tensors/tensor_broadcast_dynamic_rows.sal",
    "tests/lang/tensors/tensor_broadcast_in_loop.sal",
    "tests/lang/tensors/tensor_broadcast_left_operand.sal",
    "tests/lang/tensors/tensor_broadcast_lower_rank.sal",
    "tests/lang/tensors/tensor_broadcast_result_type.sal",
    "tests/lang/tensors/tensor_broadcast_row.sal",
    "tests/lang/tensors/tensor_not_of_scalar_compare.sal",
    "tests/lang/tensors/tensor_ops_on_call_operands.sal",
    "tests/lang/tensors/tensor_rank3_param_ops.sal",
    "tests/lang/tensors/tensor_rank3_scalar_op.sal",
    "tests/lang/tensors/tensor_where_not_mask.sal",
    "tests/lang/control_flow/match_float_value_arithmetic.sal",
    "tests/lang/tensors/tensor_after_early_return.sal",
    "tests/lang/tensors/tensor_carried_by_while_and_if.sal",
    "tests/lang/tensors/tensor_dynamic_rows_branches.sal",
    "tests/lang/tensors/tensor_if_value_from_lent.sal",
    "tests/lang/tensors/tensor_in_if_branch.sal",
    "tests/lang/tensors/tensor_literal_computed_cells.sal",
    "tests/lang/tensors/tensor_literal_lent_in_loop.sal",
    "tests/lang/tensors/tensor_literal_ops_in_loop.sal",
    "tests/lang/tensors/tensor_matmul_in_loop.sal",
    "tests/lang/tensors/tensor_matmul_outside_and_on.sal",
    "tests/lang/tensors/tensor_moved_in_one_branch.sal",
    "tests/lang/tensors/tensor_moved_through_loop.sal",
    "tests/lang/tensors/tensor_on_gpu_in_if.sal",
    "tests/lang/tensors/tensor_on_op_after_matmul.sal",
    "tests/lang/tensors/tensor_on_silu_of_matmul.sal",
    "tests/lang/tensors/tensor_on_two_matmuls.sal",
    "tests/lang/tensors/tensor_on_with_statements.sal",
    "tests/lang/tensors/tensor_op_in_match_arm.sal",
    "tests/lang/tensors/tensor_op_on_call_result.sal",
    "tests/lang/tensors/tensor_param_lengths_by_fn.sal",
    "tests/lang/tensors/tensor_reassigned_in_if.sal",
    "tests/lang/tensors/tensor_return_inside_loop.sal",
    "tests/lang/tensors/tensor_returned_in_loop.sal",
    "tests/lang/tensors/tensor_same_names_in_several_fns.sal",
    "tests/lang/tensors/tensor_scalar_float_param.sal",
    "tests/lang/tensors/tensor_scalar_from_match.sal",
    "tests/lang/tensors/tensor_scalar_int_param.sal",
    "tests/lang/tensors/tensor_struct_field_in_loop.sal",
    "tests/lang/tensors/tensor_swapped_in_loop.sal",
    "tests/lang/tensors/tensor_temp_in_while_condition.sal",
    "tests/lang/tensors/newtype_literal.sal",
    "tests/lang/tensors/newtype_local.sal",
    "tests/lang/tensors/newtype_operator.sal",
    "tests/lang/tensors/newtype_returned.sal",
    "tests/lang/tensors/newtype_argument.sal",
    "tests/lang/tensors/newtype_lent.sal",
    "tests/lang/tensors/newtype_through_fns.sal",
    "tests/lang/tensors/newtype_nested.sal",
    "tests/lang/tensors/newtype_moved_in_branch.sal",
    "tests/lang/tensors/newtype_rebound_in_branch.sal",
    "tests/lang/tensors/newtype_in_loop.sal",
    "tests/lang/tensors/newtype_clone.sal",
    "tests/lang/tensors/newtype_field_store.sal",
    "tests/lang/tensors/newtype_rebound.sal",
    "tests/lang/tensors/newtype_in_list.sal",
    "tests/lang/tensors/newtype_in_dict.sal",
    "tests/lang/tensors/newtype_in_enum.sal",
    "tests/lang/tensors/list_of_tensors.sal",
    "tests/lang/tensors/list_of_tensors_clone.sal",
    "tests/lang/tensors/list_of_tensors_set.sal",
    "tests/lang/tensors/list_of_tensors_pop.sal",
    "tests/lang/tensors/enum_payload_lent.sal",
    "tests/lang/tensors/enum_payload_moved.sal",
    "tests/lang/tensors/option_of_tensor.sal",
    "tests/lang/tensors/tensor_owned_on_some_paths.sal",
    "tests/lang/tensors/frame_string_column.sal",
    "tests/lang/structs/tensor_named_struct.sal",
    // A `Symbol` field keeps the struct descriptor; a `Copy` struct from another module passed
    // by value is not moved; a fn whose tail is a slot (`get_mut`) keeps its `&mut` argument in a cell.
    "tests/lang/drops/drop_clone_then_method.sal",
    "tests/lang/modules/module_struct_value.sal",
    "tests/lang/structs/field_assign_through_mut_call.sal",
    "tests/lang/structs/symbol_field_in_list.sal",
    // Every other valid mapping program: their IR already matched before the mapping parity fix.
    "tests/lang/mapping/annotated_dict_literal_drop.sal",
    "tests/lang/mapping/compound_arithmetic.sal",
    "tests/lang/mapping/compound_computed_key_once.sal",
    "tests/lang/mapping/compound_custom_mutable_map.sal",
    "tests/lang/mapping/compound_float.sal",
    "tests/lang/mapping/delete_custom_mutable_map.sal",
    "tests/lang/mapping/delete_dot_and_bracket.sal",
    "tests/lang/mapping/delete_function_regression.sal",
    "tests/lang/mapping/delete_key_evaluated_once.sal",
    "tests/lang/mapping/delete_symbol.sal",
    "tests/lang/mapping/dict_at_key_scope.sal",
    "tests/lang/mapping/dict_at_list.sal",
    "tests/lang/mapping/dict_at_nested_dict.sal",
    "tests/lang/mapping/dict_at_owned_clone_independent.sal",
    "tests/lang/mapping/dict_at_owned_field.sal",
    "tests/lang/mapping/dict_at_string.sal",
    "tests/lang/mapping/dict_clear_reuse.sal",
    "tests/lang/mapping/dict_scalar_at_mut.sal",
    "tests/lang/mapping/dict_scalar_at.sal",
    "tests/lang/mapping/explicit_generic_factory.sal",
    "tests/lang/mapping/generic_borrowed_field_return.sal",
    "tests/lang/mapping/generic_protocol_borrowed_return.sal",
    "tests/lang/mapping/index_borrowed_string.sal",
    "tests/lang/mapping/index_computed_once.sal",
    "tests/lang/mapping/index_custom_mutable_map.sal",
    "tests/lang/mapping/index_dot_read_write.sal",
    "tests/lang/mapping/index_generic_call_regression.sal",
    "tests/lang/mapping/index_insertion_and_method_collision.sal",
    "tests/lang/mapping/index_scalar_copy_survives_clear.sal",
    "tests/lang/mapping/index_struct_field_regression.sal",
    "tests/lang/mapping/index_symbol_read_write.sal",
    "tests/lang/mapping/literal_computed_int.sal",
    "tests/lang/mapping/literal_duplicate_keys.sal",
    "tests/lang/mapping/literal_evaluation_order.sal",
    "tests/lang/mapping/literal_nested.sal",
    "tests/lang/mapping/literal_return_context.sal",
    "tests/lang/mapping/literal_shorthand.sal",
    "tests/lang/mapping/literal_string_keys.sal",
    "tests/lang/mapping/literal_symbol_keys.sal",
    "tests/lang/mapping/literal_typed_empty.sal",
    "tests/lang/mapping/membership_computed_key_before_receiver.sal",
    "tests/lang/mapping/membership_keeps_owned_key.sal",
    "tests/lang/mapping/membership_key_evaluated_once.sal",
    "tests/lang/mapping/membership_precedence.sal",
    "tests/lang/mapping/membership_short_circuit.sal",
    "tests/lang/mapping/membership_string_symbol_int.sal",
    "tests/lang/mapping/ord_int_compare.sal",
    "tests/lang/mapping/ord_nominal_int.sal",
    "tests/lang/mapping/ord_primitive_int.sal",
    "tests/lang/mapping/ord_primitive_string.sal",
    "tests/lang/mapping/ord_string_compare.sal",
    "tests/lang/mapping/raw_metadata_map_release.sal",
    "tests/lang/mapping/tree_map_slot_reborrow.sal",
    "tests/lang/mapping/tree_map_string_stress.sal",
    // P8: map union `|` / `|=` and literal spread `...m`.
    "tests/lang/mapping/spread_custom_first_entry.sal",
    "tests/lang/mapping/spread_first_and_later.sal",
    "tests/lang/mapping/union_assign_update_order.sal",
    "tests/lang/mapping/union_moves_both_right_wins.sal",
    "tests/lang/mapping/union_string_values_chain.sal",
    "tests/lang/mapping/union_custom_tree_map.sal",
    "tests/lang/mapping/spread_dict_into_tree_map.sal",
    "tests/lang/mapping/union_custom_first_put.sal",
    // Two TreeMap copies of one method used to share spans (`max_span_end` and shifted copies).
    "tests/lang/mapping/tree_map_two_value_types.sal",
    // The methods of an instance copied after the constructors were inferred: building a generic
    // whose field names another generic binds through the instance the copy already names.
    "tests/lang/generics/generic_static_nested_instance_uncalled.sal",
    "tests/lang/mapping/tree_map_param_only.sal",
    // Writing to an existing Dict has no `alloc` (the selfhost demanded it, with E_TYPE).
    "tests/lang/mapping/write_existing_needs_no_alloc.sal",
    "tests/lang/mapping/literal_argument.sal",
    "tests/lang/mapping/literal_in_expression.sal",
    "tests/lang/mapping/union_in_expression.sal",
    "tests/lang/mapping/union_operand_order.sal",
    "tests/lang/mapping/union_expression_string_values.sal",
    "tests/lang/mapping/union_expression_tree_map.sal",
    "tests/lang/mapping/union_in_comprehension_value.sal",
    "tests/lang/mapping/union_field_left.sal",
    "tests/lang/mapping/int_or_beside_maps.sal",
    "tests/lang/mapping/union_argument.sal",
    "tests/lang/mapping/union_inside_literal.sal",
    "tests/lang/mapping/union_right_operand_union.sal",
    "tests/lang/mapping/comprehension_in_expression.sal",
    "tests/lang/mapping/comprehension_argument.sal",
    "tests/lang/mapping/dict_at_direct_use.sal",
    "tests/lang/mapping/read_direct_use.sal",
    "tests/lang/mapping/read_struct_enum_value.sal",
    "tests/lang/mapping/read_struct_nested_and_items.sal",
    "tests/lang/mapping/nested_effectful_rhs.sal",
    "tests/lang/mapping/nested_owned_value_computed.sal",
    "tests/lang/mapping/write_value_reads_map.sal",
    "tests/lang/mapping/nested_write_computed.sal",
    "tests/lang/mapping/write_evaluation_order.sal",
    "tests/lang/mapping/nested_bracket_dot_read_expr.sal",
    "tests/lang/mapping/nested_effectful_key.sal",
    "tests/lang/mapping/nested_compound_effectful_path.sal",
    "tests/lang/mapping/nested_computed_keys.sal",
    "tests/lang/mapping/nested_write_string_key_computed.sal",
    "tests/lang/collections/dict_for_items_struct_value.sal",
    "tests/lang/mapping/comprehension_after_call.sal",
    "tests/lang/mapping/comprehension_in_iterable_and_filter.sal",
    "tests/lang/mapping/comprehension_right_of_and.sal",
    "tests/lang/mapping/comprehension_while_condition.sal",
    "tests/lang/mapping/literal_after_call.sal",
    "tests/lang/mapping/literal_after_key_call.sal",
    "tests/lang/mapping/literal_right_of_and.sal",
    "tests/lang/mapping/literal_while_condition.sal",
    "tests/lang/mapping/union_after_call.sal",
    "tests/lang/mapping/union_right_of_or.sal",
    "tests/lang/mapping/literal_after_read_changed.sal",
    "tests/lang/mapping/comprehension_after_read_changed.sal",
    "tests/lang/mapping/inline_map_beside_temporaries.sal",
    "tests/lang/mapping/inline_map_moves_local_on_one_path.sal",
    "tests/lang/mapping/inline_union_after_call.sal",
    "tests/lang/mapping/inline_map_in_conditions.sal",
    "tests/lang/mapping/inline_map_with_try.sal",
    "tests/lang/mapping/inline_map_in_places.sal",
    "tests/lang/mapping/inline_map_in_lambda.sal",
    "tests/lang/mapping/literal_reads_lent_argument.sal",
    "tests/lang/mapping/literal_reads_concatenated_operands.sal",
    "tests/lang/mapping/literal_changes_constructor_argument.sal",
    "tests/lang/drops/exit_return_struct_moved_later.sal",
    "tests/lang/drops/exit_try_struct_moved_later.sal",
    "tests/lang/drops/exit_return_in_loop_struct_moved.sal",
    "tests/lang/drops/exit_return_two_structs_moved_later.sal",
    "tests/lang/drops/exit_return_in_arm_struct_moved.sal",
    "tests/lang/drops/exit_return_struct_returned_later.sal",
    "tests/lang/drops/exit_try_between_struct_moves.sal",
    "tests/lang/drops/exit_try_argument_after_struct.sal",
    "tests/lang/drops/exit_return_in_loop_struct_pushed.sal",
    "tests/lang/drops/exit_return_struct_renamed_in_branch.sal",
    "tests/lang/drops/exit_return_struct_parameter.sal",
    "tests/lang/drops/exit_return_struct_nested_later.sal",
    "tests/lang/drops/exit_try_in_loop_struct_moved.sal",
    "tests/lang/drops/exit_try_local.sal",
    "tests/lang/drops/loops_same_name_owned_elements.sal",
    "tests/lang/drops/same_name_struct_and_string.sal",
    "tests/lang/basics/fn_named_like_runtime.sal",
    "tests/lang/modules/fn_internal_names_imported.sal",
    "tests/lang/basics/fn_named_like_builtin.sal",
    "tests/lang/basics/fn_named_like_clock.sal",
    "tests/lang/threads/fn_named_like_thread_builtin.sal",
    "tests/lang/modules/fn_builtin_names_imported.sal",
    "tests/lang/modules/fn_builtin_names_aliased.sal",
    "tests/lang/modules/fn_builtin_names_with_prelude.sal",
    "tests/lang/strings/read_file_directory.sal",
    "tests/lang/ownership/move_then_break_in_loop.sal",
    "tests/lang/ownership/mut_ref_from_call_field_store.sal",
    "tests/lang/ownership/mut_ref_from_call_flat_struct.sal",
    "tests/lang/ownership/mut_ref_local_field_store.sal",
    "tests/lang/ownership/mut_ref_local_field_store_in_loop.sal",
    "tests/lang/ownership/mut_ref_local_nested_field_store.sal",
    "tests/lang/ownership/mut_ref_local_rebound.sal",
    "tests/lang/ownership/mut_ref_local_store_in_match_arm.sal",
    "tests/lang/ownership/mut_ref_local_store_in_nested_bodies.sal",
    "tests/lang/ownership/mut_ref_of_list_element_field_store.sal",
    "tests/lang/drops/drop_struct_option_field.sal",
    "tests/lang/methods/method_mut_self_enum.sal",
    "tests/lang/ownership/deref_write_enum.sal",
    "tests/lang/ownership/deref_write_enum_choice.sal",
    "tests/lang/ownership/deref_write_enum_field.sal",
    "tests/lang/ownership/deref_write_enum_in_struct.sal",
    "tests/lang/ownership/deref_write_enum_nested.sal",
    "tests/lang/ownership/deref_write_enum_scalar.sal",
    "tests/lang/ownership/deref_write_enum_swap.sal",
    "tests/lang/ownership/match_mut_payload.sal",
    "tests/lang/ownership/match_mut_tree.sal",
    "tests/lang/ownership/read_through_mut_local.sal",
    "tests/lang/methods/enum_self_by_value.sal",
    "tests/lang/ownership/read_through_mut_payload.sal",
    "tests/lang/collections/for_ref_copy_elem_lent.sal",
    "tests/lang/collections/for_ref_copy_elem_returned.sal",
    "tests/lang/mapping/walk_copy_entry_lent.sal",
    "tests/lang/ownership/match_shared_payload_arg.sal",
    "tests/lang/ownership/match_shared_payload_let.sal",
    "tests/lang/ownership/match_shared_payload_return.sal",
    "tests/lang/ownership/match_panic_arm_value.sal",
    "tests/lang/functions/lambda_block_locals.sal",
    "tests/lang/functions/lambda_match_capture.sal",
    "tests/lang/functions/lambda_match_map.sal",
    "tests/lang/functions/lambda_match_option.sal",
    "tests/lang/functions/lambda_match_payload.sal",
    "tests/lang/functions/lambda_match_shadow.sal",
    "tests/lang/strings/concat_long_chain.sal",
    "tests/lang/threads/mutex_option.sal",
    "tests/lang/threads/mutex_enum.sal",
    "tests/lang/drops/rebound_struct_moved_some_paths.sal",
    "tests/lang/drops/rebound_drop_struct_moved_some_paths.sal",
    "tests/lang/drops/rebound_struct_clone_moved_some_paths.sal",
    "tests/lang/drops/rebound_struct_returned_from_loop.sal",
    "tests/lang/drops/struct_clone_moved_into_struct_in_loop.sal",
    "tests/lang/drops/clone_of_temporary_struct.sal",
    "tests/lang/drops/nested_for_same_name_struct.sal",
    "tests/lang/drops/nested_for_same_name_string.sal",
    "tests/lang/drops/let_shadows_owned_struct.sal",
    "tests/lang/enums/match_binder_and_local_same_name.sal",
    "tests/lang/drops/popped_containers_released.sal",
    "tests/lang/drops/popped_containers_through_places.sal",
    "tests/lang/drops/loop_over_returned_strings.sal",
    "tests/lang/drops/exit_return_struct_parameter_read.sal",
    "tests/lang/drops/exit_struct_parameter_kinds.sal",
    "tests/lang/drops/exit_return_inside_branch_value.sal",
    "tests/lang/drops/exit_try_two_locals.sal",
    "tests/lang/drop_impl/exit_order_of_drops.sal",
    "tests/lang/drops/loops_over_returned_dict.sal",
    "tests/lang/drops/loop_over_returned_enums.sal",
    "tests/lang/drops/loops_over_returned_lists.sal",
    "tests/lang/drops/popped_from_returned_lists.sal",
    "tests/lang/drops/temporary_copies_read.sal",
    "tests/lang/drops/drop_for_pop_same_binder_twice.sal",
    "tests/lang/drops/struct_copy_field_write.sal",
    "tests/lang/drops/struct_copy_field_write_loop.sal",
    "tests/lang/drops/struct_copy_field_write_for.sal",
    "tests/lang/drops/struct_copy_from_list_field.sal",
    "tests/lang/drops/struct_popped_field_write.sal",
];

#[test]
fn selfhost_conditional_string_param_drops_match_bootstrap() {
    let stage1 = compile_selfhost(false);
    for rel in [
        "selfhost/ast/tytext.sal",
        "selfhost/sem/attrs.sal",
        "tests/lang/drops/drop_branch_moved_string_param.sal",
        "tests/lang/drops/drop_branch_moved_string_elsif.sal",
        "tests/lang/drops/drop_branch_moved_struct.sal",
    ] {
        let file = root().join(rel);
        assert_eq!(bootstrap_cli_ir(&file), run_emit_ir(&stage1, &file), "{rel}");
    }
}

#[test]
fn selfhost_phase_one_lambda_ir_matches_bootstrap() {
    let stage1 = compile_selfhost(false);
    for rel in PARITY_FILES.iter().filter(|p| p.contains("/lambda_")) {
        let file = root().join(rel);
        assert_eq!(bootstrap_cli_ir(&file), run_emit_ir(&stage1, &file), "{rel}");
    }
}

/// A tensor diagnostic names the same `E_*` code as the bootstrap (`# error:` in the header),
/// so `sal`'s output can be grepped the same way whichever compiler produced it.
#[test]
fn selfhost_tensor_diagnostics_carry_the_bootstrap_code() {
    let stage1 = compile_selfhost(false);
    let dir = root().join("tests/lang/tensors");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .expect("tests/lang/tensors")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|x| x == "sal")
                && p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("err_"))
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no tensor error tests");
    let mut failures = Vec::new();
    for path in files {
        let src = std::fs::read_to_string(&path).expect("read");
        let want = src
            .lines()
            .take_while(|l| l.starts_with('#'))
            .find_map(|l| l.trim_start_matches('#').trim().strip_prefix("error:"))
            .map(|v| v.trim().to_string())
            .expect("error header");
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&path);
            cmd.args(["-o", "/tmp/sal-tensor-diag.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("tensor-diag"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            failures.push(format!("{name}: selfhost compiled a program that must be rejected"));
        } else if !stderr.contains(&want) {
            failures.push(format!("{name}: expected `{want}`, got: {stderr}"));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn selfhost_ir_matches_bootstrap_on_parity_files() {
    let stage1 = compile_selfhost(false);
    let files = selfhost_shard(PARITY_FILES.to_vec());
    let irs = par_map(&files, |rel| {
        let file = root().join(rel);
        (bootstrap_cli_ir(&file), run_emit_ir(&stage1, &file))
    });
    // Every file that differs, each with its first different line.
    let mut failures = Vec::new();
    for (rel, (boot, got)) in files.iter().zip(irs) {
        if boot != got {
            let line = boot.lines().zip(got.lines()).find(|(a, b)| a != b);
            let (a, b) = line.unwrap_or(("(one is longer)", ""));
            failures.push(format!("selfhost IR differs from bootstrap for {rel}\n  left: {a}\n right: {b}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// `ty_holds_any` (`selfhost/sem/protocols.sal`, `type_holds_any` in `src/infer.rs`) walks a
/// type's fields and payloads to reject `clone` of a type holding `any[P]`. On a recursive type
/// (`TStmt`/`Expr`/`TBlock` in the typed AST, `Node` here) it must open each struct and enum once
/// per path: without the `seen` set, stage1 looped and died compiling `selfhost/ir/desc.sal`.
/// Both compilers run under a deadline, so a walk without pruning fails here instead of hanging.
#[test]
fn clone_of_recursive_type_terminates_in_both_compilers() {
    let prog = write_temp_sal(
        "struct Node\n    n: Int\n    kids: List[Node]\n\nfn main() -> Int ! alloc\n    a = Node(1, List.new[Node]())\n    b = a.clone()\n    b.n\n",
    );

    let mut boot_cmd = Command::new(env!("CARGO_BIN_EXE_sal"));
    boot_cmd.args(["emit", "ir"]).arg(&prog).current_dir(root());
    let boot_out = output_within(boot_cmd, 60);
    assert_eq!(
        boot_out.status.code(),
        Some(0),
        "bootstrap failed on a clone of a recursive type: stderr={}",
        String::from_utf8_lossy(&boot_out.stderr)
    );
    let boot = String::from_utf8(boot_out.stdout).expect("utf8 ir");

    let stage1 = compile_selfhost(false);
    let mut cmd = Command::new(&stage1);
    cmd.arg(&prog)
        .env("SAL_SELFHOST_CACHE", shared_cache_dir("recursive-type-clone"))
        .env("SAL_PROJECT_ROOT", root())
        .current_dir(root());
    let out = output_within(cmd, 60);
    assert_eq!(
        out.status.code(),
        Some(0),
        "selfhost failed on a clone of a recursive type: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir = String::from_utf8(out.stdout).expect("utf8 ir");
    assert_eq!(boot, ir, "bootstrap vs stage1 for a clone of a recursive type");
}

/// (source, moved?) pairs; the bootstrap `sal check` must agree with the selfhost.
const OWNERSHIP_CASES: &[(&str, bool)] = &[
    ("fn eat(s: String) -> Int\n    0\n\nfn main() -> Int\n    s = \"a\"\n    n = eat(s)\n    n + str_len(s)\n", true),
    // A by-value argument moves even when the callee only reads it (SPEC «Memoria»).
    ("fn eat(s: String) -> Int\n    str_len(&s)\n\nfn main() -> Int\n    s = \"a\"\n    n = eat(s)\n    n + str_len(&s)\n", true),
    ("fn eat(s: &String) -> Int\n    str_len(s)\n\nfn main() -> Int\n    s = \"a\"\n    n = eat(&s)\n    n + str_len(&s)\n", false),
    ("fn eat(s: String) -> Int\n    0\n\nfn fwd(s: String) -> Int\n    eat(s)\n\nfn main() -> Int\n    s = \"a\"\n    n = fwd(s)\n    n + str_len(s)\n", true),
    ("fn main() -> Int ! alloc\n    xs = list_new[String]()\n    s = int_to_str(7)\n    _a = list_push(xs, s)\n    str_len(s)\n", true),
    ("struct Tag\n    name: String\n    n: Int\n\nfn main() -> Int ! alloc\n    s = int_to_str(7)\n    t = Tag(s, 1)\n    str_len(s)\n", true),
    ("struct P\n    x: Int\n    y: Int\n\nfn main() -> Int\n    p = P(1, 2)\n    q = p\n    p.x + q.y\n", false),
    ("fn main() -> Int\n    s = \"abc\"\n    t = s\n    u = s\n    0\n", true),
    ("fn main() -> Int\n    a = 1\n    b = a\n    c = a\n    0\n", false),
    ("fn main() -> Int ! alloc\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    u = t\n    v = t\n    0\n", true),
    ("fn main() -> Int\n    s = \"x\"\n    t = s\n    s = \"y\"\n    u = s\n    0\n", false),
    ("fn f(s: String) -> String\n    return s\n    0\n", false),
    ("fn main() -> Int\n    s = \"x\"\n    if 1 == 1\n        t = s\n        0\n    else\n        0\n    u = s\n    0\n", true),
    ("fn f(c: Int) -> Int\n    s = \"x\"\n    if c == 1\n        t = s\n        return 0\n    u = s\n    0\n\nfn main() -> Int\n    0\n", false),
];

#[test]
fn use_after_move_matches_bootstrap_check() {
    let stage1 = compile_selfhost(false);
    for (src, moved) in OWNERSHIP_CASES {
        let prog = write_temp_sal(src);
        let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("check")
            .arg(&prog)
            .current_dir(root())
            .output()
            .expect("bootstrap check");
        let boot_moved = String::from_utf8_lossy(&boot.stderr).contains("E_MOVED");
        assert_eq!(boot_moved, *moved, "bootstrap verdict for:\n{src}");
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&prog);
            cmd.args(["-o", "/tmp/sal-own.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("own"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        let self_moved = String::from_utf8_lossy(&out.stderr).contains("use of moved value");
        assert_eq!(self_moved, *moved, "selfhost verdict for:\n{src}");
    }
}

/// (source, is_type_error?) pairs; `sal check` must agree with the selfhost.
const TYPE_CASES: &[(&str, bool)] = &[
    ("fn main() -> Int\n    x = y\n    0\n", true),
    ("fn main() -> Int\n    \"a\"\n", true),
    ("fn main() -> Int\n    if true\n        1\n", true),
    (
        "fn main() -> Int\n    if true\n        1\n    else\n        2\n",
        false,
    ),
    (
        "fn main() -> Int\n    if true\n        1\n    else\n        \"s\"\n",
        true,
    ),
    (
        "fn f(a: Int) -> Int\n    a\n\nfn main() -> Int\n    f(1, 2)\n",
        true,
    ),
    (
        "fn f(a: Int) -> Int\n    a\n\nfn main() -> Int\n    f(\"s\")\n",
        true,
    ),
    ("fn main() -> Int\n    return \"s\"\n", true),
    ("fn main() -> Int\n    1 + \"s\"\n", true),
    ("fn main() -> Int\n    \"s\" + 1\n", true),
    ("fn main() -> Int\n    1.5 % 2\n", true),
    ("fn main() -> Int\n    let x: String = 1\n    0\n", true),
    ("fn main() -> Int\n    return 1\n    2\n", true),
    (
        "fn main() -> Int\n    a = 1\n    b = a + 2 * 3\n    b\n",
        false,
    ),
    ("fn main() -> Float\n    1.5 + 2.0\n", false),
];

#[test]
fn scalar_type_errors_match_bootstrap_check() {
    let stage1 = compile_selfhost(false);
    for (src, is_err) in TYPE_CASES {
        let prog = write_temp_sal(src);
        let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("check")
            .arg(&prog)
            .current_dir(root())
            .output()
            .expect("bootstrap check");
        let boot_err = String::from_utf8_lossy(&boot.stderr).contains("E_TYPE");
        assert_eq!(boot_err, *is_err, "bootstrap verdict for:\n{src}");
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&prog);
            cmd.args(["-o", "/tmp/sal-ty.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("ty"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        assert_eq!(
            out.status.code() != Some(0),
            *is_err,
            "selfhost verdict for:\n{src}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// (source, device/place error?) pairs; `sal check` must agree with the selfhost.
const DEVICE_CASES: &[(&str, bool)] = &[
    (
        "fn main() -> Int ! alloc, gpu\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    on gpu\n        relu(t)\n    0\n",
        true,
    ),
    (
        "fn main() -> Int ! alloc, gpu\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    g = to gpu t\n    on gpu\n        relu(g)\n    0\n",
        false,
    ),
    (
        "fn main() -> Int ! alloc, gpu, tpu\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    g = to gpu t\n    p = to tpu t\n    on gpu\n        matmul(g, p)\n    0\n",
        true,
    ),
    (
        "fn main() -> Int ! alloc, tpu\n    t = tensor[[1.0, 2.0], [3.0, 4.0]]\n    g = to tpu t\n    on tpu kernel\n        relu(g)\n    0\n",
        true,
    ),
    (
        "fn main() -> Int ! alloc, gpu\n    s = \"x\"\n    on gpu\n        s\n    0\n",
        true,
    ),
    (
        "fn main() -> Int ! alloc, gpu\n    s = \"x\"\n    g = to gpu s\n    0\n",
        true,
    ),
];

#[test]
fn device_errors_match_bootstrap_check() {
    let stage1 = compile_selfhost(false);
    for (src, is_err) in DEVICE_CASES {
        let prog = write_temp_sal(src);
        let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("check")
            .arg(&prog)
            .current_dir(root())
            .output()
            .expect("bootstrap check");
        let stderr = String::from_utf8_lossy(&boot.stderr);
        let boot_err = stderr.contains("E_PLACE") || stderr.contains("E_DEVICE");
        assert_eq!(boot_err, *is_err, "bootstrap verdict for:\n{src}\n{stderr}");
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&prog);
            cmd.args(["-o", "/tmp/sal-dev.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("dev"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        assert_eq!(
            out.status.code() != Some(0),
            *is_err,
            "selfhost verdict for:\n{src}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn multi_field_structs_compile_and_run() {
    let stage1 = compile_selfhost(false);
    let src = "struct P\n    x: Int\n    y: Int\n\nstruct Q\n    a: P\n    z: Int\n\nfn norm(p: P) -> Int\n    p.x * p.x + p.y * p.y\n\nfn main() -> Int\n    p = P(3, 4)\n    q = Q(p, 2)\n    p.x = 6\n    norm(p) + q.z + q.a.y\n";
    let prog = write_temp_sal(src);
    let out_bin = std::env::temp_dir().join(format!("sal-struct-{}.out", std::process::id()));
    let out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&prog);
        cmd.arg("-o");
        cmd.arg(&out_bin);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("struct"));
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = Command::new(&out_bin).status().expect("run compiled");
    assert_eq!(run.code(), Some(58));
}

/// (source, is_shape_error?) pairs; `sal check` must agree with the selfhost.
const SHAPE_CASES: &[(&str, bool)] = &[
    ("fn f(a: Tensor[F32, 2, 3] on cpu, b: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = matmul(a, b)\n    0\n\nfn main() -> Int\n    0\n", true),
    ("fn f(a: Tensor[F32, 2, 3] on cpu, b: Tensor[F32, 3, 4] on cpu) -> Int ! alloc\n    c = matmul(a, b)\n    0\n\nfn main() -> Int\n    0\n", false),
    ("fn f(a: Tensor[F32, 2, 3] on cpu, b: Tensor[F32, 3, 4] on cpu, d: Tensor[F32, 5, 6] on cpu) -> Int ! alloc\n    c = matmul(matmul(a, b), d)\n    0\n\nfn main() -> Int\n    0\n", true),
    ("fn f(a: Tensor[F32, 2, 3] on cpu, b: Tensor[I8, 3, 4] on cpu) -> Int ! alloc\n    c = matmul(a, b)\n    0\n\nfn main() -> Int\n    0\n", true),
    ("fn f(a: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = transpose(a)\n    d = matmul(a, c)\n    0\n\nfn main() -> Int\n    0\n", false),
    ("fn f(a: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = transpose(a)\n    d = matmul(c, a)\n    e = matmul(d, a)\n    0\n\nfn main() -> Int\n    0\n", true),
    ("fn f(a: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = reshape(a, 3, 2)\n    d = matmul(a, c)\n    0\n\nfn main() -> Int\n    0\n", false),
    ("fn f(a: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = reshape(a, 4, 2)\n    0\n\nfn main() -> Int\n    0\n", true),
    ("fn f(a: Tensor[F32, 2, 3] on cpu) -> Int ! alloc\n    c = softmax(a, 5)\n    0\n\nfn main() -> Int\n    0\n", true),
];

#[test]
fn shape_errors_match_bootstrap_check() {
    let stage1 = compile_selfhost(false);
    for (src, bad) in SHAPE_CASES {
        let prog = write_temp_sal(src);
        let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("check")
            .arg(&prog)
            .current_dir(root())
            .output()
            .expect("bootstrap check");
        let boot_bad = String::from_utf8_lossy(&boot.stderr).contains("E_SHAPE");
        assert_eq!(boot_bad, *bad, "bootstrap verdict for:\n{src}");
        let out = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&prog);
            cmd.args(["-o", "/tmp/sal-shape.out"]);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("shape"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        let err = String::from_utf8_lossy(&out.stderr);
        let self_bad = err.contains("do not match")
            || err.contains("matmul element")
            || err.contains("rank >= 2")
            || err.contains("volume mismatch")
            || err.contains("axis out of range");
        assert_eq!(self_bad, *bad, "selfhost verdict for:\n{src}\n{err}");
    }
}

/// Programs both compilers build; the selfhost binary must behave like the
/// bootstrap one (exit code and stdout).
const RUN_PARITY: &[&str] = &[
    "corpus/bytes_if_phi.sal",
    "corpus/effects.sal",
    "corpus/early_return.sal",
    "corpus/forward_fused.sal",
    "corpus/moves.sal",
    "examples/forward.sal",
    "examples/gpu_roundtrip.sal",
    "examples/import_alias.sal",
    "examples/import_alias_left.sal",
    "examples/std_io_smoke.sal",
    "examples/cpu_matmul.sal",
    "corpus/drop_ro_params.sal",
    "corpus/drop_flags.sal",
    "corpus/drop_list_struct.sal",
    "corpus/drop_temporaries.sal",
    "corpus/enum_match.sal",
    "corpus/param_modes.sal",
    "corpus/places.sal",
];

#[test]
fn selfhost_binaries_behave_like_bootstrap_binaries() {
    let stage1 = compile_selfhost(false);
    let dir = std::env::temp_dir().join(format!("sal-runpar-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for rel in RUN_PARITY {
        let src = root().join(rel);
        let stem = src.file_stem().unwrap().to_string_lossy().to_string();
        let boot_bin = dir.join(format!("{stem}.boot"));
        let self_bin = dir.join(format!("{stem}.self"));
        let b = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("build")
            .arg(&src)
            .arg("-o")
            .arg(&boot_bin)
            .current_dir(root())
            .output()
            .expect("bootstrap build");
        assert!(
            b.status.success(),
            "bootstrap build {rel}: {}",
            String::from_utf8_lossy(&b.stderr)
        );
        let s = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(&src);
            cmd.arg("-o");
            cmd.arg(&self_bin);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("runpar"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        assert!(
            s.status.success(),
            "selfhost build {rel}: {}",
            String::from_utf8_lossy(&s.stderr)
        );
        let rb = Command::new(&boot_bin).output().expect("run boot");
        let rs = Command::new(&self_bin).output().expect("run self");
        assert_eq!(rb.status.code(), rs.status.code(), "exit code of {rel}");
        assert_eq!(rb.stdout, rs.stdout, "stdout of {rel}");
    }
}

fn language_files() -> Vec<PathBuf> {
    let dir = root().join("tests/lang");
    fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).expect("tests/lang").flatten() {
            let path = e.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .is_some_and(|n| n != "mods" && n != "target")
                {
                    collect(&path, out);
                }
            } else if path.extension().is_some_and(|x| x == "sal") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    collect(&dir, &mut files);
    files.sort();
    files
}

/// The hand-written conformance corpus of `tests/lang` (see `tests/lang.rs`)
/// must also hold for the selfhost compiler: same exit code and stdout for
/// valid programs, a rejection for `# error:` programs. `# xfail:` files are
/// skipped (they document gaps of the bootstrap).
#[test]
fn selfhost_meets_language_conformance() {
    let stage1 = compile_selfhost(false);
    let files = language_files();
    let indexed: Vec<(usize, PathBuf)> = selfhost_shard(files.into_iter().enumerate().collect());
    let failures: Vec<String> = par_map(&indexed, |(idx, path)| {
        let mut failures = Vec::new();
        let src = std::fs::read_to_string(path).expect("read");
        let header: Vec<&str> = src.lines().take_while(|l| l.starts_with('#')).collect();
        let field = |key: &str| -> Option<String> {
            header.iter().find_map(|l| {
                l.trim_start_matches('#')
                    .trim()
                    .strip_prefix(key)
                    .map(|v| v.trim().to_string())
            })
        };
        if field("xfail:").is_some() || field("selfhost-xfail:").is_some() {
            return failures;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        // Two areas can hold files of the same name: the position keeps their binaries apart.
        let out = std::env::temp_dir().join(format!("sal-lang-{}-{idx}-{}", std::process::id(), name));
        let _ = std::fs::remove_file(&out);
        let built = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(path);
            cmd.arg("-o");
            cmd.arg(&out);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("lang"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        if let Some(code) = field("error:") {
            if built.status.success() && out.is_file() {
                failures.push(format!(
                    "{name}: selfhost compiled a program that must be rejected"
                ));
            } else if !String::from_utf8_lossy(&built.stderr).contains(code.as_str()) {
                // Rejected, but for another reason or without the closed code (AGENTS.md):
                // the header names the code, as in tests/lang.rs.
                failures.push(format!(
                    "{name}: expected {code}, selfhost said:\n{}",
                    String::from_utf8_lossy(&built.stderr)
                ));
            }
            let _ = std::fs::remove_file(&out);
            return failures;
        }
        if !built.status.success() || !out.is_file() {
            failures.push(format!(
                "{name}: selfhost failed to build:\n{}",
                String::from_utf8_lossy(&built.stderr)
            ));
            return failures;
        }
        let run = Command::new(&out).output().expect("run");
        let _ = std::fs::remove_file(&out);
        let want: i32 = field("exit:")
            .expect("exit header")
            .parse()
            .expect("exit code");
        let got = run.status.code().unwrap_or(-1);
        if got != want & 0xff {
            failures.push(format!("{name}: exit {got}, expected {}", want & 0xff));
        }
        if let Some(text) = field("stdout:") {
            let got = String::from_utf8_lossy(&run.stdout);
            if got.trim_end() != text {
                failures.push(format!("{name}: stdout {got:?}, expected {text:?}"));
            }
        }
        failures
    })
    .into_iter()
    .flatten()
    .collect();
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Every program under `examples/`, `corpus/`, `tests/fixtures/` and `benches/`
/// that the bootstrap builds must also build with the selfhost compiler and
/// behave the same (exit code and stdout). Programs that print timings are
/// excluded; programs the bootstrap rejects are skipped.
#[test]
fn selfhost_matches_bootstrap_on_every_repo_program() {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect(&p, out);
            } else if p.extension().is_some_and(|x| x == "sal") {
                out.push(p);
            }
        }
    }
    let stage1 = compile_selfhost(false);
    let mut files = Vec::new();
    for d in [
        "examples",
        "corpus",
        "tests/fixtures",
        "tests/sal",
        "benches",
        "std",
        "packages",
    ] {
        collect(&root().join(d), &mut files);
    }
    files.sort();
    let dir = std::env::temp_dir().join(format!("sal-repopar-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Per program: whether both binaries ran and were compared, and the failure if any.
    let results: Vec<(bool, Option<String>)> = par_map(&files, |src| {
        let rel = src.strip_prefix(root()).unwrap().display().to_string();
        let stem = rel.replace(['/', '.'], "_");
        if stem.contains("tiny_prefill")
            || stem.contains("tiny_decode")
            || rel.contains("/support/")
        {
            return (false, None);
        }
        let boot_bin = dir.join(format!("{stem}.boot"));
        let self_bin = dir.join(format!("{stem}.self"));
        let b = Command::new(env!("CARGO_BIN_EXE_sal"))
            .arg("build")
            .arg(src)
            .arg("-o")
            .arg(&boot_bin)
            .current_dir(root())
            .output()
            .expect("bootstrap build");
        if !b.status.success() {
            return (false, None);
        }
        let s = {
            let mut cmd = Command::new(&stage1);
            cmd.arg(src);
            cmd.arg("-o");
            cmd.arg(&self_bin);
            cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("repopar"));
            cmd.current_dir(root());
            stage1_output(cmd)
        };
        if !s.status.success() {
            let _ = std::fs::remove_file(&boot_bin);
            return (false, Some(format!(
                "{rel}: selfhost build failed: {}",
                String::from_utf8_lossy(&s.stderr)
                    .lines()
                    .next()
                    .unwrap_or("")
            )));
        }
        let run = |bin: &Path| {
            Command::new("timeout")
                .args(["10"])
                .arg(bin)
                .stdin(std::process::Stdio::null())
                .output()
                .expect("run")
        };
        let rb = run(&boot_bin);
        let rs = run(&self_bin);
        let _ = std::fs::remove_file(&boot_bin);
        let _ = std::fs::remove_file(&self_bin);
        if rb.status.code() != rs.status.code() || rb.stdout != rs.stdout {
            return (true, Some(format!(
                "{rel}: boot={:?} self={:?}",
                rb.status.code(),
                rs.status.code()
            )));
        }
        (true, None)
    });
    let compared = results.iter().filter(|(c, _)| *c).count();
    let failures: Vec<String> = results.into_iter().filter_map(|(_, f)| f).collect();
    assert!(compared >= 40, "only {compared} programs compared");
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// The `W_DEPRECATED` warning lines of a compilation, location included (`path:line:column`).
fn deprecation_messages(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter(|l| l.starts_with("warning[W_DEPRECATED]: "))
        .map(|l| l.to_string())
        .collect()
}

#[test]
fn selfhost_deprecation_warnings_match_bootstrap() {
    let stage1 = compile_selfhost(false);
    let dir = std::env::temp_dir().join(format!("sal-depwarn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.sal"),
        "@deprecated(\"use two\")\nfn one() -> Int\n    1\n\nfn two() -> Int\n    2\n\n@deprecated(\"use Pt2\")\nstruct Pt\n    x: Int\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.sal"),
        "import \"lib.sal\" as l\n\nfn use_pt(p: l.Pt) -> Int\n    p.x\n\nfn main() -> Int\n    l.one() + l.two()\n",
    )
    .unwrap();
    let file = dir.join("main.sal");
    let boot = Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(["check"])
        .arg(&file)
        .current_dir(root())
        .output()
        .expect("run sal check");
    let self_out = {
        let mut cmd = Command::new(&stage1);
        cmd.arg(&file);
        cmd.arg("-o");
        cmd.arg(dir.join("out.bin"));
        cmd.env("SAL_SELFHOST_CACHE", dir.join("cache"));
        cmd.env("SAL_PROJECT_ROOT", root());
        cmd.current_dir(root());
        stage1_output(cmd)
    };
    let want = deprecation_messages(&String::from_utf8_lossy(&boot.stderr));
    let got = deprecation_messages(&String::from_utf8_lossy(&self_out.stderr));
    assert!(
        !want.is_empty(),
        "bootstrap printed no W_DEPRECATED warning"
    );
    assert_eq!(
        got, want,
        "selfhost warnings differ from the bootstrap's (location included)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn selfhost_mapping_index_contextual_lowering_runtime() {
    let stage1 = compile_selfhost(false);
    // A borrowed index read binds a `&String` from an owned local and from an owned field
    // of one. Through a shared parameter it is still `E_BORROW` in both compilers.
    let source = r#"
struct Store
    entries: Dict[Int, String]

fn main() -> Int ! alloc, panic
    d = Dict.new[Int, String]()
    d.put(1, "one")
    e = Dict.new[Int, String]()
    e.put(1, "three")
    s = Store(e)
    a = d[1]
    b = s.entries[1]
    a.len() * 10 + b.len() + 7
"#;
    let path = write_temp_sal(source);
    let bin = path.with_extension("bin");
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-index-contextual")).current_dir(root());
    let out = stage1_output(cmd);
    assert!(out.status.success(),
        "contextual mapping index failed: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42),
        "contextual mapping index returned the wrong value");
    let _ = fs::remove_file(bin);
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_literals_lower_before_emission() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc\n    let d: Dict[String, Int] = {}\n    0\n",
        "fn main() -> Int ! alloc\n    port = 42\n    d = {port, \"host\": 1, [\"other\"]: 2, port: 3}\n    0\n",
        "fn main() -> Int ! alloc\n    d = {\n        :port: 42,\n        :host: 1,\n    }\n    0\n",
        "fn main() -> Int ! alloc\n    d = {outer: {inner: 42}}\n    0\n",
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-literal-gate")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(out.status.success(),
            "literal lowering failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("$mapping_literal"));
        let _ = fs::remove_file(path);
    }
    let path = write_temp_sal("fn main() -> Int ! alloc\n    d = {[\"x\"]}\n    0\n");
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-literal-invalid")).current_dir(root());
    let out = stage1_output(cmd);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected : after mapping key"));
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_literal_validates_entries_before_lowering() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = {}\n    0\n", "empty mapping literal requires a contextual type"),
        ("fn main() -> Int ! alloc\n    d = {x: 1, y: true}\n    0\n", "mapping literal value type mismatch"),
        ("fn main() -> Int ! alloc\n    d = {x: 1, [2]: 2}\n    0\n", "mapping literal key type mismatch"),
        ("fn main() -> Int ! alloc\n    d = {[true]: 1}\n    0\n", "Dict literal requires Int, String or Symbol keys"),
        ("fn main() -> Int ! alloc\n    let d: Dict[String, Int] = {port: true}\n    0\n", "mapping literal value type mismatch"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-literal-types")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

// The selfhost states each comprehension diagnostic as the bootstrap does (src/infer.rs,
// src/parser.rs, src/comprehensions.rs).
#[test]
fn selfhost_mapping_comprehension_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = {x: 1 for x in 0..3}\n    0\n", "not the loop variable: write `[x]`"),
        ("fn main() -> Int ! alloc\n    d = {[x]: true for x in 0..3}\n    let e: Dict[String, Int] = {[x]: x for x in 0..3}\n    0\n", "dictionary comprehension key type mismatch"),
        ("fn main() -> Int ! alloc, panic\n    src = {a: \"x\"}\n    d = {[k]: v for k, v in src.items()}\n    0\n", "a dictionary comprehension value must be owned"),
        ("fn main() -> Int ! alloc\n    d = {[true]: 1 for x in 0..3}\n    0\n", "Dict comprehension requires Int, String or Symbol keys"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-comprehension")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_literal_return_and_argument_boundary() {
    let stage1 = compile_selfhost(false);
    let path = write_temp_sal("fn make() -> Dict[String, Int] ! alloc\n    {port: 42}\nfn main() -> Int ! alloc\n    d = make()\n    d.len()\n");
    let ir = run_emit_ir(&stage1, &path);
    assert!(!ir.contains("$mapping_literal"));
    let _ = fs::remove_file(path);
    // An argument literal is built before its statement (SPEC «Literales»), or where it
    // stands when a call with an effect comes before it in the statement.
    let path = write_temp_sal("fn size(d: Dict[String, Int]) -> Int\n    d.len()\nfn main() -> Int ! alloc\n    size({port: 42})\n");
    let ir = run_emit_ir(&stage1, &path);
    assert!(!ir.contains("$mapping_literal"));
    let _ = fs::remove_file(path);
    let path = write_temp_sal("fn size(d: Dict[String, Int]) -> Int\n    d.len()\nfn one() -> Int ! io\n    1\nfn main() -> Int ! alloc, io\n    one() + size({port: 42})\n");
    let ir = run_emit_ir(&stage1, &path);
    assert!(!ir.contains("$mapping_literal"));
    assert_eq!(bootstrap_cli_ir(&path), ir);
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_index_checks_nominal_contract_before_lowering() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc, panic\n    xs = List.new[Int]()\n    xs[0]\n", "indexing requires a Mapping receiver"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d[1]\n", "mapping index key type mismatch"),
        ("fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    d[1]\n", "uses effect `panic`"),
        ("struct Fake\n    x: Int\nmethod Fake.at(&self, key: &Int) -> &Int ! panic\n    &self.x\nfn main() -> Int ! panic\n    f = Fake(42)\n    f[1]\n", "indexing requires a Mapping receiver"),
        ("protocol Mapping[K, V]\n    method at(&self, key: &K) -> V ! panic\nstruct Fake impl Mapping[Int, Int]\n    x: Int\nmethod Fake.at(&self, key: &Int) -> Int ! panic\n    self.x\nfn main() -> Int ! panic\n    f = Fake(42)\n    f[1]\n", "mapping operation does not match the indexing contract"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-index-contract")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_nominal_scalar_index_lowers_to_checked_at_call() {
    let stage1 = compile_selfhost(false);
    let path = write_temp_sal("protocol Mapping[K, V]\n    method at(&self, key: &K) -> &V ! panic\nstruct Slot impl Mapping[Int, Int]\n    value: Int\nmethod Slot.at(&self, key: &Int) -> &Int ! panic\n    &self.value\nfn main() -> Int ! panic\n    s = Slot(42)\n    s[1]\n");
    let ir = run_emit_ir(&stage1, &path);
    assert!(ir.contains("Slot__at"));
    assert!(!ir.contains("$mapping_index"));
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_nominal_index_write_requires_mutable_mapping() {
    let stage1 = compile_selfhost(false);
    let path = write_temp_sal("protocol Mapping[K, V]\n    method at(&self, key: &K) -> &V ! panic\nstruct Slot impl Mapping[Int, Int]\n    value: Int\nmethod Slot.at(&self, key: &Int) -> &Int ! panic\n    &self.value\nfn main() -> Int ! panic\n    s = Slot(1)\n    s[1] = 42\n    0\n");
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-index-write-gate")).current_dir(root());
    let out = stage1_output(cmd);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("mapping index assignment requires MutableMapping"));
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_dict_scalar_index_runtime() {
    let stage1 = compile_selfhost(false);
    for (source, want) in [
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d.put(7, 42)\n    d[7]\n", Some(42)),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    d[\"port\"]\n", Some(42)),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d[7]\n", None),
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let ir = run_emit_ir(&stage1, &path);
        assert!(ir.contains("sal_dict_borrow_raw"));
        assert!(!ir.contains("$mapping_index"));
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("dict-scalar-index")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        let out = Command::new(&bin).output().unwrap();
        if let Some(code) = want {
            assert_eq!(out.status.code(), Some(code));
        } else {
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("missing key"));
        }
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_scalar_writes_lower_to_put() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d[1] = 2\n    d[1] = 42\n    d[1]\n",
        include_str!("lang/mapping/index_custom_mutable_map.sal"),
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-scalar-write")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_write_rejects_shared_receiver_and_wrong_value() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn set(d: &Dict[Int, Int]) -> Unit ! alloc\n    d[1] = 42\n", "cannot mutate a shared mapping"),
        ("fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    d[1] = true\n    0\n", "mapping index value type mismatch"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-write-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "{}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

/// Writing to a `Dict` that already exists (`d[k] = v`, `d.k = v`, `d.put`) grows it without
/// `alloc`, like `push` (SPEC «Escritura»); as the bootstrap, the selfhost builds these.
#[test]
fn selfhost_mapping_write_into_existing_dict_needs_no_alloc() {
    let stage1 = compile_selfhost(false);
    let path = write_temp_sal("fn set(d: &mut Dict[Int, Int]) -> Unit\n    d[1] = 40\nfn name(d: &mut Dict[String, Int]) -> Unit\n    d.port = 2\nfn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    set(&mut d)\n    e = Dict.new[String, Int]()\n    name(&mut e)\n    d[1] + e.port\n");
    let bin = path.with_extension("bin");
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-write-no-alloc")).current_dir(root());
    let build = stage1_output(cmd);
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
    let _ = fs::remove_file(bin);
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_membership_and_delete_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn has(d: &Dict[String, Int]) -> Bool\n    1 in d\n", "mapping membership key type mismatch"),
        ("fn has(d: &List[Int]) -> Bool\n    1 in d\n", "membership requires a Mapping receiver"),
        ("fn erase(d: &Dict[Int, Int]) -> Bool\n    delete d[1]\n", "cannot mutate a shared mapping"),
        ("fn erase(d: &mut Dict[String, Int]) -> Bool\n    delete d[1]\n", "mapping delete key type mismatch"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-operators-gate")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
    let path = write_temp_sal("fn delete(x: Int) -> Int\n    x\nfn main() -> Int\n    delete(42)\n");
    let ir = run_emit_ir(&stage1, &path);
    assert!(!ir.contains("$mapping_delete"));
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_membership_and_delete_runtime() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    d.put(1, 42)\n    if 1 not in d || 2 in d\n        return 1\n    if !delete d[1]\n        return 2\n    if 1 in d || delete d[1]\n        return 3\n    42\n",
        include_str!("lang/mapping/membership_custom_frozen_map.sal"),
        include_str!("lang/mapping/delete_custom_mutable_map.sal"),
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let ir = run_emit_ir(&stage1, &path);
        for marker in ["$mapping_in", "$mapping_not_in", "$mapping_delete"] {
            assert!(!ir.contains(marker));
        }
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-operators-runtime")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_compound_assignment_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    d[1] += 2\n    0\n", "E_EFFECT: dictionary lookup requires panic"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d[\"x\"] += 2\n    0\n", "mapping compound assignment key type mismatch"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d[1] += true\n    0\n", "compound assignment requires matching numeric scalar values"),
        ("fn main() -> Int\n    n = 1\n    n += 2\n    n\n", "compound assignment currently requires a mapping entry"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-compound-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_compound_scalar_slot_runtime() {
    let stage1 = compile_selfhost(false);
    for (source, want) in [
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d.put(1, 40)\n    d[1] += 4\n    d[1] -= 2\n    d[1] *= 3\n    d[1] /= 2\n    d[1] %= 43\n    d[1] + 22\n", Some(42)),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d[1] += 2\n    0\n", None),
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let ir = run_emit_ir(&stage1, &path);
        assert!(ir.contains("sal_dict_borrow_slot"));
        assert!(!ir.contains("$mapping_add_assign"));
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-compound-slot")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        let out = Command::new(&bin).output().unwrap();
        if let Some(code) = want {
            assert_eq!(out.status.code(), Some(code));
        } else {
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("missing key"));
        }
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_mutation_runtime() {
    let stage1 = compile_selfhost(false);
    let source = "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 40)\n    d.port += 2\n    if d[\"port\"] != 42\n        return 1\n    if !delete d.port\n        return 2\n    if \"port\" in d || delete d.port\n        return 3\n    42\n";
    let path = write_temp_sal(source);
    let bin = path.with_extension("bin");
    let ir = run_emit_ir(&stage1, &path);
    assert!(ir.contains("sal_dict_borrow_slot"));
    assert!(!ir.contains("$mapping_add_assign"));
    assert!(!ir.contains("$mapping_delete"));
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-mutation")).current_dir(root());
    let build = stage1_output(cmd);
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
    let _ = fs::remove_file(bin);
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_dot_mutation_respects_key_type_and_fields() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    delete d.port\n    0\n", "mapping dot mutation requires String keys"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Symbol, Int]()\n    d.port += 2\n    0\n", "mapping dot mutation requires String keys"),
        ("struct Slot\n    port: Int\nfn main() -> Int\n    s = Slot(1)\n    delete s.port\n    0\n", "mapping dot mutation cannot target a structural field"),
        ("struct Slot\n    port: Int\nfn main() -> Int ! panic\n    s = Slot(1)\n    s.port += 2\n    0\n", "mapping dot mutation cannot target a structural field"),
        ("fn erase(d: &Dict[String, Int]) -> Bool\n    delete d.port\n", "cannot mutate a shared mapping"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_assignment_and_struct_field_assignment() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.port = 1\n    d.port = 42\n    d[\"port\"]\n",
        // No explicit mapping syntax marker: the candidate scan must find
        // the assignment independently of literals, indexing and delete.
        "fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    d.port = 1\n    d.port = 42\n    if d.len() != 1\n        return 1\n    42\n",
        "struct Slot\n    port: Int\nfn main() -> Int\n    s = Slot(1)\n    s.port = 42\n    s.port\n",
        // Both receiver kinds in the same function.
        "struct Slot\n    port: Int\nfn main() -> Int ! alloc, panic\n    s = Slot(1)\n    d = Dict.new[String, Int]()\n    s.port = 20\n    d.port = 22\n    s.port + d[\"port\"]\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-write")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_assignment_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[Int, Int]()\n    d.port = 42\n    0\n", "mapping dot mutation requires String keys"),
        ("fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    d.port = true\n    0\n", "mapping index value type mismatch"),
        ("fn set(d: &Dict[String, Int]) -> Unit ! alloc\n    d.port = 42\n", "cannot mutate a shared mapping"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-write-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_direct_dot_read_runtime() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.port = 42\n    v = d.port\n    v\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    return d.port\n",
        "struct Slot\n    port: Int\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 40)\n    v = d.port\n    if v == 40\n        let d = Slot(2)\n        n = d.port\n        return v + n\n    0\n",
        "struct Slot\n    port: Int\nfn main() -> Int\n    s = Slot(42)\n    return s.port\n",
        "fn read(d: &Dict[String, Int]) -> Int ! panic\n    return d.port\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    read(&d)\n",
        // A borrowed value used directly, as a method receiver, is a temporary loan of `d`
        // (SPEC «Lectura»; tests/lang/mapping/read_direct_use.sal).
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    d.put(\"port\", \"hello\")\n    v = d.port.len()\n    v + 37\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-read")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_direct_dot_read_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    return d.port\n", "mapping dot read requires String keys"),
        ("fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    v = d.port\n    v\n", "uses effect `panic`"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-read-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_tail_runtime() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    d.port\n",
        "fn read(d: &Dict[String, Int]) -> Int ! panic\n    d.port\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    read(&d)\n",
        "struct Slot\n    port: Int\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    if true\n        d.port\n    else\n        let d = Slot(7)\n        d.port\n",
        "struct Slot\n    port: Int\nfn main() -> Int\n    s = Slot(42)\n    s.port\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    a = if true\n        d.port\n    else\n        0\n    b = d.port\n    a + b - 42\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-tail")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_tail_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    d.port\n", "uses effect `panic`"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    d.port\n", "mapping dot read requires String keys"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    if true\n        d.port\n    else\n        0\n", "E_TYPE: expected &String, found Int"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-tail-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_binary_reads() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 41)\n    d.port + 1\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 10)\n    d.put(\"b\", 11)\n    x = (d.a + d.b) * 2\n    x\n",
        "struct Slot\n    port: Int\nfn main() -> Int ! alloc, panic\n    s = Slot(20)\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 22)\n    return s.port + d.port\n",
        "fn main() -> Int ! alloc, panic\n    a = Dict.new[String, Int]()\n    b = Dict.new[String, Int]()\n    a.put(\"port\", 20)\n    b.put(\"port\", 22)\n    return a.port + b.port\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    ok = true || d.missing == 0\n    if ok\n        return d.port + 0\n    1\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-binary")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_binary_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    1 + d.port\n", "uses effect `panic`"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    1 + d.port\n", "mapping dot read requires String keys"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    d.port + 1\n", "E_TYPE: expected Int, found String"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-binary-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_call_arguments() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn add(a: Int, b: Int) -> Int\n    a + b\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 20)\n    d.put(\"b\", 22)\n    add(d.a, d.b)\n",
        "fn add(a: Int, b: Int) -> Int\n    a + b\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 10)\n    d.put(\"b\", 11)\n    add(d.a + d.b, add(d.a, d.b))\n",
        "struct Slot\n    value: Int\nfn add(a: Int, b: Int) -> Int\n    a + b\nfn main() -> Int ! alloc, panic\n    s = Slot(20)\n    d = Dict.new[String, Int]()\n    d.put(\"value\", 22)\n    add(s.value, d.value)\n",
        "fn choose(ok: Bool, value: Int) -> Int\n    if ok\n        value\n    else\n        0\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"value\", 42)\n    choose(true || d.missing == 0, d.value)\n",
        "fn identity(x: Int) -> Int\n    x\nfn main() -> Int\n    s = Slot(42)\n    identity(s.value)\nstruct Slot\n    value: Int\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-args")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_call_argument_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn identity(x: Int) -> Int\n    x\nfn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    identity(d.port)\n", "uses effect `panic`"),
        ("fn identity(x: Int) -> Int\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    identity(d.port)\n", "mapping dot read requires String keys"),
        ("fn identity(x: Int) -> Int\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    identity(d.port)\n", "E_TYPE: argument type mismatch calling `identity`: expected Int, found &String"),
        ("fn identity(x: String) -> String\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    identity(d.port)\n    0\n", "argument type mismatch"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-args-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_conditions() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    if d.port == 42\n        return 42\n    1\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    if false\n        1\n    elsif d.port == 42\n        42\n    else\n        2\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"n\", 0)\n    while d.n < 42\n        d.n += 1\n    d.n\n",
        "fn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    if true || d.missing == 0\n        return 42\n    1\n",
        "struct Slot\n    value: Int\nfn main() -> Int\n    s = Slot(42)\n    if s.value == 42\n        42\n    else\n        1\n",
        "struct Slot\n    value: Int\nfn main() -> Int ! alloc, panic\n    s = Slot(20)\n    d = Dict.new[String, Int]()\n    d.put(\"value\", 22)\n    if s.value + d.value == 42\n        42\n    else\n        1\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-condition")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new("timeout").arg("5").arg(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_condition_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    if d.port == 42\n        return 42\n    1\n", "uses effect `panic`"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    while d.port < 42\n        return 42\n    1\n", "mapping dot read requires String keys"),
        ("fn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    if d.port == 42\n        return 42\n    1\n", "E_TYPE: condition must be Bool or Int, found String"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-condition-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_generic_call_arguments() {
    let stage1 = compile_selfhost(false);
    for source in [
        "fn id[T](x: T) -> T\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 42)\n    id(d.port)\n",
        "fn first[A, B](a: A, b: B) -> A\n    a\nfn second[A, B](a: A, b: B) -> B\n    b\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 20)\n    d.put(\"b\", 22)\n    first(d.a, true) + second(false, d.b)\n",
        "fn id[T](x: T) -> T\n    x\nfn twice[T](x: T) -> T\n    id(id(x))\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"n\", 21)\n    twice(d.n * 2)\n",
        "fn id[T](x: T) -> T\n    x\nstruct Slot\n    value: Int\nfn main() -> Int ! alloc, panic\n    s = Slot(20)\n    d = Dict.new[String, Int]()\n    d.put(\"value\", 22)\n    id(s.value) + id(d.value)\n",
        "fn id[T](x: T) -> T\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"value\", 42)\n    a = id(d.value)\n    b = id(true)\n    if b\n        a\n    else\n        0\n",
        // A non-scalar read as a generic argument: `T` is `&String`, a loan of `d`.
        "fn id[T](x: T) -> T\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, String]()\n    d.put(\"port\", \"hello\")\n    v = id(d.port)\n    v.len() + 37\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-generic")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_mapping_dot_generic_call_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn id[T](x: T) -> T\n    x\nfn main() -> Int ! alloc\n    d = Dict.new[String, Int]()\n    id(d.port)\n", "uses effect `panic`"),
        ("fn id[T](x: T) -> T\n    x\nfn main() -> Int ! alloc, panic\n    d = Dict.new[Int, Int]()\n    id(d.port)\n", "mapping dot read requires String keys"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-generic-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_generic_struct_methods() {
    let stage1 = compile_selfhost(false);
    for source in [
        "struct Box[T]\n    value: T\nmethod Box.get(&self) -> T\n    self.value\nfn main() -> Int\n    Box(42).get()\n",
        "struct Box[T]\n    value: T\nmethod Box.get(&self) -> T\n    self.value\nmethod Box.set(&mut self, value: T) -> Unit\n    self.value = value\nfn main() -> Int\n    b = Box(1)\n    b.set(42)\n    b.get()\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-struct-method")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_generic_protocol_bounds_static_dispatch() {
    let stage1 = compile_selfhost(false);
    for source in [
        "protocol Comparable\n    method compare(&self, other: Self) -> Int\nstruct Number impl Comparable\n    n: Int\nmethod Number.compare(&self, other: Number) -> Int\n    self.n - other.n\nfn maximum[T: Comparable](a: T, b: T) -> T\n    if a.compare(b) >= 0\n        a\n    else\n        b\nfn main() -> Int\n    maximum(Number(42), Number(1)).n\n",
        "protocol Comparable\n    method compare(&self, other: Self) -> Int\nstruct Number impl Comparable\n    n: Int\nmethod Number.compare(&self, other: Number) -> Int\n    self.n - other.n\nfn choose[T: Comparable](a: T, b: T) -> T\n    if a.compare(b) >= 0\n        a\n    else\n        b\nfn forward[K: Comparable](a: K, b: K) -> K\n    choose(a, b)\nfn main() -> Int\n    forward(Number(42), Number(1)).n\n",
        "protocol Comparable\n    method compare(&self, other: Self) -> Int\n    method value(&self) -> Int\nstruct Number impl Comparable\n    n: Int\nmethod Number.compare(&self, other: Number) -> Int\n    self.n - other.n\nmethod Number.value(&self) -> Int\n    self.n\nstruct Holder[T: Comparable]\n    item: T\nfn read[T: Comparable](holder: Holder[T]) -> Int\n    holder.item.value()\nfn main() -> Int\n    holder = Holder(Number(42))\n    read(holder)\n",
        "protocol Value\n    method value(&self) -> Int\nstruct Number impl Value\n    n: Int\nmethod Number.value(&self) -> Int\n    self.n\nfn read(x: Value) -> Int\n    x.value()\nfn main() -> Int\n    read(Number(42))\n",
        "protocol Value\n    method value(&self) -> Int\nstruct Number impl Value\n    n: Int\nmethod Number.value(&self) -> Int\n    self.n\nfn read(x: &Value) -> Int\n    x.value()\nfn main() -> Int\n    n = Number(42)\n    read(&n)\n",
        "protocol Consume\n    method consume(self) -> Int\nstruct Number impl Consume\n    n: Int\nmethod Number.consume(self) -> Int\n    self.n\nfn consume(x: Consume) -> Int\n    x.consume()\nfn main() -> Int\n    consume(Number(42))\n",
        "protocol Mutate\n    method mutate(&mut self) -> Int\nstruct Number impl Mutate\n    n: Int\nmethod Number.mutate(&mut self) -> Int\n    self.n\nfn update(x: &mut Mutate) -> Int\n    x.mutate()\nfn main() -> Int\n    n = Number(42)\n    update(&mut n)\n",
        "protocol Value\n    method value(&self) -> Int\nstruct Left impl Value\n    n: Int\nstruct Right impl Value\n    n: Int\nmethod Left.value(&self) -> Int\n    self.n\nmethod Right.value(&self) -> Int\n    self.n\nfn sum(a: &Value, b: &Value) -> Int\n    a.value() + b.value()\nfn main() -> Int\n    left = Left(20)\n    right = Right(22)\n    sum(&left, &right)\n",
        "protocol Getter[T]\n    method get(&self) -> T\nstruct Number impl Getter[Int]\n    n: Int\nmethod Number.get(&self) -> Int\n    self.n\nfn read(x: Getter[Int]) -> Int\n    x.get()\nfn main() -> Int\n    read(Number(42))\n",
        "protocol Comparable\n    method compare(&self, other: Self) -> Int\nstruct Number impl Comparable\n    n: Int\nmethod Number.compare(&self, other: Number) -> Int\n    self.n - other.n\nfn identity[T: Comparable](x: T) -> T\n    x\nfn main() -> Int\n    identity[Number](Number(42)).n\n",
        "protocol Value\n    method value(&self) -> Int\nstruct Number impl Value\n    n: Int\nmethod Number.value(&self) -> Int\n    self.n\nfn read_any(x: any[Value]) -> Int\n    x.value()\nfn main() -> Int ! alloc\n    read_any(Number(42))\n",
        "protocol Value\n    method value(&self) -> Int ! io\nstruct Reader impl Value\n    n: Int\nmethod Reader.value(&self) -> Int ! io\n    self.n\nfn read(x: Value) -> Int ! io\n    x.value()\nfn main() -> Int ! io\n    read(Reader(42))\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-bounds-positive")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_generic_protocol_bounds_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("protocol Comparable\n    method compare(&self, other: Self) -> Int\nstruct Plain\n    n: Int\nfn needs[T: Comparable](x: T) -> Int\n    x.compare(x)\nfn main() -> Int\n    needs(Plain(42))\n", "does not implement protocol"),
        ("protocol HasValue\n    method value(&self) -> Int\nstruct Number impl HasValue\n    n: Int\nmethod Number.value(&self) -> Int\n    self.n\nfn bad[T: HasValue](x: T) -> Int\n    x.missing()\nfn main() -> Int\n    bad(Number(1))\n", "has no bound providing method"),
        ("protocol Comparable\n    method compare(&self, other: Self) -> Int\nfn inner[T: Comparable](x: T) -> Int\n    x.compare(x)\nfn outer[K](x: K) -> Int\n    inner(x)\nfn main() -> Int\n    0\n", "does not implement protocol"),
        ("fn bad[T: Missing](x: T) -> Int\n    0\nfn main() -> Int\n    0\n", "unknown protocol"),
        ("protocol Getter[T]\n    method get(&self) -> T\nfn bad[K: Getter](x: K) -> Int\n    0\nfn main() -> Int\n    0\n", "expects 1 type argument"),
        ("protocol Value\n    method value(&self) -> Int\nextern fn foreign(x: Value) -> Int\nfn main() -> Int\n    0\n", "extern functions cannot use static protocol parameters"),
        ("protocol A\n    method value(&self) -> Int\nprotocol B\n    method value(&self) -> Int\nstruct Number impl A, B\n    n: Int\nmethod Number.value(&self) -> Int\n    self.n\nfn read[T: A + B](x: T) -> Int\n    x.value()\nfn main() -> Int\n    read(Number(42))\n", "ambiguous constrained method"),
        ("protocol Comparable\n    method compare(&self, other: Self) -> Int\nstruct Holder[T: Comparable]\n    item: T\nstruct Plain\n    n: Int\nfn main() -> Int\n    holder = Holder(Plain(42))\n    holder.item.n\n", "does not implement protocol"),
        ("protocol Consume\n    method consume(self) -> Int\nstruct Number impl Consume\n    n: Int\nmethod Number.consume(&self) -> Int\n    self.n\nfn bad[T: Consume](x: T) -> Int\n    x.consume()\nfn main() -> Int\n    bad(Number(42))\n", "self type mismatch"),
        ("protocol Mutate\n    method mutate(&mut self) -> Int\nstruct Number impl Mutate\n    n: Int\nmethod Number.mutate(&self) -> Int\n    self.n\nfn bad[T: Mutate](x: T) -> Int\n    x.mutate()\nfn main() -> Int\n    bad(Number(42))\n", "self type mismatch"),
        ("protocol Value\n    method value(&self) -> Int ! io\nstruct Reader impl Value\n    n: Int\nmethod Reader.value(&self) -> Int ! io\n    self.n\nfn read(x: Value) -> Int\n    x.value()\nfn main() -> Int ! io\n    read(Reader(42))\n", "E_EFFECT"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-bounds-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}

#[test]
fn selfhost_generic_protocol_bound_parser_diagnostics() {
    let stage1 = compile_selfhost(false);
    for (source, diagnostic) in [
        ("fn f[T: Ord, T](x: T) -> Int\n    0\nfn main() -> Int\n    0\n", "duplicate generic parameter"),
        ("fn f[T: Ord + Ord](x: T) -> Int\n    0\nfn main() -> Int\n    0\n", "duplicate protocol bound"),
        ("fn f['a: Ord](x: Int) -> Int\n    0\nfn main() -> Int\n    0\n", "protocol bounds cannot constrain lifetimes"),
        ("fn f[T: ](x: T) -> Int\n    0\nfn main() -> Int\n    0\n", "expected protocol bound"),
        ("fn f[T: Ord + ](x: T) -> Int\n    0\nfn main() -> Int\n    0\n", "expected protocol bound"),
    ] {
        let path = write_temp_sal(source);
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-bounds-parser-negative")).current_dir(root());
        let out = stage1_output(cmd);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic), "expected {diagnostic}: {}", String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_mapping_dot_method_arguments() {
    let stage1 = compile_selfhost(false);
    for source in [
        "struct Worker\n    base: Int\nmethod Worker.add(&self, value: Int) -> Int\n    self.base + value\nfn main() -> Int ! alloc, panic\n    w = Worker(20)\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 22)\n    w.add(d.port)\n",
        "struct Worker\n    base: Int\nmethod Worker.add(&self, value: Int) -> Int\n    self.base + value\nfn main() -> Int ! alloc, panic\n    d = Dict.new[String, Int]()\n    d.put(\"port\", 22)\n    Worker(20).add(d.port)\n",
        "struct Worker\n    base: Int\nmethod Worker.add(&self, value: Int) -> Int\n    self.base + value\nfn main() -> Int ! alloc, panic\n    w = Worker(20)\n    d = Dict.new[String, Int]()\n    d.put(\"a\", 10)\n    d.put(\"b\", 12)\n    w.add(d.a + d.b)\n",
        "struct Slot\n    value: Int\nstruct Worker\n    base: Int\nmethod Worker.add(&self, value: Int) -> Int\n    self.base + value\nfn main() -> Int ! alloc, panic\n    w = Worker(20)\n    s = Slot(22)\n    w.add(s.value)\n",
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-dot-method-args")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }
}


#[test]
fn selfhost_generic_mapping_builder_dispatch_and_ownership() {
    let stage1 = compile_selfhost(false);
    let source = "protocol MappingBuilder[K, V]\n    static build_empty() -> Self ! alloc\n    method build_insert(self, key: K, value: V) -> Self ! alloc\nstruct Box[K, V] impl MappingBuilder[K, V]\n    key: K\n    value: V\nstatic Box.build_empty() -> Box[K, V] ! alloc\n    Box(0, 0)\nmethod Box.build_insert(self, key: K, value: V) -> Box[K, V] ! alloc\n    self.key = key\n    self.value = value\n    self\nfn add[T: MappingBuilder[Int, Int]](m: T, key: Int, value: Int) -> T ! alloc\n    m.build_insert(key, value)\nfn main() -> Int ! alloc\n    b = Box.build_empty[Int, Int]()\n    built = add(b, 42, 42)\n    built.value\n";
    let path = write_temp_sal(source);
    let bin = path.with_extension("bin");
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-builder-dispatch")).current_dir(root());
    let build = stage1_output(cmd);
    assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
    assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
    let _ = fs::remove_file(bin);
    let _ = fs::remove_file(path);

    let moved = "protocol MappingBuilder[K, V]\n    method build_insert(self, key: K, value: V) -> Self ! alloc\nstruct Box impl MappingBuilder[Int, Int]\n    value: Int\n    label: String\nmethod Box.build_insert(self, key: Int, value: Int) -> Box ! alloc\n    self.value = value\n    self\nfn add[T: MappingBuilder[Int, Int]](m: T, key: Int, value: Int) -> T ! alloc\n    m.build_insert(key, value)\nfn main() -> Int ! alloc\n    b = Box(1, d\"one\")\n    next = add(b, 42, 42)\n    b.value\n";
    let path = write_temp_sal(moved);
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("generic-builder-move")).current_dir(root());
    let out = stage1_output(cmd);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The selfhost spells E_MOVED as "use of moved value" (see use_after_move_matches_bootstrap_check).
    assert!(!out.status.success() && stderr.contains("use of moved value `b"), "{stderr}");
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_mapping_nested_operations_and_ownership() {
    let stage1 = compile_selfhost(false);
    for source in [
        include_str!("lang/mapping/dict_nested_scalar_operations.sal"),
        include_str!("lang/mapping/dict_nested_owned_replacement.sal"),
        include_str!("lang/mapping/dict_nested_owned_list_replacement.sal"),
    ] {
        let path = write_temp_sal(source);
        let bin = path.with_extension("bin");
        let mut cmd = Command::new(&stage1);
        cmd.arg(&path).arg("-o").arg(&bin).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-nested-runtime")).current_dir(root());
        let build = stage1_output(cmd);
        assert!(build.status.success(), "{}", String::from_utf8_lossy(&build.stderr));
        assert_eq!(Command::new(&bin).status().unwrap().code(), Some(42));
        let _ = fs::remove_file(bin);
        let _ = fs::remove_file(path);
    }

    let path = write_temp_sal(include_str!("lang/mapping/err_dict_nested_write_during_loan.sal"));
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).env("SAL_SELFHOST_CACHE", unique_cache_dir("mapping-nested-loan")).current_dir(root());
    let out = stage1_output(cmd);
    assert!(!out.status.success(), "a live shared root loan must reject nested mutation");
    assert!(String::from_utf8_lossy(&out.stderr).contains("E_BORROW"), "{}", String::from_utf8_lossy(&out.stderr));
    let _ = fs::remove_file(path);
}

#[test]
fn selfhost_cross_module_http_response_any_dispatch() {
    let stage1 = compile_selfhost(false);
    // Keep the fixture in its own directory so the relative import really
    // compiles a separate implementation module.
    let path = root().join("tests/lang/modules/http_response_any_import.sal");
    let bin = std::env::temp_dir().join(format!(
        "sal-http-response-any-{}", std::process::id()
    ));
    let mut cmd = Command::new(&stage1);
    cmd.arg(&path).arg("-o").arg(&bin)
        .env("SAL_SELFHOST_CACHE", unique_cache_dir("http-response-any-import"))
        .current_dir(root());
    let build = stage1_output(cmd);
    assert!(build.status.success(), "cross-module any dispatch failed: {}",
        String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&bin).output().unwrap();
    let _ = fs::remove_file(&bin);
    assert_eq!(run.status.code(), Some(42), "{}", String::from_utf8_lossy(&run.stderr));
}

/// The C the selfhost writes frees every tensor buffer it makes, once, also the ones no name owns
/// (`selfhost/emit/tensor_temps.sal`). `clang` is a wrapper that builds with ASan and links
/// `tests/support/tensor_count.c`, which prints `TNLEAK` when the counts differ.
#[test]
fn selfhost_c_frees_every_tensor() {
    use std::os::unix::fs::PermissionsExt;
    let stage1 = compile_selfhost(false);
    let dir = std::env::temp_dir().join(format!("sal-tensor-count-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    let clang = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|p| p.join("clang"))
        .find(|p| p.is_file())
        .expect("clang in PATH");
    let count = dir.join("count.o");
    let built = Command::new(&clang)
        .args(["-fsanitize=address", "-c"])
        .arg(root().join("tests/support/tensor_count.c"))
        .arg("-o")
        .arg(&count)
        .status()
        .expect("clang");
    assert!(built.success(), "tensor_count.c does not compile");
    let wrapper = dir.join("clang");
    let wraps = ["sal_place_malloc", "sal_place_free", "sal_tensor_free", "sal_tensor_clone_val"]
        .map(|f| format!("-Wl,--wrap={f}"))
        .join(" ");
    let real = clang.display();
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -c ] && exec '{real}' -fsanitize=address \"$@\"; done\nexec '{real}' -fsanitize=address \"$@\" '{}' {wraps}\n",
            count.display()
        ),
    )
    .expect("wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());

    let mut files: Vec<PathBuf> = fs::read_dir(root().join("tests/lang/tensors"))
        .expect("tests/lang/tensors")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sal"))
        .filter(|p| {
            let src = fs::read_to_string(p).expect("read");
            !src.lines()
                .take_while(|l| l.starts_with('#'))
                .any(|l| ["# error:", "# xfail:", "# selfhost-xfail:"].iter().any(|k| l.starts_with(k)))
        })
        .collect();
    files.sort();
    assert!(files.len() > 100, "only {} programs", files.len());
    let failures: Vec<String> = par_map(&files, |file| {
        let name = file.file_stem().unwrap().to_string_lossy().to_string();
        let out = dir.join(&name);
        let mut cmd = Command::new(&stage1);
        cmd.arg(file).arg("-o").arg(&out);
        cmd.env("SAL_SELFHOST_CACHE", unique_cache_dir("tensor-count"));
        cmd.env("PATH", &path);
        cmd.current_dir(root());
        let built = stage1_output(cmd);
        if !built.status.success() || !out.is_file() {
            return Some(format!("{name}: build: {}", String::from_utf8_lossy(&built.stderr)));
        }
        let run = Command::new(&out).current_dir(root()).output().expect("run");
        let err = String::from_utf8_lossy(&run.stderr);
        let bad = ["TNLEAK", "ERROR: AddressSanitizer", "ERROR: LeakSanitizer"];
        bad.iter().any(|b| err.contains(b)).then(|| format!("{name}: {err}"))
    })
    .into_iter()
    .flatten()
    .collect();
    let _ = fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{} programs:\n{}", failures.len(), failures.join("\n"));
}
