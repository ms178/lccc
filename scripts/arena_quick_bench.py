#!/usr/bin/env python3
"""Arena helper: fast paired timing of selected benchmark workloads.

Compiles the requested workloads with LCCC and the pinned reference
compilers, then runs each binary several times, interleaving the compilers
round by round (so a drift in machine load hits every arm equally) and
reporting the paired median ratio LCCC/reference.

Usage:
  arena_quick_bench.py --only switch_dispatch,sqlite_varint [--reps 9]
"""
from __future__ import annotations

import argparse
import json
import pathlib
import statistics
import subprocess
import sys
import tempfile

REPO = pathlib.Path(__file__).resolve().parent.parent
PROGRAMS = REPO / "tests" / "benchmark" / "programs"

# Per-workload extra flags, mirroring tests/benchmark/run_benchmarks.py.
EXTRA_FLAGS = {
    "arith_loop": ("-fwrapv",),
    "switch_dispatch": ("-fwrapv",),
    "loop_patterns": ("-fwrapv",),
    "ivsr_reverse_affine": ("-DPASSES=32768U", "-fno-wrapv"),
}


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def gcc_include(gcc: str) -> str | None:
    res = run([gcc, "-print-file-name=include"])
    if res.returncode != 0:
        return None
    inc = res.stdout.strip()
    return inc if inc and pathlib.Path(inc).is_dir() else None


def compile_one(src: pathlib.Path, cc: str, out: pathlib.Path, inc: str | None):
    cmd = [cc]
    if inc:
        cmd.append(f"-I{inc}")
    cmd += ["-O2", "-o", str(out), str(src)]
    cmd += list(EXTRA_FLAGS.get(src.stem, ()))
    res = run(cmd)
    return res, cmd


def time_run(binary: pathlib.Path, reps: int, timeout: float) -> float:
    import time

    best = None
    for _ in range(3):
        start = time.perf_counter()
        try:
            res = subprocess.run([str(binary)], capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            return float("inf")
        elapsed = time.perf_counter() - start
        best = elapsed if best is None else min(best, elapsed)
    return best


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", default=str(REPO / "target" / "fastbuild" / "lccc"))
    ap.add_argument("--gcc", default="gcc")
    ap.add_argument("--clang", default="clang")
    ap.add_argument("--only", default="")
    ap.add_argument("--reps", type=int, default=9)
    ap.add_argument("--work-dir", default="")
    ap.add_argument("--json", default="")
    args = ap.parse_args()

    inc = gcc_include(args.gcc)
    names = [n for n in args.only.split(",") if n]
    if not names:
        names = [
            "hot_web_loop", "switch_dispatch", "sqlite_varint", "percpu_ptr_walk",
            "lz4_compress_scaled", "expat_utf8_content", "binary_trees",
            "fannkuch", "mandelbrot", "lz4_compress", "tce_sum", "arith_loop",
            "qsort",
        ]

    results = {}
    with tempfile.TemporaryDirectory(dir=args.work_dir or None) as tmp:
        tmpdir = pathlib.Path(tmp)
        for name in names:
            src = PROGRAMS / f"{name}.c"
            if not src.is_file():
                print(f"{name}: MISSING SOURCE", flush=True)
                continue
            bins = {}
            ok = True
            for key, cc in (("lccc", args.lccc), ("gcc", args.gcc), ("clang", args.clang)):
                out = tmpdir / f"{name}_{key}"
                res, cmd = compile_one(src, cc, out, inc if key == "lccc" else None)
                if res.returncode != 0:
                    print(f"{name}/{key}: COMPILE FAILED: {res.stderr[:400]}", flush=True)
                    ok = False
                    break
                bins[key] = out
            if not ok:
                continue
            # correctness: every compiler must print the same digest
            outs = {}
            for key, b in bins.items():
                r = subprocess.run([str(b)], capture_output=True, text=True, timeout=300)
                outs[key] = r.stdout.strip()
            if len(set(outs.values())) != 1:
                print(f"{name}: OUTPUT MISMATCH {outs}", flush=True)
                continue
            samples = {k: [] for k in bins}
            for _ in range(args.reps):
                for key, b in bins.items():
                    samples[key].append(time_run(b, 1, 600))
            med = {k: statistics.median(v) for k, v in samples.items()}
            ratio_gcc = med["lccc"] / med["gcc"] if med["gcc"] else float("nan")
            ratio_clang = med["lccc"] / med["clang"] if med["clang"] else float("nan")
            results[name] = {
                "lccc": med["lccc"], "gcc": med["gcc"], "clang": med["clang"],
                "ratio_gcc": ratio_gcc, "ratio_clang": ratio_clang,
            }
            flag = "  <-- LOSER" if ratio_gcc > 1.0 and ratio_clang > 1.0 else ""
            print(
                f"{name:28s} lccc={med['lccc']*1000:9.2f}ms gcc={med['gcc']*1000:9.2f}ms "
                f"clang={med['clang']*1000:9.2f}ms  vs_gcc={ratio_gcc:.4f} vs_clang={ratio_clang:.4f}{flag}",
                flush=True,
            )
    if args.json:
        pathlib.Path(args.json).write_text(json.dumps(results, indent=2, sort_keys=True) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
