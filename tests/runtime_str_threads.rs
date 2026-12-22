use std::path::PathBuf;
use std::process::Command;

/// Builds `tests/support/<harness>.c` with the runtime under TSan and runs it; it must exit 0
/// with no data race reported.
fn run_tsan_harness(harness: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = root.join(format!("tests/support/{harness}.c"));
    let runtime = root.join("runtime/sal_runtime.c");
    let out = std::env::temp_dir().join(format!("{harness}_{}", std::process::id()));
    let build = Command::new("clang")
        .args([
            "-fsanitize=thread",
            "-g",
            "-O1",
            "-I",
            root.join("runtime").to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            src.to_str().unwrap(),
            runtime.to_str().unwrap(),
            root.join("runtime/sal_threads.c").to_str().unwrap(),
            "-pthread",
        ])
        .output()
        .expect("clang");
    assert!(build.status.success(), "{harness}: {}", String::from_utf8_lossy(&build.stderr));
    let run = Command::new(&out)
        .env("TSAN_OPTIONS", "report_thread_leaks=0 halt_on_error=1")
        .output()
        .expect("run harness");
    let _ = std::fs::remove_file(&out);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!stderr.contains("ThreadSanitizer"), "{harness}: {stderr}");
    assert_eq!(run.status.code(), Some(0), "{harness}: {stderr}");
}

#[test]
fn sal_str_threads_tsan_clean() {
    run_tsan_harness("sal_str_threads");
}

/// SPEC «Hilos»: threads, Semaphore, Mutex and Channel, and the tensor place heaps and fused
/// regions that several threads use at once.
#[test]
fn sal_sync_threads_tsan_clean() {
    run_tsan_harness("sal_sync_threads");
}

/// Builds `tests/support/<harness>.c` with the soso build of the runtime (`SAL_SOSO`) over the
/// host's `sal_os_*` layer and runs it under `sanitizer`; it must exit 0 with no report.
fn run_soso_harness(harness: &str, sanitizer: &str) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let san = format!("-fsanitize={sanitizer}");
    let soso = [
        "-DSAL_SOSO",
        "-U__linux__",
        "-DSAL_TEST_HOST",
        "-fno-builtin",
        "-Dprintf=soso_test_printf",
        "-Dfprintf=soso_test_fprintf",
    ];
    let mut objs = Vec::new();
    for (src, flags) in [
        ("runtime/sal_runtime.c".to_string(), &soso[..]),
        (format!("tests/support/{harness}.c"), &soso[..]),
        ("tests/support/soso_host_shim.c".to_string(), &[][..]),
    ] {
        let obj = dir.path().join(format!("{}.o", objs.len()));
        let out = Command::new("clang")
            .args([san.as_str(), "-g", "-O1", "-c"])
            .args(flags)
            .arg(root.join(&src))
            .arg("-o")
            .arg(&obj)
            .output()
            .expect("clang");
        assert!(out.status.success(), "{src}: {}", String::from_utf8_lossy(&out.stderr));
        objs.push(obj);
    }
    let bin = dir.path().join(harness);
    let link = Command::new("clang")
        .arg(&san)
        .args(&objs)
        .arg("-o")
        .arg(&bin)
        .arg("-pthread")
        .output()
        .expect("clang");
    assert!(link.status.success(), "{harness}: {}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(&bin)
        .env("TSAN_OPTIONS", "halt_on_error=1")
        .output()
        .expect("run harness");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{harness} ({sanitizer}): {stderr}");
    assert!(!stderr.contains("Sanitizer"), "{harness} ({sanitizer}): {stderr}");
}

/// On soso every thread has its own stack of arenas, fused regions and lexer slab, and the place
/// heaps are locked.
#[test]
fn soso_thread_arenas_tsan_clean() {
    run_soso_harness("soso_thread_arenas", "thread");
}

#[test]
fn soso_thread_arenas_asan_clean() {
    run_soso_harness("soso_thread_arenas", "address,undefined");
}

/// `Dict` keeps insertion order in the soso build of the runtime as on linux: replacement in
/// place, removal and reinsertion at the end, `clone`, `clear`, resizes and order compaction.
#[test]
fn soso_dict_order_asan_clean() {
    run_soso_harness("sal_dict_order", "address,undefined");
}

/// The thread primitives over the soso futex.
#[test]
fn soso_sync_threads_tsan_clean() {
    run_soso_harness("sal_sync_threads", "thread");
}

#[test]
fn soso_sync_threads_asan_clean() {
    run_soso_harness("sal_sync_threads", "address,undefined");
}
