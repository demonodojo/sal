// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
//! Where the compiler finds the files it ships with: `runtime/`, `std/` and `standard/`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The toolchain root: the directory of an installed package (`<root>/bin/sal` next to
/// `<root>/runtime`, as `scripts/paquete-linux.sh` lays it out), or else the source tree this
/// binary was built from.
pub fn toolchain_root() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        std::env::current_exe()
            .and_then(|exe| exe.canonicalize())
            .ok()
            .and_then(|exe| installed_root(&exe))
            .map(toolchain_path)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    })
}

fn installed_root(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    if bin.file_name()? != "bin" {
        return None;
    }
    let root = bin.parent()?;
    root.join("runtime/sal_runtime.c").is_file().then(|| root.to_path_buf())
}


// canonicalize() on Windows returns a verbatim path (\\?\...). Clang's
// include lookup and other external tools need normal DOS/UNC spelling
// where it denotes exactly the same directory. Keep verbatim paths that
// cannot be represented losslessly; never strip a device namespace.
#[cfg(windows)]
fn toolchain_path(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return path;
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let candidate = match prefix.kind() {
        Prefix::VerbatimDisk(_) if wide.len() >= 4 => {
            PathBuf::from(OsString::from_wide(&wide[4..]))
        }
        Prefix::VerbatimUNC(_, _) if wide.len() >= 8 => {
            let mut unc = vec![b'\\' as u16, b'\\' as u16];
            unc.extend_from_slice(&wide[8..]);
            PathBuf::from(OsString::from_wide(&unc))
        }
        _ => return path,
    };
    if candidate.is_absolute() && candidate.canonicalize().ok().as_ref() == Some(&path) {
        candidate
    } else {
        path
    }
}

#[cfg(not(windows))]
fn toolchain_path(path: PathBuf) -> PathBuf {
    path
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::{Component, Prefix};

    #[test]
    fn installed_root_uses_normal_windows_path_when_equivalent() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("package with spaces");
        std::fs::create_dir_all(package.join("bin")).unwrap();
        std::fs::create_dir_all(package.join("runtime/windows")).unwrap();
        std::fs::write(package.join("runtime/sal_runtime.c"), "").unwrap();
        std::fs::write(package.join("runtime/windows/fs.h"), "").unwrap();
        let exe = package.join("bin/sal.exe");
        std::fs::write(&exe, "").unwrap();
        let canonical = installed_root(&exe.canonicalize().unwrap()).unwrap();
        let root = toolchain_path(canonical.clone());
        assert_eq!(root.canonicalize().unwrap(), canonical);
        assert!(matches!(root.components().next(),
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::UNC(_, _))));
        assert!(root.join("runtime/windows/fs.h").is_file());
    }

    #[test]
    fn device_namespace_is_not_rewritten() {
        let path = PathBuf::from(r"\\.\COM1");
        assert_eq!(toolchain_path(path.clone()), path);
    }
}
