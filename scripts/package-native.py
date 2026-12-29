#!/usr/bin/env python3
"""Build a relocatable native SAL package; never publish it.

Usage: package-native.py <platform> <binary-directory> <output-directory>
Requires Python 3.11+, Git, and a checked-out source tree matching the binaries.
"""
import argparse
import datetime
import gzip
import hashlib
import os
import pathlib
import shutil
import stat
import struct
import subprocess
import tarfile
import tempfile
import tomllib
import zipfile
import re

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


def archive_epoch():
    raw = os.environ.get("SOURCE_DATE_EPOCH")
    if raw is None:
        raw = subprocess.check_output(
            ["git", "-C", str(ROOT), "show", "-s", "--format=%ct", "HEAD"],
            text=True,
        ).strip()
    if not raw.isascii() or not raw.isdigit():
        raise ValueError("invalid SOURCE_DATE_EPOCH")
    epoch = int(raw)
    # gzip stores unsigned 32-bit seconds. A bad input must not wrap.
    if epoch > 0xFFFFFFFF:
        raise ValueError("SOURCE_DATE_EPOCH outside gzip timestamp range")
    return epoch


def write_archive(pending, stage, extension, epoch):
    """Stable ordering, permissions and timestamps for identical input bytes.

    This normalizes packaging metadata, not compiler-generated PE/Mach-O
    content. Reproducible compiler binaries are a separate build property.
    """
    top = stage.name
    if extension == ".zip":
        # ZIP DOS timestamps start in 1980 and have two-second resolution.
        stamp = datetime.datetime.fromtimestamp(
            max(epoch, 315532800), datetime.timezone.utc
        ).timetuple()[:6]
        with zipfile.ZipFile(pending, "w", zipfile.ZIP_DEFLATED,
                             compresslevel=9) as z:
            for path in sorted(stage.rglob("*")):
                if not path.is_file():
                    continue
                rel = path.relative_to(stage.parent).as_posix()
                info = zipfile.ZipInfo(rel, date_time=stamp)
                info.create_system = 3
                executable = rel in (f"{top}/bin/sal.exe", f"{top}/bin/standard.exe")
                info.external_attr = (stat.S_IFREG | (0o755 if executable else 0o644)) << 16
                info.compress_type = zipfile.ZIP_DEFLATED
                info.file_size = path.stat().st_size
                with path.open("rb") as source, z.open(info, "w", force_zip64=info.file_size >= 2**31) as dest:
                    shutil.copyfileobj(source, dest)
    else:
        def normalize(info):
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            info.mtime = epoch
            info.pax_headers = {}
            info.mode = 0o755 if info.isdir() or info.name in (
                f"{top}/bin/sal", f"{top}/bin/standard") else 0o644
            return info
        with pending.open("wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw,
                               compresslevel=9, mtime=epoch) as gz:
                with tarfile.open(fileobj=gz, mode="w", format=tarfile.PAX_FORMAT) as t:
                    t.add(stage, arcname=top, filter=normalize)


def package(platform, bins, output):
    suffix, extension, _ = PLATFORMS[platform]
    with (ROOT / "Cargo.toml").open("rb") as f:
        version = tomllib.load(f)["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("expected numeric release version")
    epoch = archive_epoch()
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
            write_archive(pending, stage, extension, epoch)
            digest = hashlib.sha256()
            with pending.open("rb") as f:
                for block in iter(lambda: f.read(1024 * 1024), b""):
                    digest.update(block)
            pending_sum = pathlib.Path(out_tmp) / checksum.name
            pending_sum.write_bytes(f"{digest.hexdigest()}  {archive.name}\n".encode("ascii"))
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
