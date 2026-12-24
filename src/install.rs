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
