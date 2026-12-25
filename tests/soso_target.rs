use sal_compiler::{
    compile_file,
    target::{Target, Toolchain},
    CompileOptions,
};

fn options(root: &std::path::Path, target: Target) -> CompileOptions {
    CompileOptions {
        release: false,
        instrument: false,
        device: "cpu".into(),
        project_root: root.into(),
        skip_link: true,
        output: None,
        toolchain: Toolchain {
            target,
            cc: "missing-test-cc".into(),
            linker: "missing-test-ld".into(),
            sdk: root.join("sdk"),
        },
    }
}

#[test]
fn cache_separates_target_sdk_and_tool_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(&file, "fn main() -> Int\n    42\n").unwrap();
    std::fs::create_dir(root.join("sdk")).unwrap();
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=1").unwrap();
    let linux = compile_file(&file, &options(root, Target::Linux)).unwrap();
    assert!(linux.llvm.contains("x86_64-unknown-linux-gnu"));
    let mut opts = options(root, Target::Soso);
    let a = compile_file(&file, &opts).unwrap();
    assert!(!a.cache_hit);
    assert!(a.llvm.contains("x86_64-unknown-none-elf"));
    assert!(compile_file(&file, &opts).unwrap().cache_hit);
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=2").unwrap();
    assert!(!compile_file(&file, &opts).unwrap().cache_hit);
    opts.toolchain.cc = "different-test-cc".into();
    assert!(!compile_file(&file, &opts).unwrap().cache_hit);
    opts.toolchain.cc = root.join("fake-tool");
    std::fs::write(&opts.toolchain.cc, "tool-v1").unwrap();
    assert!(!compile_file(&file, &opts).unwrap().cache_hit);
    assert!(compile_file(&file, &opts).unwrap().cache_hit);
    std::fs::write(&opts.toolchain.cc, "tool-v2").unwrap();
    assert!(!compile_file(&file, &opts).unwrap().cache_hit);
}

#[test]
fn soso_rejects_instrumentation_and_non_cpu_source_in_imports() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(&file, "fn main() -> Int\n    42\n").unwrap();
    let mut opts = options(root, Target::Soso);
    opts.instrument = true;
    assert!(compile_file(&file, &opts).unwrap_err()[0]
        .message
        .contains("sin instrumentación"));
    opts.instrument = false;
    opts.device = "gpu".into();
    assert!(compile_file(&file, &opts).is_err());
    opts.device = "cpu".into();
    std::fs::write(
        root.join("other.sal"),
        "fn other() -> Int\n    on gpu\n        7\n",
    )
    .unwrap();
    std::fs::write(&file, "import other\nfn main() -> Int\n    other()\n").unwrap();
    assert!(compile_file(&file, &opts).is_err());
}

#[test]
fn utf8_string_at_token_boundary_does_not_panic() {
    let p =
        sal_compiler::parser::parse("fn main() -> Int ! io\n    print_str(\"ñ€🙂\")\n").unwrap();
    assert!(!p.items.is_empty());
    assert!(sal_compiler::parser::parse("fn ñ() -> Int\n    0\n").is_err());
}

#[test]
fn soso_syscall_and_bytes_get_lower_to_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(
        &file,
        r#"fn main() -> Int ! io, alloc
    b = bytes_new(8)
    x = bytes_get_u32(b, 0)
    syscall(1, 0, 0, 0, 0, 0, 0) + x
"#,
    )
    .unwrap();
    std::fs::create_dir(root.join("sdk")).unwrap();
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=1").unwrap();
    let art = compile_file(&file, &options(root, Target::Soso)).expect("compile");
    assert!(art.llvm.contains("@sal_os_syscall"));
    assert!(art.llvm.contains("sal_panic"));
    assert!(art.llvm.contains("load i32"));
}

/// Compiles `src` for soso and returns its LLVM IR.
fn soso_llvm(src: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(&file, src).unwrap();
    std::fs::create_dir(root.join("sdk")).unwrap();
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=1").unwrap();
    compile_file(&file, &options(root, Target::Soso)).expect("compile for soso").llvm
}

/// SPEC «Hilos»: threads exist on soso too.
#[test]
fn soso_compiles_threads() {
    let llvm = soso_llvm(
        "fn one(n: Int) -> Int\n    n\n\nfn main() -> Int ! alloc\n    let t = Thread.spawn(one, 1)\n    t.join()\n",
    );
    assert!(llvm.contains("call i64 @sal_thread_spawn("), "{llvm}");
    assert!(llvm.contains("call i64 @sal_thread_join("), "{llvm}");
}

#[test]
fn soso_compiles_parallel() {
    let llvm = soso_llvm(
        "fn one(n: Int) -> Int\n    n\n\nfn main() -> Int ! alloc\n    parallel\n        a = one(1)\n        b = one(2)\n    a + b\n",
    );
    assert_eq!(llvm.matches("call i64 @sal_thread_spawn(").count(), 2, "{llvm}");
    assert_eq!(llvm.matches("call i64 @sal_thread_join(").count(), 2, "{llvm}");
}

#[test]
fn soso_compiles_sync_primitives() {
    for (file, call) in [
        ("semaphore_workers", "@sal_sem_acquire("),
        ("mutex_list", "@sal_mutex_enter("),
        ("channel_producer", "@sal_chan_recv("),
    ] {
        let src = std::fs::read_to_string(format!(
            "{}/tests/lang/threads/{file}.sal",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let prelude = format!("{}/std/prelude.sal", env!("CARGO_MANIFEST_DIR"));
        let llvm = soso_llvm(&src.replace("../../../std/prelude.sal", &prelude));
        assert!(llvm.contains(call), "{file}: {llvm}");
    }
}

#[test]
fn soso_rejects_regex_match_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(
        &file,
        "fn main() -> Int\n    match \"x\"\n        r\"a\" => 1\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("sdk")).unwrap();
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=1").unwrap();
    let err = compile_file(&file, &options(root, Target::Soso)).expect_err("regex match on soso");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("ETarget") || msg.contains("E_TARGET"),
        "regex patterns on match need regcomp:\n{msg}"
    );
}

#[test]
fn bytes_set_inside_if_emits_valid_llvm() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("main.sal");
    std::fs::write(&file, include_str!("../corpus/bytes_if_phi.sal")).unwrap();
    std::fs::create_dir(root.join("sdk")).unwrap();
    std::fs::write(root.join("sdk/manifest.txt"), "sdk=1").unwrap();
    let art = compile_file(&file, &options(root, Target::Soso)).expect("compile");
    assert!(art.llvm.contains("@sal_bytes_check"));
}

/// Check the exact freestanding C ABI exported by Soso's sal-runtime.
/// No host implementation is substituted for the guest functions.
#[test]
fn soso_sdk_thread_header_abi() {
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("thread_abi.c");
    std::fs::write(&source, r#"
#include "platform.h"
typedef void (*entry_t)(void *);
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_thread_spawn),
    int64_t (*)(entry_t, void *, size_t)), "spawn ABI");
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_thread_join),
    int (*)(int64_t)), "join ABI");
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_futex_wait),
    int (*)(const uint32_t *, uint32_t)), "wait ABI");
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_futex_wake),
    int (*)(const uint32_t *, uint32_t)), "wake ABI");
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_tls_get),
    void *(*)(void)), "TLS get ABI");
_Static_assert(__builtin_types_compatible_p(__typeof__(&sal_os_tls_set),
    void (*)(void *)), "TLS set ABI");
"#).unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let result = Command::new("clang")
        .args(["-std=c11", "-ffreestanding", "-fsyntax-only", "-Werror"])
        .arg("-I").arg(root.join("runtime/soso")).arg(&source)
        .output().expect("clang is required for the Soso SDK ABI test");
    assert!(result.status.success(), "SDK ABI header: {}",
        String::from_utf8_lossy(&result.stderr));
}

/// The runtime as the Soso SDK compiles it (`scripts/sal-sdk.sh` in the soso repo): without
/// libc headers, so a name that only linux declares fails here and not in the SDK build.
#[test]
fn soso_runtime_compiles_freestanding() {
    let runtime = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("runtime");
    for part in ["sal_runtime.c", "kernels.c", "soso/format.c", "soso/memory.c"] {
        let result = std::process::Command::new("clang")
            .args(["--target=x86_64-unknown-none-elf", "-DSAL_SOSO", "-ffreestanding", "-fno-builtin", "-mno-red-zone", "-fsyntax-only"])
            .arg(runtime.join(part))
            .output()
            .expect("clang is required for the Soso runtime test");
        assert!(result.status.success(), "{part}: {}", String::from_utf8_lossy(&result.stderr));
    }
}
