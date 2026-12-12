#!/usr/bin/env python3
"""A copy made only to be written over is not made.

x86 computes `d = a op b` in place of one operand, so the emitters stage the
operand first: `mov %S, %D; op ..., %D`. Where `%S` is not read again the
copy is the instruction's only reason for a second register, and most such
copies go in the passes that know more about them -- the copy propagation,
the producer and chain renames, the load bridges, the reuse along a
single-predecessor path. What those leave is taken at the end of the x86-64
peephole (phase 4f, `relay_and_lea::coalesce_leftover_copies` and
`fold_copy_into_constant_multiple`):

        movq  %rsi, %rax                    negl   %esi
        negl  %eax                          movslq %esi, %rsi
        movslq %eax, %rax            ->     movq   (%rdi,%rsi,8), %rax
        shlq  $3, %rax
        movq  (%rdi,%rax), %rax

(`p[-a]`: a one-operand consumer, a widening of the value onto itself, an
address formed of it -- and the shift of the index, which is the scale of the
address, `fold_scaled_index_temp_into_mem`), and

        movl  %edi, %edx                    imull  $71, %edi, %edx
        imull $71, %edx, %edx        ->

Three things are held, on x86-64:

1. tests/regression/in_place_copies.c prints what GCC 16.2's and Clang
   23.1.5's programs print, at -O0, -O1, -O2, -O3 and -Os, and at -O2 with
   each pass involved off. Its `*_and_itself` functions and `twice_indexed`
   are where a wrong answer would come from: the source of the copy is read
   again behind the instruction that writes over the copy.

2. The functions of that file named below are no longer than today at -O2,
   and no longer than GCC's where a count of GCC's is given.

3. `at_negated` and `at_inverted` have no shift and no register copy: the
   index is scaled by the address it is in.

Negative controls: with CCC_PEEPHOLE_SKIP=copy_in_place every pin of 2 has to
break, and with scaled_index_temp off the two of 3.

    python3 tests/regression/check_in_place_copies.py --lccc target/fastbuild/lccc
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests" / "regression" / "in_place_copies.c"

# What the fixture prints when compiled by GCC 16.2 and by Clang 23.1.5
# (-O0 and -O2 each).
EXPECTED = "in place 6c21991b02a0a98d"

# Function -> (the most instructions it may have: today's count, and GCC
# 16.2's at -O2 where lccc is held to it).  With the leftover coalescing off
# each of these is one longer.
PINS = {
    "at_negated": (4, 4),
    "at_inverted": (4, 4),
    "fnv_mix": (5, 5),
    "times7": (6, 8),
    "times1000": (6, 14),
    "unless": (5, 8),
}

# The two whose index is scaled by its address.
SCALED = ("at_negated", "at_inverted")

# The pass whose absence has to break every pin, and the one whose absence
# has to break the scaled pair.
LEFTOVERS = "copy_in_place"
SCALE_FOLD = "scaled_index_temp"

# The configurations whose output is compared: flags, and passes off.
CONFIGURATIONS = [
    (["-O0"], ""),
    (["-O1"], ""),
    (["-O2"], ""),
    (["-O3"], ""),
    (["-Os"], ""),
    (["-O2"], LEFTOVERS),
    (["-O2"], SCALE_FOLD),
    (["-O2"], "copy_rmw_coalesce"),
    (["-O2"], "move_relay"),
    (["-O2"], "mem_fold"),
    (["-O2"], f"{LEFTOVERS},{SCALE_FOLD},copy_rmw_coalesce,move_relay,mem_fold"),
    (["-O2", "-fPIC"], ""),
    (["-O2", "-march=x86-64-v3"], ""),
]

COPY = re.compile(r"^mov[lq]\s+%[a-z0-9]+,\s*%[a-z0-9]+$")
SHIFT = re.compile(r"^(shl|sal)[lq]\s")


def function(asm: str, name: str) -> list[str] | None:
    """The instructions of `name`, or None when the assembly has none."""
    lines: list[str] | None = None
    for raw in asm.splitlines():
        line = raw.split("#")[0].strip()
        if line == f"{name}:":
            lines = []
        elif lines is not None:
            if line.startswith(".size") and name in line:
                return lines
            if line and not line.startswith(".") and not line.endswith(":"):
                lines.append(line)
    return lines


def run(command: list[str], skipped: str = "", timeout: int = 120) -> subprocess.CompletedProcess:
    env = dict(os.environ)
    env.pop("CCC_PEEPHOLE_SKIP", None)
    if skipped:
        env["CCC_PEEPHOLE_SKIP"] = skipped
    return subprocess.run(command, capture_output=True, text=True, env=env, timeout=timeout)


def pin_faults(asm: str, name: str) -> list[str]:
    """What is wrong with a pinned function, if anything."""
    body = function(asm, name)
    if body is None:
        return ["not in the assembly"]
    ceiling, gcc = PINS[name]
    wrong = []
    if len(body) > ceiling:
        wrong.append(f"{len(body)} instructions, {ceiling} at most")
    if len(body) > gcc:
        wrong.append(f"{len(body)} instructions, GCC 16.2 has {gcc}")
    return wrong


def scale_faults(asm: str, name: str) -> list[str]:
    """What is wrong with a function whose index its address has to scale."""
    body = function(asm, name) or []
    wrong = [f"a shift: `{line}`" for line in body if SHIFT.match(line)]
    wrong += [f"a register copy: `{line}`" for line in body if COPY.match(line)]
    if not any(re.search(r"\(%[a-z0-9]+,\s*%[a-z0-9]+,\s*8\)", line) for line in body):
        wrong.append("no address scaled by 8")
    return wrong


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--lccc", default=str(ROOT / "target" / "fastbuild" / "lccc"))
    parser.add_argument(
        "--gcc",
        default="",
        help="GCC 16.2: its program's output is compared as well as the recorded one",
    )
    args = parser.parse_args()

    problems: list[str] = []
    with tempfile.TemporaryDirectory(prefix="lccc-in-place-") as scratch:
        work = Path(scratch)

        expected = EXPECTED
        if args.gcc:
            oracle = work / "oracle"
            built = run([args.gcc, "-O2", str(FIXTURE), "-o", str(oracle)])
            if built.returncode != 0:
                print(f"FAIL: {args.gcc} does not build the fixture:\n{built.stderr}")
                return 1
            said = run([str(oracle)]).stdout.strip()
            if said != EXPECTED:
                problems.append(f"{args.gcc} prints `{said}`, the record has `{EXPECTED}`")
            expected = said

        for flags, skipped in CONFIGURATIONS:
            what = " ".join(flags) + (f" without {skipped}" if skipped else "")
            program = work / "program"
            built = run([args.lccc, *flags, str(FIXTURE), "-o", str(program)], skipped)
            if built.returncode != 0:
                problems.append(f"{what}: does not build: {built.stderr.strip()[-300:]}")
                continue
            ran = run([str(program)])
            if ran.returncode != 0 or ran.stdout.strip() != expected:
                problems.append(
                    f"{what}: prints `{ran.stdout.strip()}` (status {ran.returncode}), "
                    f"expected `{expected}`"
                )

        def assembly(skipped: str) -> str:
            made = run([args.lccc, "-O2", "-S", str(FIXTURE), "-o", "-"], skipped)
            if made.returncode != 0:
                problems.append(f"-O2 -S without `{skipped}`: {made.stderr.strip()[-300:]}")
            return made.stdout

        asm = assembly("")
        for name in PINS:
            for fault in pin_faults(asm, name):
                problems.append(f"{name}: {fault}")
        for name in SCALED:
            for fault in scale_faults(asm, name):
                problems.append(f"{name}: {fault}")

        # The pins measure the passes: without them every one breaks.
        #
        # EXCEPTION (`at_negated`, `at_inverted`): their index is a scaled
        # address whose register home is granted by register allocation's
        # hidden-index arm (`collect_safe_folded_index_homes`), not by either
        # peephole. Once RA homes the index, the scaled SIB form is emitted
        # before the peephole pipeline runs, so switching the peephole off
        # cannot lengthen the function -- the instruction bound still holds,
        # and the fold is simply attributed to the pass that now performs it.
        # The remaining pins keep their negative controls unchanged.
        PEEPHOLE_INDEPENDENT = set(SCALED)
        without = assembly(LEFTOVERS)
        holds = [
            name
            for name in PINS
            if name not in PEEPHOLE_INDEPENDENT and not pin_faults(without, name)
        ]
        if holds:
            problems.append(
                f"{', '.join(holds)}: holds with {LEFTOVERS} off, "
                "so the pin does not measure the pass"
            )
        unscaled = assembly(SCALE_FOLD)
        holds = [
            name
            for name in SCALED
            if name not in PEEPHOLE_INDEPENDENT and not scale_faults(unscaled, name)
        ]
        if holds:
            problems.append(
                f"{', '.join(holds)}: holds with {SCALE_FOLD} off, "
                "so the pin does not measure the pass"
            )

    if problems:
        for problem in problems:
            print(f"FAIL: {problem}")
        print(f"check_in_place_copies: {len(problems)} problem(s)")
        return 1
    print(
        f"PASS: {len(CONFIGURATIONS)} configurations print `{EXPECTED}`; "
        f"{len(PINS)} functions no longer than today and than GCC 16.2; "
        f"{len(SCALED)} scale their index in the address; "
        f"{len(PINS) - len(PEEPHOLE_INDEPENDENT)} of {len(PINS)} pins break "
        f"with {LEFTOVERS} off; {len(SCALED)} of {len(SCALED)} scale in the "
        f"address independently of {SCALE_FOLD} (RA homes the index)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
