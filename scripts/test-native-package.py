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


def test_installed_dependencies(sal, package, work, env, suffix):
    """Exercise offline sal install through the relocated release binary."""
    project = work / "dependency project"
    project.mkdir()
    manifest = project / "Sal.toml"
    modules = project / "sal_modules"
    dep_link = modules / "local_dep"
    std_link = modules / "installed_std"
    local = project / "local dependency"
    replacement = project / "replacement dependency"
    for dep, value in ((local, 23), (replacement, 31)):
        dep.mkdir()
        (dep / "answer.sal").write_text(
            f"fn answer() -> Int\n    {value}\n", encoding="utf-8"
        )
    source = project / "main.sal"
    source.write_text(
        'import "sal_modules/local_dep/answer.sal"\n'
        'fn main() -> Int\n    answer()\n', encoding="utf-8"
    )
    out = project / ("installed dependency" + suffix)
    dep_env = dict(env, SAL_PACKAGES=str(work / "isolated packages"))

    def write_manifest(dep):
        manifest.write_text(
            '[dependencies]\n'
            f'local_dep = {{ path = "{dep.name}" }}\n'
            'installed_std = { std = "collections" }\n',
            encoding="utf-8",
        )

    def check_installed(dep, expected):
        checked([sal, "install"], project, dep_env)
        if not dep_link.is_symlink() or not dep_link.samefile(dep):
            raise AssertionError("local dependency not linked to the requested directory")
        if not std_link.is_symlink() or not std_link.samefile(package / "std/collections"):
            raise AssertionError("std dependency not linked to the relocated package")
        checked([sal, "build", source, "-o", out], project, dep_env)
        checked([out], project, dep_env, expected=expected)

    write_manifest(local)
    check_installed(local, 23)
    check_installed(local, 23)  # idempotent install
    write_manifest(replacement)
    check_installed(replacement, 31)  # replace the symlink, not the target
    if not (local / "answer.sal").is_file():
        raise AssertionError("reinstall removed original dependency contents")

    # A real directory is never overwritten by dependency installation.
    blocked = modules / "blocked"
    blocked.mkdir()
    keep = blocked / "keep.txt"
    keep.write_text("keep", encoding="ascii")
    manifest.write_text(
        '[dependencies]\nblocked = { path = "local dependency" }\n',
        encoding="utf-8",
    )
    result = subprocess.run([str(sal), "install"], cwd=project, env=dep_env,
                            capture_output=True, text=True, errors="replace")
    if result.returncode == 0 or "symlink" not in result.stderr.lower():
        raise AssertionError(f"expected directory collision diagnostic: {result.stderr}")
    if not blocked.is_dir() or blocked.is_symlink() or keep.read_text(encoding="ascii") != "keep":
        raise AssertionError("install modified an existing real directory")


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
        required = ["runtime/sal_runtime.c", "runtime/sal_runtime.h",
                    "std/prelude.sal", "standard/main.sal", "selfhost/main.sal"]
        if os.name == "nt":
            required += [
                "runtime/windows/fs.h", "runtime/windows/host_syscall.c",
                "runtime/windows/process.inc", "runtime/windows/regex.c",
                "runtime/windows/ere/regcomp.c", "runtime/windows/ere/regexec.c",
                "runtime/windows/ere/regerror.c", "runtime/windows/ere/regfree.c",
                "runtime/windows/ere/regstrlcpy.c",
            ]
        for rel in required:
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
        test_installed_dependencies(sal, package, work, env, suffix)
        print(f"Installed package smoke passed: {archive.name}")


if __name__ == "__main__":
    main()
