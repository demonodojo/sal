use sha2::{Digest, Sha256};
use std::{fs, path::Path};

// Native MSVC builds share the runtime's ERE backend for semantic validation.
// This does not affect Linux, Darwin or Soso builds.

fn hash_tree(path: &Path, hash: &mut Sha256) {
    let mut files: Vec<_> = fs::read_dir(path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for file in files {
        if file.is_dir() {
            hash_tree(&file, hash);
        } else {
            hash.update(file.to_string_lossy().as_bytes());
            hash.update([0]);
            hash.update(fs::read(&file).unwrap());
        }
    }
}
fn build_windows_regex() {
    use std::{env, path::PathBuf, process::Command};
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    assert_eq!(env::var("CARGO_CFG_TARGET_ENV").as_deref(), Ok("msvc"),
        "SAL's experimental Windows port requires the MSVC ABI");
    // Reserve virtual stack address space for the recursive bootstrap and
    // Standard compiler driver, consistent with generated SAL executables.
    // Reservation alone does not commit physical memory.
    println!("cargo:rustc-link-arg-bins=/STACK:67108864");
    println!("cargo:rerun-if-env-changed=SAL_CC");
    println!("cargo:rerun-if-env-changed=SAL_LIB");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let target = env::var("TARGET").expect("TARGET");
    let archive = out.join("sal_win_regex.lib");
    let cc = env::var_os("SAL_CC").unwrap_or_else(|| "clang".into());
    let sources = ["regex.c", "ere/regcomp.c", "ere/regexec.c", "ere/regerror.c",
                   "ere/regfree.c", "ere/regstrlcpy.c"];
    let mut objects = Vec::new();
    for (i, source) in sources.iter().enumerate() {
        let object = out.join(format!("sal_ere_{i}.obj"));
        let status = Command::new(&cc)
            .arg(format!("--target={target}"))
            .args(["-std=c11", "-fms-runtime-lib=dll", "-O2", "-w", "-c"])
            .arg(Path::new("runtime/windows").join(source)).arg("-o").arg(&object)
            .status().expect("launch native Clang C compiler");
        assert!(status.success(), "compile Windows regex source {source}");
        objects.push(object);
    }
    let lib = env::var_os("SAL_LIB").unwrap_or_else(|| "llvm-lib".into());
    let status = Command::new(lib).arg("/nologo")
        .arg(format!("/out:{}", archive.display())).args(objects)
        .status().expect("launch native LLVM librarian");
    assert!(status.success(), "archive Windows regex backend");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=sal_win_regex");
}

fn main() {
    build_windows_regex();
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=runtime");
    let mut hash = Sha256::new();
    hash_tree(Path::new("src"), &mut hash);
    hash_tree(Path::new("runtime"), &mut hash);
    let id: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    println!("cargo:rustc-env=SAL_COMPILER_ID={id}");
}
