//! SPEC «Enlace con Rust»: `extern fn` linked with the `[rust]` crates of `Sal.toml`.
//!
//! The project in `tests/ffi/basic` declares one crate (`rs/`, which uses `ffi/sal-ffi`).
//! `sal` builds it with cargo into `tests/ffi/basic/target/sal-rust`. The expected outputs below
//! are written from the SPEC and from what `rs/src/lib.rs` computes, not copied from a run.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn project() -> PathBuf {
    root().join("tests/ffi/basic")
}

fn unique_bin(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = root().join("target/sal-out/rust_ffi");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{tag}_{}_{n}", std::process::id()))
}

fn sal(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sal"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run sal")
}

/// Builds `file` of the fixture project with `flags` and runs it.
fn build_and_run(file: &str, flags: &[&str], tag: &str) -> Output {
    let bin = unique_bin(tag);
    let bin_s = bin.to_string_lossy().to_string();
    // `--sanitize` goes before the command; the build flags (`--release`) after it.
    let mut args: Vec<&str> = flags.iter().copied().filter(|f| *f == "--sanitize").collect();
    args.push("build");
    args.extend(flags.iter().copied().filter(|f| *f != "--sanitize"));
    args.extend([file, "-o", &bin_s]);
    let built = sal(&project(), &args);
    assert!(
        built.status.success(),
        "sal build {file} failed:\n{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );
    let run = Command::new(&bin)
        .env("ASAN_OPTIONS", "detect_leaks=1:halt_on_error=1:abort_on_error=0:exitcode=99")
        .env("UBSAN_OPTIONS", "print_stacktrace=1:halt_on_error=1")
        .current_dir(project())
        .output()
        .expect("run binary");
    let _ = std::fs::remove_file(&bin);
    run
}

const BASIC_STDOUT: &str = "\
add 42
scale 60
not true
len 4
hola, sal!
SAL!
kept 10
bytes 12 10 4
";

const MORE_STDOUT: &str = "\
sum 6
AB-X C
R
kept 14
";

fn assert_runs(out: &Output, want: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Sanitizer") && !stderr.contains("runtime error:"),
        "sanitizer report:\n{stderr}"
    );
    assert_eq!(out.status.code(), Some(0), "stderr:\n{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), want);
}

/// Scalars, `&String`, `String` both ways, a `String` Rust keeps, `&Bytes`, `&mut Bytes`, and
/// `Bytes` both ways.
#[test]
fn extern_fns_cross_the_boundary() {
    assert_runs(&build_and_run("main.sal", &[], "basic"), BASIC_STDOUT);
}

/// From a module imported with an alias; results stored in a `List`, reassigned, used as a
/// temporary; a `String` moved to Rust from inside `@arena` (copied out of the region first).
#[test]
fn extern_fns_from_a_module_and_from_arena() {
    assert_runs(&build_and_run("more.sal", &[], "more"), MORE_STDOUT);
}

/// `--release` links the crate's release build, with the runtime and modules by LTO.
#[test]
fn extern_fns_link_in_release() {
    assert_runs(&build_and_run("main.sal", &["--release"], "release"), BASIC_STDOUT);
}

fn sanitizer_available() -> bool {
    let dir = unique_bin("probe");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("probe.c");
    let bin = dir.join("probe");
    std::fs::write(&src, "int main(void){return 0;}\n").unwrap();
    let ok = Command::new("clang")
        .args(["-fsanitize=address", "-o"])
        .arg(&bin)
        .arg(&src)
        .output()
        .is_ok_and(|o| o.status.success())
        && Command::new(&bin)
            .env("ASAN_OPTIONS", "detect_leaks=1")
            .output()
            .is_ok_and(|o| o.status.success());
    let _ = std::fs::remove_dir_all(&dir);
    if !ok {
        assert!(
            std::env::var_os("SAL_REQUIRE_ASAN").is_none(),
            "SAL_REQUIRE_ASAN set but clang -fsanitize=address does not work here"
        );
        eprintln!("skipping: clang AddressSanitizer/LeakSanitizer unavailable");
    }
    ok
}

/// Every block that crosses is freed once, by whoever owns it: no leak, double free or use
/// after free under ASan/LSan/UBSan.
#[test]
fn extern_fns_manage_memory_under_sanitizer() {
    if !sanitizer_available() {
        return;
    }
    assert_runs(&build_and_run("main.sal", &["--sanitize"], "asan_basic"), BASIC_STDOUT);
    assert_runs(&build_and_run("more.sal", &["--sanitize"], "asan_more"), MORE_STDOUT);
}

/// The LLVM declares each symbol with its C types and converts at the call: `Float` as
/// `double`, `Bool` as `zeroext i1`, an owned `String` through `sal_ffi_own_str`.
#[test]
fn extern_fns_lower_to_typed_c_calls() {
    let out = sal(&project(), &["emit", "llvm", "main.sal"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ll = String::from_utf8_lossy(&out.stdout);
    for want in [
        "declare i64 @rs_add(i64, i64)\n",
        "declare double @rs_scale(double, double)\n",
        "declare zeroext i1 @rs_not(i1 zeroext)\n",
        "declare i64 @rs_len(ptr)\n",
        "declare ptr @rs_shout(ptr)\n",
        "declare void @rs_fill(ptr, i64)\n",
        "declare ptr @rs_bytes(i64)\n",
        "call ptr @sal_ffi_own_str(ptr",
        "call ptr @sal_ffi_own_bytes(ptr",
    ] {
        assert!(ll.contains(want), "missing {want:?} in:\n{ll}");
    }
    // The Rust symbol is called as written, never through the `sal_u_` prefix of sal fns.
    assert!(!ll.contains("@sal_u_rs_"), "{ll}");
}

/// The IR text lists the `extern fn`s of the module with their C signature.
#[test]
fn extern_fns_in_ir_text() {
    let out = sal(&project(), &["emit", "ir", "main.sal"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ir = String::from_utf8_lossy(&out.stdout);
    assert!(ir.contains("extern fn rs_greet = @rs_greet(ptr) -> ptr\n"), "{ir}");
    assert!(ir.contains("extern fn rs_not = @rs_not(i1) -> i1\n"), "{ir}");
    assert!(!ir.contains("fn rs_add:\n"), "an extern fn has no body to lower:\n{ir}");
}

/// A symbol no `[rust]` crate defines is `E_TYPE` at its declaration, before the linker runs.
#[test]
fn extern_fn_without_definition_is_e_type() {
    let dir = unique_bin("missing");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        project().join("missing_tmp_rust_ffi.sal"),
        "extern fn rs_add(a: Int, b: Int) -> Int\nextern fn rs_nope(a: Int) -> Int\n\nfn main() -> Int\n    rs_nope(rs_add(1, 2))\n",
    )
    .unwrap();
    let bin = dir.join("a.out");
    let out = sal(
        &project(),
        &["build", "missing_tmp_rust_ffi.sal", "-o", &bin.to_string_lossy()],
    );
    let _ = std::fs::remove_file(project().join("missing_tmp_rust_ffi.sal"));
    let _ = std::fs::remove_dir_all(&dir);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("error[E_TYPE]: `extern fn rs_nope` has no definition in the [rust] crates"), "{stderr}");
    assert!(!stderr.contains("rs_add"), "rs_add is defined:\n{stderr}");
}

/// `extern fn` does not exist on soso.
#[test]
fn extern_fn_on_soso_is_e_target() {
    let out = sal(&project(), &["check", "--target", "soso", "main.sal"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error[E_TARGET]"), "{stderr}");
}
