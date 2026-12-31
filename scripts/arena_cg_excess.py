#!/usr/bin/env python3
"""Arena helper: per-workload Callgrind A/B that names the excess instructions.

For one workload, compiles it with two compilers, runs both under Callgrind
with `--dump-instr=yes`, and reports:

* the total dynamic instruction count of each binary,
* the per-address excess of the first binary over the second, resolved to the
  disassembled instruction at that address.

The excess list is the actionable signal: it names the exact instruction the
losing compiler spends work on that the winner does not.
"""
from __future__ import annotations

import argparse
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


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def gcc_include(gcc: str) -> str | None:
    res = run([gcc, "-print-file-name=include"])
    path = res.stdout.strip()
    return path if path and pathlib.Path(path).is_dir() else None


def compile_one(cc: str, flags: list[str], src: pathlib.Path, out: pathlib.Path,
                extra: list[str]) -> bool:
    res = run([cc, *flags, "-o", str(out), str(src), *extra])
    return res.returncode == 0 and out.is_file()


def parse_cg(path: pathlib.Path, want: str) -> tuple[dict[int, int], dict[str, int]]:
    names: dict[str, str] = {}
    counts: dict[int, int] = {}
    per_fn: dict[str, int] = {}
    current = ""
    base = 0
    for raw in path.open(errors="replace"):
        line = raw.rstrip("\n")
        if line.startswith(("fl=", "fi=", "fe=", "ob=", "cob=", "cfn=", "cfl=",
                            "cfi=", "calls=", "jump=", "jcnd=")):
            m = re.match(r"^\((\d+)\)\s*(.*)$", line[4:])
            if m and m.group(2):
                names[m.group(1)] = m.group(2)
            continue
        if line.startswith("fn="):
            m = re.match(r"^\((\d+)\)\s*(.*)$", line[3:])
            if m:
                if m.group(2):
                    names[m.group(1)] = m.group(2)
                current = names.get(m.group(1), "")
            else:
                current = line[3:]
            base = 0
            continue
        m = re.match(r"^(0x[0-9a-f]+|\+\d+|-\d+|\*)\s+(\d+)(?:\s+(\d+))?$", line)
        if not m or not current:
            continue
        addr = m.group(1)
        if addr.startswith("0x"):
            base = int(addr, 16)
        elif addr != "*":
            base += int(addr)
        cost = int(m.group(3)) if m.group(3) is not None else int(m.group(2))
        per_fn[current] = per_fn.get(current, 0) + cost
        if current == want:
            counts[base] = counts.get(base, 0) + cost
    return counts, per_fn


def disasm(binary: pathlib.Path) -> dict[int, str]:
    out = run(["objdump", "-d", "--no-show-raw-insn", str(binary)]).stdout
    table: dict[int, str] = {}
    for line in out.splitlines():
        head, _, rest = line.partition(":")
        head = head.strip()
        if not head or not all(c in "0123456789abcdefABCDEF" for c in head):
            continue
        try:
            table[int(head, 16)] = rest.strip()
        except ValueError:
            continue
    return table


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", required=True)
    ap.add_argument("--gcc", required=True)
    ap.add_argument("--workload", required=True)
    ap.add_argument("--top", type=int, default=18)
    ap.add_argument("--work-dir", default="/tmp/arena_cg_ab")
    args = ap.parse_args()

    src = PROGRAMS / f"{args.workload}.c"
    if not src.is_file():
        print("no such workload:", src)
        return 1
    work = pathlib.Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    inc = gcc_include(args.gcc)
    extra = list(EXTRA_FLAGS.get(args.workload, ()))
    lccc_flags = ["-O2", "-march=x86-64-v3"] + ([f"-I{inc}"] if inc else [])
    gcc_flags = ["-O2", "-march=x86-64-v3"]

    built = {}
    for key, cc, flags in (("lccc", args.lccc, lccc_flags),
                           ("gcc", args.gcc, gcc_flags)):
        binary = work / f"{args.workload}.{key}"
        if not compile_one(cc, flags, src, binary, extra):
            print(f"{key}: compile failed")
            return 1
        out = work / f"{args.workload}.{key}.cg"
        run(["valgrind", "--tool=callgrind", "--dump-instr=yes",
             f"--callgrind-out-file={out}", str(binary)], timeout=3600)
        counts, per_fn = parse_cg(out, "main")
        table = disasm(binary)
        built[key] = (counts, per_fn, table, sum(counts.values()))
        print(f"{key}: main Ir = {built[key][3]:,}")
        print(f"    per-function: " + ", ".join(
            f"{n}={v:,}" for n, v in sorted(per_fn.items(), key=lambda kv: -kv[1])[:6]))

    lc, _, lt, ltot = built["lccc"]
    gc, _, gt, gtot = built["gcc"]
    print(f"\nratio lccc/gcc (main) = {ltot / gtot:.4f}")
    print("\nLCCC instructions with the largest excess over GCC:")
    rows = []
    for addr, n in lc.items():
        other = gc.get(addr, 0)
        if n - other > 0:
            rows.append((n - other, addr, n, other, lt.get(addr, "?")))
    rows.sort(reverse=True)
    for excess, addr, n, other, text in rows[:args.top]:
        print(f"  +{excess:>12,}  0x{addr:x}: lccc={n:,} gcc={other:,}  {text}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
