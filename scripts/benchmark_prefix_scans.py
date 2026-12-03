#!/usr/bin/env python3
"""Measured integer scans: identical GCC driver, separate kernel TUs, no LTO.

Default delivery mode requires GCC 16.2, Clang 23.1.6, and ICX 2026.2.
--local-gcc-only explicitly labels preliminary local tuning, never substitutes
another Clang/ICX version. Same-binary pass ablation is NOT a pre-PR comparison.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import statistics
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
KERNELS = ROOT / "tests/regression/vectorize_prefix_scan.c"
DRIVER = ROOT / "tests/benchmark/programs/prefix_scan_runtime.c"
CASES = ["add-u32", "xor-u32", "add-u16", "add-i16", "exclusive-add-u32"]


def run(command: list[str], env: dict[str, str] | None = None) -> str:
    p = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=180)
    if p.returncode or re.search(r"\bwarning:", p.stderr, re.IGNORECASE):
        raise RuntimeError(f"{command!r}: exit={p.returncode}\n{p.stdout}\n{p.stderr}")
    return p.stdout


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=str(ROOT / "target/fastbuild/lccc"))
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--clang")
    ap.add_argument("--icx")
    ap.add_argument("--local-gcc-only", action="store_true")
    ap.add_argument("--isa", choices=("sse2", "avx2"), default="avx2")
    ap.add_argument("--sizes", default="16,64,1024,16384")
    ap.add_argument("--pairs", type=int, default=9)
    ap.add_argument("--min-seconds", type=float, default=0.1)
    ap.add_argument("--output", required=True, type=Path)
    args = ap.parse_args()
    if not args.local_gcc_only and not (args.clang and args.icx):
        ap.error("delivery measurements require exact --clang and --icx; local tuning needs --local-gcc-only")
    if args.local_gcc_only and (args.clang or args.icx):
        ap.error("local-only mode cannot name partial vendor comparators")
    if args.pairs < 3 or not 0.02 <= args.min_seconds <= 10:
        ap.error("at least three pairs and 0.02..10 seconds per sample required")
    sizes = [int(n) for n in args.sizes.split(",")]
    if not sizes or any(n < 1 or n > 8388608 for n in sizes):
        ap.error("sizes must be positive and at most 8388608")
    if run([args.gcc, "-dumpfullversion"]).strip() != "16.2.0":
        raise ValueError("GCC 16.2.0 required")
    if args.clang and run([args.clang, "-dumpversion"]).strip() != "23.1.6":
        raise ValueError("exact Clang 23.1.6 required")
    if args.icx and not re.search(r"\b2026\.2(?:\.\d+)?\b", run([args.icx, "--version"])):
        raise ValueError("ICX 2026.2 required")
    compilers = {"lccc": args.compiler, "ablated": args.compiler, "gcc": args.gcc}
    if not args.local_gcc_only:
        compilers |= {"clang": args.clang, "icx": args.icx}
    allowed = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else []
    if allowed:
        os.sched_setaffinity(0, {allowed[0]})
    cpu = Path("/proc/cpuinfo").read_text() if Path("/proc/cpuinfo").exists() else ""
    report = {
        "scope": "preliminary local GCC-only tuning" if args.local_gcc_only else "exact three-vendor synthetic workload comparison",
        "method": "same GCC driver object, separate kernel TUs, no LTO; in-process monotonic time; rotated/reversed order",
        "baseline": "same LCCC binary with only prefix_scan disabled, NOT a pre-PR binary",
        "pairs": args.pairs, "minimum_calibration_seconds": args.min_seconds,
        "isa": args.isa, "affinity_cpu": allowed[0] if allowed else None,
        "host": {"platform": platform.platform(), "cpu": next((s.split(":", 1)[1].strip() for s in cpu.splitlines() if s.startswith("model name")), "unknown")},
        "versions": {name: run([cc, "--version"]).splitlines()[0] for name, cc in compilers.items()},
        "source_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in [KERNELS, DRIVER]},
        "command": sys.argv, "results": {},
    }
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CCC_", "LCCC_"))}
    flags = ["-O2", "-fno-strict-aliasing", "-fno-lto", "-Wall", "-Wextra", "-Werror"]
    flags += ["-march=x86-64-v3"] if args.isa == "avx2" else ["-march=x86-64", "-mno-avx", "-mno-sse4.1"]
    report["kernel_flags"] = flags
    with tempfile.TemporaryDirectory(prefix="lccc-scan-timing-") as td:
        tmp = Path(td)
        driver = tmp / "driver.o"
        run([args.gcc, "-O2", "-fno-lto", "-Wall", "-Wextra", "-Werror", "-c", str(DRIVER), "-o", str(driver)], env)
        binaries = {}
        for name, cc in compilers.items():
            obj, binary = tmp / f"{name}.o", tmp / name
            settings = env | ({"CCC_DISABLE_PASSES": "prefix_scan"} if name == "ablated" else {})
            run([cc, *flags, "-DPREFIX_SCAN_KERNELS_ONLY", "-c", str(KERNELS), "-o", str(obj)], settings)
            run([args.gcc, "-fno-lto", str(driver), str(obj), "-o", str(binary)], env)
            binaries[name] = str(binary)
        def sample(name: str, case: int, n: int, rounds: int) -> tuple[float, str]:
            fields = run([binaries[name], str(case), str(n), str(rounds)], env).split()
            if len(fields) != 2 or not re.fullmatch(r"[0-9a-f]{16}", fields[1]):
                raise ValueError(f"malformed timing output: {fields}")
            seconds = float(fields[0])
            if seconds <= 0:
                raise ValueError("timer did not advance")
            return seconds, fields[1]
        for case, case_name in enumerate(CASES):
            for n in sizes:
                rounds = max(1024, 1048576 // n)
                # Calibrate the FASTEST implementation, not just the scalar
                # baseline. All compared samples then use the SAME work count.
                for _ in range(6):
                    probes = {name: sample(name, case, n, rounds) for name in binaries}
                    if len({checksum for _, checksum in probes.values()}) != 1:
                        raise ValueError(f"{case_name}/{n}: calibration checksum disagreement {probes}")
                    fastest = min(s for s, _ in probes.values())
                    if fastest >= args.min_seconds:
                        break
                    rounds = int(rounds * args.min_seconds / fastest * 1.15) + 1
                else:
                    raise ValueError("calibration failed to produce long-enough samples")
                expected = next(iter(probes.values()))[1]
                times = {name: [] for name in binaries}
                names = list(binaries)
                for pair in range(args.pairs):
                    order = names[pair % len(names):] + names[:pair % len(names)]
                    if pair % 2:
                        order.reverse()
                    for name in order:
                        seconds, checksum = sample(name, case, n, rounds)
                        if checksum != expected:
                            raise ValueError(f"{case_name}/{n}: unstable/wrong checksum {name}")
                        times[name].append(seconds)
                medians = {name: statistics.median(ts) for name, ts in times.items()}
                key = f"{case_name}/{n}"
                report["results"][key] = {"elements": n, "rounds": rounds, "checksum": expected,
                    "samples_s": times, "median_s": medians,
                    "median_ns_per_element": {name: s * 1e9 / (rounds * n) for name, s in medians.items()},
                    "over_lccc": {name: s / medians["lccc"] for name, s in medians.items() if name != "lccc"},
                    "short_sample_warning": min(min(ts) for ts in times.values()) < args.min_seconds * 0.8}
                print(key, report["results"][key]["over_lccc"], flush=True)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    if os.environ.get("GITHUB_ACTIONS") == "true":
        summary = {k: report[k] for k in ["scope", "method", "baseline", "versions", "host", "isa", "affinity_cpu", "pairs"]}
        summary["results"] = {key: {k: row[k] for k in ["rounds", "checksum", "median_ns_per_element", "over_lccc", "short_sample_warning"]} for key, row in report["results"].items()}
        message = json.dumps(summary, separators=(",", ":")).replace("%", "%25").replace("\n", "%0A").replace("\r", "%0D")
        print(f"::notice title=Prefix scan paired timings::{message}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
