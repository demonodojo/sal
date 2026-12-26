#!/usr/bin/env python3
"""Compare already-built standard binaries, excluding compiler startup.
Build both with the same compiler, flags and machine, using separate worktrees.
See docs/subplans/standard-modern-sal.md for the invocation.
"""
import argparse
import hashlib
import json
import os
import platform
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def source_pair(n):
    source = ["fn main() -> Int ! alloc\n"]
    expected = list(source)
    for i in range(n):
        original = (f"    unused_{i} = make()\n"
                    f"    used_{i} = make()\n"
                    f"    consume(used_{i})\n"
                    '    strdup("x") # café\n'
                    '    dict_has(d, "x")\n')
        fixed = (f"    make()\n    used_{i} = make()\n"
                 f"    consume(used_{i})\n"
                 '    d"x" # café\n'
                 '    ("x" in d)\n')
        source.append(original)
        expected.append(fixed)
    source.append("    0\n")
    expected.append("    0\n")
    return "".join(source).encode(), "".join(expected).encode()


def measure(binary, source, expected, work):
    path = work / "input.sal"
    rss = work / "rss.txt"
    path.write_bytes(source)
    started = time.perf_counter_ns()
    run = subprocess.run(
        ["/usr/bin/time", "-f", "%M %U %S", "-o", str(rss), str(binary), "fix", str(path)],
        capture_output=True, timeout=180, check=False,
    )
    elapsed = (time.perf_counter_ns() - started) / 1e6
    if run.returncode != 0:
        raise RuntimeError(f"{binary}: exit {run.returncode}: {run.stderr.decode(errors='replace')}")
    result = path.read_bytes()
    if expected is not None and result != expected:
        raise RuntimeError(f"{binary}: unexpected rewrite (sha256={hashlib.sha256(result).hexdigest()})")
    peak, user, system = rss.read_text().split()
    return {"ms": elapsed, "rss_kb": int(peak), "cpu_ms": (float(user) + float(system)) * 1000,
            "sha256": hashlib.sha256(result).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--before-rev", required=True)
    parser.add_argument("--after-rev", required=True)
    parser.add_argument("--runs", type=int, default=7)
    parser.add_argument("--sizes", type=int, nargs="+", default=[64, 256, 1024])
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if args.runs < 1 or any(n < 1 for n in args.sizes):
        parser.error("runs and sizes must be positive")
    binaries = {"before": args.before.resolve(), "after": args.after.resolve()}
    for binary in binaries.values():
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"not an executable: {binary}")
    if not Path("/usr/bin/time").is_file():
        parser.error("GNU time is required")
    report = {"machine": platform.platform(), "processor": platform.processor(),
              "revisions": {"before": args.before_rev, "after": args.after_rev},
              "binaries": {k: {"path": str(v), "sha256": hashlib.sha256(v.read_bytes()).hexdigest()}
                           for k, v in binaries.items()},
              "runs": args.runs, "cases": []}
    with tempfile.TemporaryDirectory(prefix="standard-bench-") as tmp:
        work = Path(tmp)
        for size in args.sizes:
            source, expected = source_pair(size)
            samples = {"before": [], "after": []}
            # Baseline must be the same rule set: compare optimization commits,
            # not a revision before MapMembership was introduced.
            for label, binary in binaries.items():
                measure(binary, source, expected, work)
            for i in range(args.runs):
                labels = ("before", "after") if i % 2 == 0 else ("after", "before")
                for label in labels:
                    samples[label].append(measure(binaries[label], source, expected, work))
            case = {"bindings": size * 2, "input_bytes": len(source), "samples": samples}
            for label, rows in samples.items():
                case[label] = {"median_ms": statistics.median(r["ms"] for r in rows),
                               "median_cpu_ms": statistics.median(r["cpu_ms"] for r in rows),
                               "median_rss_kb": statistics.median(r["rss_kb"] for r in rows),
                               "peak_rss_kb": max(r["rss_kb"] for r in rows)}
            case["time_ratio"] = case["after"]["median_ms"] / case["before"]["median_ms"]
            report["cases"].append(case)
            print(f"{size:5d} groups: {case['before']['median_ms']:.2f} -> "
                  f"{case['after']['median_ms']:.2f} ms; ratio {case['time_ratio']:.3f}")
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
