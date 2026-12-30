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

/// Linux-only fallback when Cargo returns a fresh staticlib with no sidecar.
#[cfg(target_os = "linux")]
const STD_NATIVE: &[&str] = &["-lgcc_s", "-lutil", "-lrt", "-lpthread", "-lm", "-ldl", "-lc"];

fn missing_native_libraries(name: &str) -> Result<Vec<String>, Vec<Diagnostic>> {
    #[cfg(target_os = "linux")]
    {
        let _ = name;
        Ok(STD_NATIVE.iter().map(|s| s.to_string()).collect())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(vec![diag(format!(
            "[rust] {name}: native-static-libs metadata unavailable; rebuild the crate with cargo clean"
        ))])
    }
}

/// Keep linker options in their original order, including repeated flags.
/// Darwin in particular emits pairs such as `-framework Security -framework CoreFoundation`.
fn append_native_libraries(out: &mut Vec<String>, native: Vec<String>) {
    out.extend(native);
}

/// rustc's MSVC list is for link.exe, not the Clang driver. Forward each
/// argument verbatim, including named SDK libraries, paths and slash options.
/// Do not use -Wl: commas in a path would become argument separators.
pub fn native_driver_args(native: &[String], msvc: bool) -> Vec<String> {
    let mut out = Vec::new();
    for arg in native {
        if msvc {
            out.push("-Xlinker".into());
        }
        out.push(arg.clone());
    }
    out
}

/// Preserve quoted Windows paths/options as one argument; backslashes are
/// literal path separators. Unix retains its existing whitespace protocol.
/// rustc's text format cannot distinguish spaces in an unquoted filename.
fn parse_native_libraries(list: &str, msvc: bool) -> Vec<String> {
    if !msvc {
        return list.split_whitespace().map(str::to_string).collect();
    }
    let mut out = Vec::new();
    let mut arg = String::new();
    let mut quoted = false;
    for ch in list.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !arg.is_empty() {
                out.push(std::mem::take(&mut arg));
            }
        } else {
            arg.push(ch);
        }
    }
    if !arg.is_empty() {
        out.push(arg);
    }
    out
}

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
                parse_native_libraries(&list, cfg!(target_env = "msvc"))
            }
            None => match fs::read_to_string(&sidecar) {
                Ok(list) => parse_native_libraries(&strip_ansi(&list), cfg!(target_env = "msvc")),
                Err(_) => missing_native_libraries(&name)?,
            },
        };
        out.libs.push(lib);
        append_native_libraries(&mut out.native, native);
    }
    Ok(out)
}

/// The static library of the last compiler-artifact message (.a on Unix, .lib on MSVC).
fn static_lib_of(json_lines: &str) -> Option<PathBuf> {
    let mut found = None;
    for line in json_lines.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v.get("reason").and_then(|r| r.as_str()) != Some("compiler-artifact") {
            continue;
        }
        if let Some(files) = v.get("filenames").and_then(|f| f.as_array()) {
            for f in files.iter().filter_map(|f| f.as_str()) {
                if f.ends_with(".a") || f.ends_with(".lib") {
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
        // llvm-nm supports the GNU flags above on Mach-O and COFF too.
        let res = run("llvm-nm").or_else(|| run("nm"))?;
        for l in String::from_utf8_lossy(&res.stdout).lines() {
            let l = l.trim();
            if !l.is_empty() && !l.ends_with(':') {
                // Mach-O prefixes external C symbols with one underscore.
                #[cfg(target_os = "macos")]
                let l = l.strip_prefix('_').unwrap_or(l);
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

#[cfg(test)]
mod portability_tests {
    use super::*;

    #[test]
    fn reads_static_library_artifact_on_both_formats() {
        for file in ["target/libfixture.a", "target/fixture.lib"] {
            let message = serde_json::json!({
                "reason": "compiler-artifact",
                "filenames": [file]
            }).to_string();
            assert_eq!(static_lib_of(&message), Some(PathBuf::from(file)));
        }
    }

    #[test]
    fn native_msvc_arguments_reach_linker_without_driver_file_lookup() {
        let flags = parse_native_libraries(
            r#"kernel32.lib ntdll.lib /defaultlib:msvcrt "C:\SDK with spaces\custom,lib.lib" /LIBPATH:"C:\SDK with spaces" kernel32.lib"#,
            true,
        );
        let expected = [
            "kernel32.lib", "ntdll.lib", "/defaultlib:msvcrt",
            r"C:\SDK with spaces\custom,lib.lib",
            r"/LIBPATH:C:\SDK with spaces", "kernel32.lib",
        ].map(str::to_string);
        assert_eq!(flags.as_slice(), &expected);
        let args = native_driver_args(&flags, true);
        let forwarded: Vec<String> = expected.iter()
            .flat_map(|arg| ["-Xlinker".to_string(), arg.clone()]).collect();
        assert_eq!(args, forwarded);
        assert_eq!(native_driver_args(&flags, false), flags);
    }

    #[test]
    fn native_unix_arguments_remain_unchanged() {
        for list in ["-lgcc_s -lpthread -lc -lpthread", "-framework Security -framework CoreFoundation"] {
            let expected: Vec<String> = list.split_whitespace().map(str::to_string).collect();
            assert_eq!(native_driver_args(&parse_native_libraries(list, false), false), expected);
        }
    }

    #[test]
    fn native_framework_pairs_keep_order_and_repeated_flags() {
        let flags: Vec<String> = ["-framework", "Security", "-framework", "CoreFoundation"]
            .iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        append_native_libraries(&mut out, flags.clone());
        assert_eq!(out, flags);
        append_native_libraries(&mut out, vec!["-framework".into(), "SystemConfiguration".into()]);
        assert_eq!(&out[4..], &["-framework".to_string(), "SystemConfiguration".to_string()]);
    }
}
