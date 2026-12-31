#!/usr/bin/env python3
"""Arena helper: instruction-mix census across the benchmark corpus.

For every workload, compiles it with LCCC and a reference compiler and counts
the static occurrences of each instruction mnemonic in each assembly file.
The per-mnemonic delta (LCCC minus reference) ranks the *shapes* of code the
two compilers emit differently, which is the signal for a systemic
codegen gap rather than a one-workload quirk.
"""
from __future__ import annotations

import argparse
import collections
import pathlib
import re
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
PROGRAMS = REPO / "tests" / "benchmark" / "programs"

EXTRA_FLAGS = {
    "arith_loop": ("-fwrapv",),
    "switch_dispatch": ("-fwrapv",),
    "loop_patterns": ("-fwrapv",),
    "ivsr_reverse_affine": ("-DPASSES=32768U", "-fno-wrapv"),
}

MNEMONIC = re.compile(r"^\s+([a-z][a-z0-9]*)\b")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def mix(path: pathlib.Path) -> collections.Counter:
    counts: collections.Counter = collections.Counter()
    for line in path.read_text(errors="replace").splitlines():
        m = MNEMONIC.match(line)
        if m:
            counts[m.group(1)] += 1
    return counts


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", required=True)
    ap.add_argument("--gcc", required=True)
    ap.add_argument("--work-dir", default="/tmp/arena_asm_mix")
    args = ap.parse_args()

    work = pathlib.Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    inc = run([args.gcc, "-print-file-name=include"]).stdout.strip()
    lccc_flags = ["-O2", "-march=x86-64-v3"]
    if inc and pathlib.Path(inc).is_dir():
        lccc_flags.append(f"-I{inc}")
    gcc_flags = ["-O2", "-march=x86-64-v3"]

    total_l: collections.Counter = collections.Counter()
    total_g: collections.Counter = collections.Counter()
    per_program = []
    for src in sorted(PROGRAMS.glob("*.c")):
        extra = list(EXTRA_FLAGS.get(src.stem, ()))
        mixes = {}
        ok = True
        for key, cc, flags in (("lccc", args.lccc, lccc_flags),
                               ("gcc", args.gcc, gcc_flags)):
            out = work / f"{src.stem}.{key}.s"
            res = run([cc, *flags, "-S", str(src), "-o", str(out), *extra])
            if res.returncode != 0 or not out.is_file():
                ok = False
                break
            mixes[key] = mix(out)
        if not ok:
            continue
        total_l.update(mixes["lccc"])
        total_g.update(mixes["gcc"])
        diff = mixes["lccc"] - mixes["gcc"]
        per_program.append((src.stem, diff))
        for m, n in diff.items():
            if n > 0:
                pass

    print(f"{'mnemonic':16} {'LCCC':>9} {'GCC':>9} {'delta':>9}")
    for m in sorted(set(total_l) | set(total_g),
                    key=lambda m: -(total_l[m] - total_g[m])):
        d = total_l[m] - total_g[m]
        if d > 0:
            print(f"{m:16} {total_l[m]:9} {total_g[m]:9} {d:+9}")
    print("\nTotals:", sum(total_l.values()), "LCCC vs", sum(total_g.values()), "GCC")
    return 0


if __name__ == "__main__":
    sys.exit(main())
