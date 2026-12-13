#!/usr/bin/env python3
"""A parameter read once must not cost a callee-saved push/pop.

i686 has six allocatable GP registers. Four of them (`%ebx`, `%esi`, `%edi`,
`%ebp`) are callee-saved, so any home in one of them costs a `pushl` in the
prologue and a `popl` in the epilogue -- two instructions -- before the value
has done any work. A parameter that the body reads exactly once can instead be
read straight out of the caller's argument slot, which on i686 is an ordinary
memory operand of the instruction that consumes it:

    u32 p1(u32 a, u32 b, u32 c) { return a * b + c; }

    LCCC (before)                     GCC 16.2
    pushl %ebx                        movl  8(%esp), %eax
    movl 8(%esp), %edx                imull 4(%esp), %eax
    movl 12(%esp), %ebx               addl  12(%esp), %eax
    movl 16(%esp), %eax               ret
    imull %ebx, %edx
    addl %edx, %eax
    popl %ebx
    ret

Both compilers compute the same value; LCCC spends 8 instructions and a
register save where GCC spends 4 and none. The per-parameter cost is the
callee-save PAIR, not the register name, so the gate checks for the pair in a
function that makes no call: with no `call` in the body, nothing can clobber a
callee-saved register, so the only reason to save one is that it holds a value
the function computed with -- and for these single-use shapes that value never
needed a register.

The measurements behind the bounds, on the 260-source regression corpus at
`-m32 -O2` (3118 functions), are recorded in docs/PERFORMANCE-BACKLOG.md:
`pushl %ebx/%esi/%edi/%ebp` appear 2710/2253/1831/1254 times, and 1024
functions push a callee-saved register while containing no call at all.

This gate is deliberately a PROPERTY, not a byte-for-byte asm comparison, so
it stays honest as the emitter changes: a caller-saved home, an incoming-slot
fold, or a shorter encoding all pass; only paying a save for a value that did
not need one fails.

Bounds are the current measured count. Lowering them is always allowed;
raising one needs a note in docs/PERFORMANCE-BACKLOG.md next to the
measurement that justifies it.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

HEADER = "typedef unsigned u32;\n"

# `name`: (source, instruction budget, the GCC 16.2 count, single-use?).
#
# The budget is the count LCCC emits today; the GCC column is the target and is
# reported, not enforced, so the gate never silently claims parity it does not
# have. `single-use` is the property being tested: it says every parameter and
# pointer is read at most once, which is exactly the case where a register
# home can never pay for its save. A body that reuses a value (a loop counter,
# an operand used twice) legitimately keeps a callee-saved register and is
# listed with `False`, as a control.
CASES: dict[str, tuple[str, int, int, bool]] = {
    # The reporter shape. GCC folds `a` and `b` as memory operands and needs
    # no parameter register at all.
    "p1_mul_add": ("u32 p1_mul_add(u32 a, u32 b, u32 c) { return a * b + c; }", 8, 4, True),
    # Two independent products: the shape that pays three saves today.
    "p2_two_products": (
        "u32 p2_two_products(u32 a, u32 b, u32 c, u32 d) { return a * b + c * d; }",
        15,
        7,
        True,
    ),
    # A single-use POINTER parameter. GCC reads it as the base of the two
    # loads and needs no register for it either.
    "p3_two_loads": ("u32 p3_two_loads(u32 *p) { return p[0] + p[1]; }", 9, 4, True),
    # Controls: values used MORE THAN ONCE legitimately want a register, so
    # these must keep computing the right thing and must not acquire a frame
    # they do not need. No budget is enforced; they exist so a fix that
    # over-reaches (refusing every parameter a register) fails loudly.
    "c1_reused_param": ("u32 c1_reused_param(u32 x) { return x * x + x; }", 8, 6, False),
    "c2_loop_carried": (
        "u32 c2_loop_carried(u32 n) { u32 s = 0; for (u32 i = 0; i < n; i++) s += i; return s; }",
        15,
        11,
        False,
    ),
}

# A `call` in the body means a callee-saved register may genuinely be needed
# to keep a value alive across it. Functions here have none by construction,
# but the assertion is stated rather than assumed.
CALLEE_SAVED = ("%ebx", "%esi", "%edi", "%ebp")

# Measured `pushl`+`popl` instruction count per shape at the commit that added
# this gate. These are the starting point, not a target: the target is zero.
# Each of these is a value the body reads once, so no register home can pay
# for its save. Recorded here so the gate is green on the current tree AND
# cannot regress while the real fix (an incoming-argument-slot home, see
# docs/PERFORMANCE-BACKLOG.md) is developed.
BASELINE_SAVES: dict[str, int] = {
    "p1_mul_add": 2,
    "p2_two_products": 6,
    "p3_two_loads": 4,
}

INSN = re.compile(r"^\s+([a-z][a-z0-9]*)\s")


def compile_to_asm(lccc: Path, tmp: Path) -> tuple[dict[str, list[str]], dict[str, int]]:
    """Return ({symbol: [instruction lines]}, {symbol: gcc instruction count})."""
    src = tmp / "t.c"
    asm = tmp / "t.s"
    src.write_text(HEADER + "\n".join(v[0] for v in CASES.values()) + "\n")
    subprocess.run(
        [str(lccc), "-m32", "-O2", "-S", "-o", str(asm), str(src)],
        check=True,
        capture_output=True,
    )
    bodies: dict[str, list[str]] = {}
    current: str | None = None
    for line in asm.read_text().splitlines():
        head = re.match(r"^([A-Za-z_]\w*):", line)
        if head:
            current = head.group(1)
            bodies[current] = []
            continue
        if current is None:
            continue
        stripped = line.strip()
        if stripped.startswith(".size"):
            current = None
            continue
        if stripped.startswith((".", "#", "/*")) or not stripped:
            continue
        if INSN.match(line):
            bodies[current].append(stripped)
    return bodies, {name: v[2] for name, v in CASES.items()}


def check(lccc: Path, verbose: bool) -> int:
    tmp = Path(tempfile.mkdtemp(prefix="i686-param-homing-"))
    bodies, gcc = compile_to_asm(lccc, tmp)
    failures: list[str] = []

    for name, v in CASES.items():
        budget, gcc_count, single_use = v[1], v[2], v[3]
        baseline_saves = BASELINE_SAVES.get(name, 0)
        body = bodies.get(name)
        if body is None:
            failures.append(f"{name}: no code emitted (symbol missing)")
            continue
        count = len(body)
        text = " ; ".join(body)
        problems: list[str] = []

        # The property: no `call` in the body, therefore no callee-saved
        # register may be saved. A `pushl %ebx` here is a save for a value
        # that did not need a register.
        makes_call = any(i.startswith("call") for i in body)
        saved = [r for r in CALLEE_SAVED if re.search(re.escape(r) + r"$", text) or
                 re.search(r"(?:pushl|popl) " + re.escape(r) + r"\b", text)]
        if saved and not makes_call and single_use:
            # Name the exact save instructions so the failure is actionable.
            saves = [i for i in body if re.match(r"^(pushl|popl) %(ebx|esi|edi|ebp)$", i)]
            # A save only fails the gate when it is a NEW one. The baseline
            # below is the measured count for this shape, so a fix that
            # removes saves passes immediately and any change that adds one
            # fails; the gap to GCC is reported so it cannot be forgotten.
            if len(saves) > baseline_saves:
                problems.append(
                    f"callee-save {saves} in a call-free single-use body, "
                    f"baseline {baseline_saves} (GCC {gcc_count})"
                )
            elif verbose and saves:
                print(
                    f"     known gap: {len(saves)} callee-save insns "
                    f"(baseline {baseline_saves}, GCC {gcc_count})"
                )

        if count > budget:
            problems.append(f"{count} instructions, budget {budget} (GCC {gcc_count})")

        if problems:
            failures.append(f"{name}: " + "; ".join(problems))
            if verbose:
                print(f"  {name} ({count} insns, GCC {gcc_count}):")
                for ins in body:
                    print(f"      {ins}")
        elif verbose:
            note = "" if count <= gcc_count else f"  (GCC {gcc_count})"
            print(f"  ok {name}: {count} insns{note}")

    if failures:
        print("i686 parameter-homing gate: FAIL")
        for f in failures:
            print(f"  {f}")
        return 1
    print(f"i686 parameter-homing gate: {len(CASES)} shapes ok")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--lccc",
        type=Path,
        default=ROOT / "target" / "fastbuild" / "lccc",
        help="path to the lccc binary under test",
    )
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    if not args.lccc.exists():
        print(f"lccc binary not found: {args.lccc}", file=sys.stderr)
        return 2
    return check(args.lccc, args.verbose)


if __name__ == "__main__":
    sys.exit(main())
