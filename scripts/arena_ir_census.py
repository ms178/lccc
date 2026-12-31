#!/usr/bin/env python3
"""Arena helper: paired Callgrind Ir census for the benchmark corpus.

Compiles every workload with LCCC and a reference compiler, runs each under
Callgrind, and reports the dynamic instruction count (`Ir`) for every
function.  The delta is the compiler-quality signal that wall-clock timing
alone hides: it counts work, not cache or branch behaviour.

Usage:
  arena_ir_census.py --lccc PATH --gcc PATH [--only a,b] [--out JSON]
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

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
    path = res.stdout.strip()
    return path if path and os.path.isdir(path) else None


def compile_one(cc: str, flags: list[str], src: pathlib.Path, out: pathlib.Path,
                extra: list[str]) -> bool:
    cmd = [cc, *flags, "-o", str(out), str(src), *extra]
    res = run(cmd)
    if res.returncode != 0 or not out.is_file():
        return False
    return True


def callgrind_ir(binary: pathlib.Path, out_file: pathlib.Path) -> dict[str, int]:
    cmd = ["valgrind", "--tool=callgrind", "--callgrind-out-file=" + str(out_file),
           str(binary)]
    res = run(cmd, timeout=1800)
    if res.returncode != 0 and not out_file.is_file():
        return {}
    per_fn: dict[str, int] = {}
    try:
        text = out_file.read_text(errors="replace")
    except OSError:
        return {}
    total = 0
    for line in text.splitlines():
        m = re.match(r"^(?:fn=\(\d+\)\s*)?(?:[\w.]+:)?(\w+)\s+(\d+)\s+(\d+)$", line)
        if not m:
            continue
        name, _cost, _line = m.group(1), m.group(2), m.group(3)
        if name == "PROGRAM":
            continue
    # Totals come from callgrind_annotate, which is more reliable.
    ann = run(["callgrind_annotate", "--threshold=100", str(out_file)])
    total = 0
    for line in ann.stdout.splitlines():
        m = re.match(r"^\s*([\d,]+)\s+\(\s*[\d.]+%\)\s+PROGRAM TOTALS", line)
        if m:
            total = int(m.group(1).replace(",", ""))
    return {"__total__": total}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", required=True)
    ap.add_argument("--gcc", required=True)
    ap.add_argument("--only", default="")
    ap.add_argument("--out", default="")
    ap.add_argument("--work-dir", default="/tmp/arena_ir_census")
    args = ap.parse_args()

    work = pathlib.Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    inc = gcc_include(args.gcc)
    lccc_flags = ["-O2", "-march=x86-64-v3"] + ([f"-I{inc}"] if inc else [])
    gcc_flags = ["-O2", "-march=x86-64-v3"]

    wanted = {n for n in args.only.split(",") if n}
    results = []
    for src in sorted(PROGRAMS.glob("*.c")):
        name = src.stem
        if wanted and name not in wanted:
            continue
        extra = list(EXTRA_FLAGS.get(name, ()))
        row: dict[str, object] = {"name": name}
        for key, cc, flags in (("lccc", args.lccc, lccc_flags),
                               ("gcc", args.gcc, gcc_flags)):
            binary = work / f"{name}.{key}"
            if not compile_one(cc, flags, src, binary, extra):
                row[key] = None
                row[key + "_error"] = "compile failed"
                continue
            out = work / f"{name}.{key}.cg"
            data = callgrind_ir(binary, out)
            row[key] = data.get("__total__", 0)
            binary.unlink(missing_ok=True)
            out.unlink(missing_ok=True)
        l, g = row.get("lccc"), row.get("gcc")
        if isinstance(l, int) and isinstance(g, int) and l and g:
            row["ratio"] = round(l / g, 4)
        results.append(row)
        print(f"{name:32} lccc={row.get('lccc')} gcc={row.get('gcc')} "
              f"ratio={row.get('ratio')}", flush=True)

    if args.out:
        pathlib.Path(args.out).write_text(json.dumps(results, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
