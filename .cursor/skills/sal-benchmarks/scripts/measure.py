#!/usr/bin/env python3
"""Mide las parejas CPU sal/Rust existentes, alternando el orden de ejecución."""
# SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
import argparse
import datetime
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import time

ROOT = Path(__file__).resolve().parents[4]
GROUPS = ("speed", "suite", "mem", "strings")


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("label", help="Etiqueta nueva bajo target/bench/measure/")
    parser.add_argument("groups", nargs="*", metavar="grupo")
    parser.add_argument("--runs", type=int, default=9)
    args = parser.parse_args()
    groups = args.groups or GROUPS
    if args.runs < 1 or any(group not in GROUPS for group in groups):
        parser.error("--runs debe ser positivo; grupos: " + ", ".join(GROUPS))
    if Path(args.label).name != args.label or args.label in ("", ".", ".."):
        parser.error("La etiqueta debe ser un nombre de directorio simple")
    os.chdir(ROOT)
    os.environ["CARGO_TARGET_DIR"] = str(ROOT / "target")
    out = ROOT / "target/bench/measure" / args.label
    out.mkdir(parents=True, exist_ok=False)
    subprocess.run(["cargo", "build", "--release", "--locked", "--bin", "sal"], check=True)
    metadata = {
        "date_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "revision": output("git", "rev-parse", "HEAD"),
        "working_tree": output("git", "status", "--short"),
        "rustc": output("rustc", "--version"),
        "clang": output("clang", "--version"),
        "host": output("uname", "-srmo"),
        "cpu": output("lscpu"),
        "sal_lto": os.environ.get("SAL_LTO", "default"),
        "runs": args.runs,
    }
    (out / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    rows = {}
    for group in groups:
        for source in sorted((ROOT / "benches" / group).glob("*.sal")):
            name = f"{group}-{source.stem}"
            rust, sal = (out / f"{name}-{lang}" for lang in ("rust", "sal"))
            subprocess.run(["rustc", "-C", "opt-level=3", source.with_suffix(".rs"), "-o", rust], check=True)
            built = output(ROOT / "target/release/sal", "build", "--release", source)
            shutil.copy2(built, sal)
            binaries = (rust, sal)
            warm = [subprocess.run([binary], capture_output=True) for binary in binaries]
            expected = (warm[0].returncode, warm[0].stdout)
            if expected[0] < 0 or any((run.returncode, run.stdout) != expected or run.stderr for run in warm):
                raise RuntimeError(f"{name}: calentamiento incorrecto o resultados distintos")
            samples = [[], []]
            for rep in range(args.runs):
                for i in ((0, 1) if rep % 2 == 0 else (1, 0)):
                    start = time.perf_counter_ns()
                    run = subprocess.run([binaries[i]], capture_output=True)
                    elapsed = (time.perf_counter_ns() - start) / 1e6
                    if (run.returncode, run.stdout) != expected or run.stderr:
                        raise RuntimeError(f"{name}: ejecución incorrecta: {run.returncode}, {run.stderr!r}")
                    samples[i].append(elapsed)
            rust_ms, sal_ms = map(statistics.median, samples)
            rows[name] = {"rust_ms": rust_ms, "sal_ms": sal_ms, "ratio": sal_ms / rust_ms,
                          "rust_samples_ms": samples[0], "sal_samples_ms": samples[1], "exit": expected[0]}
            print(f"{name:26} {rust_ms:8.2f} {sal_ms:8.2f} {sal_ms / rust_ms:6.2f}x", flush=True)
            (out / "results.json").write_text(json.dumps(rows, indent=2) + "\n")


if __name__ == "__main__":
    main()
