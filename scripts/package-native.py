#!/usr/bin/env python3
"""Build a relocatable native SAL package; never publish it.

Usage: package-native.py <platform> <binary-directory> <output-directory>
Requires Python 3.11+, Git, and a checked-out source tree matching the binaries.
"""
import argparse
import hashlib
import pathlib
import shutil
import stat
import struct
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
PLATFORMS = {
    "macos-x86_64": ("", ".tar.gz", 0x01000007),
    "macos-arm64": ("", ".tar.gz", 0x0100000C),
    "windows-x86_64": (".exe", ".zip", 0x8664),
    "windows-arm64": (".exe", ".zip", 0xAA64),
}


def require_machine(path, platform):
    """Reject an accidentally emulated/cross-built binary before packaging."""
    suffix, _, machine = PLATFORMS[platform]
    with path.open("rb") as f:
        header = f.read(64)
        if suffix:
            if len(header) != 64 or header[:2] != b"MZ":
                raise ValueError(f"{path}: not a PE executable")
            offset, = struct.unpack_from("<I", header, 60)
            f.seek(offset)
            pe = f.read(6)
            if len(pe) != 6 or pe[:4] != b"PE\0\0":
                raise ValueError(f"{path}: invalid PE header")
            actual, = struct.unpack_from("<H", pe, 4)
        else:
            if len(header) < 16 or header[:4] != b"\xcf\xfa\xed\xfe":
                raise ValueError(f"{path}: expected a thin 64-bit Mach-O")
            actual, = struct.unpack_from("<I", header, 4)
        if actual != machine:
            raise ValueError(f"{path}: machine {actual:#x}, expected {machine:#x}")


def tracked_sources():
    raw = subprocess.check_output(
        ["git", "-C", str(ROOT), "ls-files", "-z", "--",
         "runtime", "std", "standard", "selfhost"]
    )
    for name in raw.split(b"\0"):
        if not name:
            continue
        rel = pathlib.PurePosixPath(name.decode("utf-8"))
        if rel.is_absolute() or ".." in rel.parts:
            raise ValueError(f"unsafe source path: {rel}")
        src = ROOT.joinpath(*rel.parts)
        if src.is_symlink() or not src.is_file():
            raise ValueError(f"expected regular tracked file: {src}")
        yield rel, src


def package(platform, bins, output):
    suffix, extension, _ = PLATFORMS[platform]
    with (ROOT / "Cargo.toml").open("rb") as f:
        version = tomllib.load(f)["package"]["version"]
    if not version or any(c not in "0123456789." for c in version):
        raise ValueError("expected numeric release version")
    top = f"sal-{version}-{platform}"
    output.mkdir(parents=True, exist_ok=True)
    archive = output / (top + extension)
    checksum = archive.with_name(archive.name + ".sha256")
    with tempfile.TemporaryDirectory(prefix="sal-native-stage-") as tmp:
        stage = pathlib.Path(tmp) / top
        (stage / "bin").mkdir(parents=True)
        for name in ("sal", "standard"):
            src = bins / (name + suffix)
            require_machine(src, platform)
            dest = stage / "bin" / src.name
            shutil.copyfile(src, dest)
            dest.chmod(0o755)
        for name in ("LICENSE.txt", "NOTICE"):
            shutil.copyfile(ROOT / name, stage / name)
        for rel, src in tracked_sources():
            dest = stage.joinpath(*rel.parts)
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src, dest)
        # Write the archive in the destination directory and replace only
        # after it is complete. There is no release-side overwrite here.
        with tempfile.TemporaryDirectory(dir=output) as out_tmp:
            pending = pathlib.Path(out_tmp) / archive.name
            if extension == ".zip":
                with zipfile.ZipFile(pending, "w", zipfile.ZIP_DEFLATED) as z:
                    for path in sorted(stage.rglob("*")):
                        if path.is_file():
                            z.write(path, path.relative_to(stage.parent).as_posix())
            else:
                def normalize(info):
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mode = 0o755 if info.isdir() or info.name.endswith(("/bin/sal", "/bin/standard")) else 0o644
                    return info
                with tarfile.open(pending, "w:gz") as t:
                    t.add(stage, arcname=top, filter=normalize)
            digest = hashlib.sha256()
            with pending.open("rb") as f:
                for block in iter(lambda: f.read(1024 * 1024), b""):
                    digest.update(block)
            pending_sum = pathlib.Path(out_tmp) / checksum.name
            pending_sum.write_text(f"{digest.hexdigest()}  {archive.name}\n", encoding="ascii")
            pending.replace(archive)
            pending_sum.replace(checksum)
    return archive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=PLATFORMS)
    parser.add_argument("bins", type=pathlib.Path)
    parser.add_argument("output", type=pathlib.Path)
    args = parser.parse_args()
    print(package(args.platform, args.bins.resolve(), args.output.resolve()))


if __name__ == "__main__":
    main()
