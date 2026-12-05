#!/usr/bin/env python3
"""Static codegen report for the LLVM missed-optimization corpus.

Compiles ``cases.c`` with lccc, GCC and Clang, and prints, per function, the
instruction count each compiler needs and lccc's deficit.  This is the local
replacement for the Compiler Explorer loop (godbolt.org is not reachable from
this environment, and the oracle in ``scripts/codegen_oracle.py`` is built on
it); it measures exactly the quantity that campaign cares about -- "is lccc
behind the best oracle on this shape, and by how much" -- with no network.

It is a *report*.  It exits 0 when it can measure, 2 when a compiler is
missing; it does not gate, because a row being behind is a finding, not a
regression.  Fixing a row means a `bit_idioms` matcher plus its own unit test
(see ``passes::bit_idioms::mask_interval_tests``); this script only says which
row to look at next.

Honest accounting, learned the hard way: instruction counts on a 3-instruction
function are dominated by prologue and encodings.  Every count here is taken
from the function body only, with directives, labels and comments removed, and
the report shows the bodies too so a claimed win can be checked by eye.  A
count that agrees with GCC on a shape lccc does *not* fold is usually the
prologue, not the fold -- read the body.

Usage::

    tests/llvm-missed-optimizations/check_codegen.py            # whole corpus
    tests/llvm-missed-optimizations/check_codegen.py utf8_src   # one function
    tests/llvm-missed-optimizations/check_codegen.py --bodies   # print bodies
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
CASES = HERE / "cases.c"
DEFAULT_FLAGS = ["-O2", "-march=x86-64-v3", "-fwrapv"]

# A directive, an assembler comment, or a compiler-internal marker block.
NOISE = re.compile(r"^\s*(\.|#|;|$)")
LABEL = re.compile(r"^[A-Za-z_.$][\w.$]*:")


def _find(names: list[str]) -> str | None:
    for name in names:
        found = shutil.which(name)
        if found:
            return found
    return None


def _compilers(lccc: str | None) -> dict[str, list[str]]:
    gcc = _find(["gcc-16", "gcc", "cc"])
    clang = _find(["clang-23", "clang"])
    found: dict[str, list[str]] = {}
    if lccc:
        found["lccc"] = [lccc]
    if gcc:
        found["gcc"] = [gcc]
    if clang:
        found["clang"] = [clang]
    return found


def _bodies(text: str) -> dict[str, list[str]]:
    """Function name -> every instruction of the function, in order.

    A function runs from its label to the next function label (``.L`` labels
    are internal), so out-of-line blocks, tail-call stubs and cold paths that a
    compiler placed after the first ``ret`` are all counted.  That matters: GCC
    and Clang routinely place a call site after a ``ret``, and a counter that
    stopped at the first ``ret`` would report lccc's inline placement as a
    deficit that does not exist.
    """
    out: dict[str, list[str]] = {}
    current: list[str] | None = None
    for line in text.splitlines():
        if LABEL.match(line):
            name = line.split(":", 1)[0]
            if not name.startswith(".L"):
                current = out.setdefault(name, [])
            continue
        if current is None or NOISE.match(line):
            continue
        current.append(line.split("#", 1)[0].strip())
    for name, body in out.items():
        out[name] = [line for line in body if line]
    return out


def _compile(cmd: list[str], flags: list[str], gcc_include: str | None) -> str | None:
    argv = cmd + flags + ["-S", "-o", "-", str(CASES)]
    if gcc_include and "lccc" in cmd[0]:
        argv.insert(3, f"-I{gcc_include}")
    try:
        proc = subprocess.run(argv, capture_output=True, text=True, timeout=180)
    except (OSError, subprocess.TimeoutExpired) as exc:
        print(f"{cmd[0]}: {exc}", file=sys.stderr)
        return None
    if proc.returncode != 0:
        print(f"{cmd[0]}: exit {proc.returncode}\n{proc.stderr[:2000]}", file=sys.stderr)
        return None
    return proc.stdout


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("functions", nargs="*", help="only these functions")
    ap.add_argument("--local", default="target/fastbuild/lccc")
    ap.add_argument("--flags", default=" ".join(DEFAULT_FLAGS))
    ap.add_argument("--bodies", action="store_true", help="print every body")
    # `functions` is a `nargs="*"` positional sitting before several optionals,
    # which plain `parse_args` cannot intersperse: on CPython 3.12.3 (the hosted
    # runner) `check_codegen.py utf8_src --local BIN` makes the positional
    # swallow nothing and then rejects `--local` as unrecognised, and
    # `... --local BIN utf8_src` starves the positional entirely. Every other
    # tool in this repo uses `parse_intermixed_args` for this shape, and
    # `tests/corpus/test_callgrind_contracts.py` pins that (it flagged this
    # file on the PR). No subparsers here, so the remedy is safe.
    args = ap.parse_intermixed_args(argv)

    local = args.local
    if not Path(local).exists():
        local = shutil.which("lccc") or ""
    compilers = _compilers(local or None)
    if not compilers:
        print("no compiler found", file=sys.stderr)
        return 2

    gcc_include = None
    gcc = compilers.get("gcc")
    if gcc:
        proc = subprocess.run(
            [gcc[0], "-print-file-name=include"], capture_output=True, text=True
        )
        if proc.returncode == 0:
            gcc_include = proc.stdout.strip()

    flags = args.flags.split()
    bodies: dict[str, dict[str, list[str]]] = {}
    for name, cmd in compilers.items():
        text = _compile(cmd, flags, gcc_include)
        if text is None:
            continue
        bodies[name] = _bodies(text)
    if "lccc" not in bodies:
        print("lccc produced no output", file=sys.stderr)
        return 2

    funcs = args.functions or list(bodies["lccc"])
    order = list(compilers)
    width = max(len(f) for f in funcs) if funcs else 8
    print(f"{'function':<{width}}  " + "  ".join(f"{n:>5}" for n in order) + "   gap")
    worst = []
    for func in funcs:
        counts = []
        for name in order:
            body = bodies.get(name, {}).get(func)
            counts.append(len(body) if body is not None else None)
        mine = counts[order.index("lccc")]
        others = [c for n, c in zip(order, counts) if n != "lccc" and c is not None]
        best = min(others) if others else None
        gap = (mine - best) if (mine is not None and best is not None) else None
        shown = "  ".join(f"{c:>5}" if c is not None else f"{'-':>5}" for c in counts)
        flag = "" if gap is None or gap <= 0 else f"  +{gap}"
        print(f"{func:<{width}}  {shown}{flag}")
        if gap is not None and gap > 0:
            worst.append((gap, func))
        if args.bodies:
            for name in order:
                body = bodies.get(name, {}).get(func)
                if body:
                    print(f"  -- {name}")
                    for line in body:
                        print(f"     {line}")
            print()

    if worst:
        worst.sort(reverse=True)
        print("\nbehind the best oracle (worst first): "
              + ", ".join(f"{f} +{g}" for g, f in worst))
    else:
        print("\nno function behind the best oracle")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
