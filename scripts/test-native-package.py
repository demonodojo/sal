#!/usr/bin/env python3
"""Run the packaged binaries from a fresh directory, without source overrides."""
import argparse
import hashlib
import os
import pathlib
import subprocess
import tarfile
import tempfile
import zipfile


def checked(argv, cwd, env, expected=0):
    result = subprocess.run([str(x) for x in argv], cwd=cwd, env=env,
                            capture_output=True, text=True, errors="replace")
    if result.returncode != expected:
        raise RuntimeError(f"{argv}: exit {result.returncode}, expected {expected}\n"
                           f"{result.stdout}\n{result.stderr}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=pathlib.Path)
    args = parser.parse_args()
    archive = args.archive.resolve()
    with archive.open("rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
    checksum = archive.with_name(archive.name + ".sha256").read_text(encoding="ascii").split()
    if checksum != [digest, archive.name]:
        raise ValueError("archive checksum mismatch")
    with tempfile.TemporaryDirectory(prefix="sal package smoke ") as tmp:
        root = pathlib.Path(tmp)
        install = root / "install"
        work = root / "work"
        install.mkdir()
        work.mkdir()
        # The input is the archive just constructed by package-native.py.
        # Reject any unexpected nonregular entries before extraction.
        if archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as z:
                for entry in z.infolist():
                    name = pathlib.PurePosixPath(entry.filename)
                    if name.is_absolute() or ".." in name.parts or "\\" in entry.filename or ":" in entry.filename:
                        raise ValueError("unexpected archive path")
                z.extractall(install)
        else:
            with tarfile.open(archive, "r:gz") as t:
                for member in t.getmembers():
                    name = pathlib.PurePosixPath(member.name)
                    if name.is_absolute() or ".." in name.parts or not (member.isfile() or member.isdir()):
                        raise ValueError("unexpected archive member")
                t.extractall(install)
        roots = list(install.iterdir())
        if len(roots) != 1 or not roots[0].is_dir():
            raise ValueError("expected a single package root")
        package = roots[0]
        suffix = ".exe" if os.name == "nt" else ""
        sal = package / "bin" / ("sal" + suffix)
        standard = package / "bin" / ("standard" + suffix)
        for rel in ("runtime/sal_runtime.c", "std/prelude.sal", "standard/main.sal", "selfhost/main.sal"):
            if not (package / rel).is_file():
                raise ValueError(f"missing installed file {rel}")
        env = os.environ.copy()
        for key in ("SAL_RUNTIME", "SAL_HOME", "SAL_STD", "SAL_PROJECT_ROOT"):
            env.pop(key, None)
        source = work / "smoke.sal"
        source.write_text("fn main() -> Int\n    12\n", encoding="utf-8")
        out = work / ("compiled" + suffix)
        checked([sal, "--version"], work, env)
        checked([sal, "build", source, "-o", out], work, env)
        checked([out], work, env, expected=12)
        checked([standard, "check", source], work, env)
        print(f"Installed package smoke passed: {archive.name}")


if __name__ == "__main__":
    main()
