#!/usr/bin/env python3
"""Native bootstrap/stage2 FFI behavior, with an independent output oracle.

Run against compiled native sal and selfhost binaries. Copy the fixtures
and their path dependency so tests cannot accidentally reuse a previous
platform's target directory or write into the checkout.
"""
import argparse
import os
import pathlib
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXPECTED = {
    "main.sal": "add 42\nscale 60\nnot true\nlen 4\nhola, sal!\nSAL!\nkept 10\nbytes 12 10 4\n",
    "more.sal": "sum 6\nAB-X C\nR\nkept 14\n",
    "ownership.sal": "owned arena values ok\n",
}


def run(argv, cwd, env, expected=None):
    result = subprocess.run([str(x) for x in argv], cwd=cwd, env=env,
                            capture_output=True, timeout=600)
    if result.returncode:
        raise RuntimeError(f"{argv}: exit {result.returncode}\n{result.stdout!r}\n{result.stderr!r}")
    output = result.stdout.decode("utf-8").replace("\r\n", "\n")
    if expected is not None and output != expected:
        raise AssertionError(f"{argv}: expected {expected!r}, got {output!r}")
    if b"Sanitizer" in result.stderr or b"runtime error:" in result.stderr:
        raise RuntimeError(result.stderr.decode("utf-8", errors="replace"))
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bootstrap", type=pathlib.Path)
    parser.add_argument("stage2", type=pathlib.Path)
    args = parser.parse_args()
    bootstrap, stage2 = args.bootstrap.resolve(), args.stage2.resolve()
    suffix = ".exe" if os.name == "nt" else ""
    env = os.environ.copy()
    env["SAL_RUNTIME"] = str(ROOT / "runtime")
    with tempfile.TemporaryDirectory(prefix="sal native ownership ") as tmp:
        base = pathlib.Path(tmp)
        fixture = base / "tests" / "ffi" / "basic"
        ignore = shutil.ignore_patterns("target", "Cargo.lock")
        shutil.copytree(ROOT / "tests/ffi/basic", fixture, ignore=ignore)
        shutil.copytree(ROOT / "ffi/sal-ffi", base / "ffi/sal-ffi", ignore=ignore)
        for source, expected in EXPECTED.items():
            first = base / ("bootstrap " + source + suffix)
            second = base / ("stage2 " + source + suffix)
            run([bootstrap, "build", source, "-o", first], fixture, env)
            run([stage2, source, "-o", second], fixture, env)
            a = run([first], fixture, env, expected)
            b = run([second], fixture, env, expected)
            if a != b:
                raise AssertionError(f"bootstrap/stage2 divergence: {source}")
        print("Native Rust FFI ownership/arena parity passed")


if __name__ == "__main__":
    main()
