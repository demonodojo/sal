//! SPEC «Enlace con Rust»: the `[rust]` crates of the project's `Sal.toml`, built with cargo as
//! static libraries and linked into the program, and the check that every `extern fn` the
//! program reaches is defined in one of them.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::diag::{Diagnostic, ErrorCode};
use crate::span::Span;

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    rust: BTreeMap<String, CrateSpec>,
}

#[derive(Debug, Deserialize)]
struct CrateSpec {
    path: String,
}

/// What the linker needs for the `[rust]` crates: their static libraries and the native
/// libraries rustc says they depend on (`--print native-static-libs`).
#[derive(Debug, Default, Clone)]
pub struct RustLink {
    pub libs: Vec<PathBuf>,
    pub native: Vec<String>,
}

/// An `extern fn` the program declares: its link symbol and where it is declared.
#[derive(Debug, Clone)]
pub struct ExternDecl {
    pub symbol: String,
    pub span: Span,
}

/// The native libraries of Rust's `std` on linux-gnu, used when cargo found the crate fresh and
/// no earlier build left its list next to the library.
const STD_NATIVE: &[&str] = &["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl", "-lc"];

fn diag(msg: String) -> Diagnostic {
    Diagnostic::new(ErrorCode::EType, msg, Span::default())
}

/// The crate directories of `[rust]` in `root/Sal.toml`, in key order. None without a manifest.
pub fn rust_crates(root: &Path) -> Result<Vec<(String, PathBuf)>, Diagnostic> {
    let path = root.join("Sal.toml");
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(Vec::new());
    };
    let m: Manifest =
        toml::from_str(&text).map_err(|e| diag(format!("{}: {e}", path.display())))?;
    Ok(m.rust.into_iter().map(|(k, v)| (k, root.join(v.path))).collect())
}

/// Builds each `[rust]` crate with `cargo rustc --crate-type staticlib` into
/// `root/target/sal-rust` (release profile with `release`).
pub fn build_crates(root: &Path, release: bool) -> Result<RustLink, Vec<Diagnostic>> {
    let crates = rust_crates(root).map_err(|d| vec![d])?;
    let mut out = RustLink::default();
    let target_dir = root.join("target").join("sal-rust");
    for (name, dir) in crates {
        let manifest = dir.join("Cargo.toml");
        if !manifest.is_file() {
            return Err(vec![diag(format!(
                "[rust] {name}: no Cargo.toml in {}",
                dir.display()
            ))]);
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.arg("rustc")
            .arg("--manifest-path")
            .arg(&manifest)
            .args(["--lib", "--crate-type", "staticlib", "--message-format=json-render-diagnostics"])
            // With color (`CARGO_TERM_COLOR=always` in CI) rustc's note ends in an escape that would
            // reach the link line (`-lc\x1b[0m`).
            .args(["--color", "never"])
            .arg("--target-dir")
            .arg(&target_dir);
        if release {
            cmd.arg("--release");
        }
        cmd.args(["--", "--print", "native-static-libs"]);
        let res = cmd
            .output()
            .map_err(|e| vec![diag(format!("[rust] {name}: cargo: {e}"))])?;
        let stderr = String::from_utf8_lossy(&res.stderr);
        if !res.status.success() {
            return Err(vec![diag(format!("[rust] {name}: cargo failed\n{stderr}"))]);
        }
        let stdout = String::from_utf8_lossy(&res.stdout);
        let lib = static_lib_of(&stdout).ok_or_else(|| {
            vec![diag(format!("[rust] {name}: cargo produced no static library"))]
        })?;
        let sidecar = lib.with_extension("native");
        let native: Vec<String> = match stderr
            .lines()
            .find_map(|l| l.split("native-static-libs:").nth(1))
        {
            Some(list) => {
                let list = strip_ansi(list);
                let _ = fs::write(&sidecar, list.trim());
                list.split_whitespace().map(str::to_string).collect()
            }
            None => match fs::read_to_string(&sidecar) {
                Ok(list) => strip_ansi(&list).split_whitespace().map(str::to_string).collect(),
                Err(_) => STD_NATIVE.iter().map(|s| s.to_string()).collect(),
            },
        };
        out.libs.push(lib);
        for n in native {
            if !out.native.contains(&n) {
                out.native.push(n);
            }
        }
    }
    Ok(out)
}

/// The `.a` of the last `compiler-artifact` message of the build (the crate itself).
fn static_lib_of(json_lines: &str) -> Option<PathBuf> {
    let mut found = None;
    for line in json_lines.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v.get("reason").and_then(|r| r.as_str()) != Some("compiler-artifact") {
            continue;
        }
        if let Some(files) = v.get("filenames").and_then(|f| f.as_array()) {
            for f in files.iter().filter_map(|f| f.as_str()) {
                if f.ends_with(".a") {
                    found = Some(PathBuf::from(f));
                }
            }
        }
    }
    found
}

/// Global symbols the libraries define, read with `nm` (or `llvm-nm`). `None` when neither runs:
/// the linker then reports what is missing.
fn defined_symbols(libs: &[PathBuf]) -> Option<HashSet<String>> {
    let mut out = HashSet::new();
    for lib in libs {
        let run = |tool: &str| {
            Command::new(tool)
                .args(["--defined-only", "-g", "--format=just-symbols"])
                .arg(lib)
                .output()
                .ok()
                .filter(|o| o.status.success())
        };
        let res = run("nm").or_else(|| run("llvm-nm"))?;
        for l in String::from_utf8_lossy(&res.stdout).lines() {
            let l = l.trim();
            if !l.is_empty() && !l.ends_with(':') {
                out.insert(l.to_string());
            }
        }
    }
    Some(out)
}

/// Every `extern fn` has a definition in the `[rust]` libraries (`E_TYPE` at the declaration).
pub fn check_symbols(link: &RustLink, externs: &[ExternDecl]) -> Result<(), Vec<Diagnostic>> {
    if externs.is_empty() {
        return Ok(());
    }
    let defined = if link.libs.is_empty() {
        HashSet::new()
    } else {
        match defined_symbols(&link.libs) {
            Some(d) => d,
            None => return Ok(()),
        }
    };
    let missing: Vec<Diagnostic> = externs
        .iter()
        .filter(|e| !defined.contains(&e.symbol))
        .map(|e| {
            Diagnostic::new(
                ErrorCode::EType,
                if link.libs.is_empty() {
                    format!(
                        "`extern fn {}` has no definition: Sal.toml has no [rust] crate",
                        e.symbol
                    )
                } else {
                    format!(
                        "`extern fn {}` has no definition in the [rust] crates (export it with #[no_mangle] pub extern \"C\" fn)",
                        e.symbol
                    )
                },
                e.span,
            )
        })
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// `s` without ANSI escapes (`ESC [ ... letter`): a sidecar written by an older build with color.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
