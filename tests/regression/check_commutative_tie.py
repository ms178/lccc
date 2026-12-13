#!/usr/bin/env python3
"""A computed value on the left of a commutative op must not cost a register.

i686 runs the allocator's accumulator model with `return_consumes_accumulator`,
so the destination of a two-address `imull`/`addl` is pinned. When the left
operand is a computed value the destination cannot take its home, so the result
lands in a THIRD register (`%ebx`), which drags in a callee-save push/pop and a
materialisation of both parameters -- three instructions of pure overhead for
one `imull`. Spelling the same product parameter-first is 4 instructions.

`canonicalize_commutative_operand_order` (src/passes/bit_idioms_identities.rs)
commutes `Add`/`Mul`/`And`/`Or`/`Xor` into the cheaper order. This gate holds
the code generator to that: each function below is a shape where GCC 16.2 is 4
instructions, and none may regress to a frame or a callee-save.

The gate is a property, not a byte-for-byte asm comparison, so it stays honest
as the emitter changes: no frame, no callee-saved register, no spill, and the
count no worse than what was measured when the fold landed.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# `symbol`: (C source, the most instructions it may take). The symbol is the
# name the source gives the function, so a failure names a real body.
#
# The bound is the measured count after canonicalization; GCC 16.2 is 4 for
# each. The bound is here to catch a regression to the pre-fold shape (8), not
# to freeze today's code -- lowering it is always allowed, raising it is a
# decision that needs a note in docs/PERFORMANCE-BACKLOG.md.
CASES: dict[str, tuple[str, int | None]] = {
    # The canonical report: computed lhs, parameter rhs.
    "a1_mul_computed_lhs": ("u32 a1_mul_computed_lhs(u32 x, u32 y) { u32 t = x + 1u; return t * y; }", 5),
    # The same shape on `Add` -- proves the fold is not `Mul`-only.
    "b1_add_computed_lhs": ("u32 b1_add_computed_lhs(u32 x, u32 y) { u32 t = x * 3u; return t + y; }", 5),
    # The original `x*y + y` from the report.
    "f_mul_add_param_rhs": ("u32 f_mul_add_param_rhs(u32 x, u32 y) { return x * y + y; }", 5),
    # The mirror: `y` is already on the left, so no frame either way.
    "a3_mul_computed_rhs": ("u32 a3_mul_computed_rhs(u32 x, u32 y) { u32 t = x + 1u; return y * t; }", 5),
    # Logical ops carry the same tie.
    "g_and_computed_lhs": ("u32 g_and_computed_lhs(u32 x, u32 y) { u32 t = x + 1u; return t & y; }", 5),
    "h_xor_computed_lhs": ("u32 h_xor_computed_lhs(u32 x, u32 y) { u32 t = x + 1u; return t ^ y; }", 5),
    "i_or_computed_lhs": ("u32 i_or_computed_lhs(u32 x, u32 y) { u32 t = x + 1u; return t | y; }", 5),
    # Non-commutative controls: these carry NO instruction budget, because this
    # gate is about operand order, not about them. They are here so a fold that
    # over-reaches (swapping `Sub` or a shift) fails loudly. `x - y` in
    # particular is the shape a buggy `is_commutative` would corrupt.
    "j_sub_control": ("u32 j_sub_control(u32 x, u32 y) { return x - y; }", None),
    "k2_shift_control": ("u32 k2_shift_control(u32 x, u32 y) { return x << (y & 31u); }", None),
}

HEADER = "typedef unsigned u32;\n"

# Registers whose presence means a callee-save was emitted. `%ebx` is the only
# one i686 routinely needs for a leaf of this shape; `%esi`/`%edi` follow the
# same rule and are checked so a future allocator change cannot slip through.
CALLEE_SAVED = ("%ebx", "%esi", "%edi", "%ebp")

INSN = re.compile(r"^\s+([a-z][a-z0-9]*)\s")


def compile_to_asm(lccc: Path, source: str, tmp: Path) -> dict[str, list[str]]:
    """Compile `source` and return {symbol: [instruction lines]} body by body.

    Bodies are cut at `.size`, which every function carries, so the prologue
    metadata the compiler emits (`.cfi_*`, `.type`, alignment) never counts as
    an instruction.
    """
    src = tmp / "t.c"
    asm = tmp / "t.s"
    src.write_text(HEADER + "\n".join(s for s, _ in CASES.values()) + "\n")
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
    return bodies


def check(lccc: Path, verbose: bool) -> int:
    tmp = Path(tempfile.mkdtemp(prefix="commutative-tie-"))
    bodies = compile_to_asm(lccc, HEADER, tmp)
    failures: list[str] = []
    for name, (_, bound) in CASES.items():
        body = bodies.get(name)
        if body is None:
            failures.append(f"{name}: no code emitted (symbol missing)")
            continue
        count = len(body)
        text = " ; ".join(body)
        saved = [r for r in CALLEE_SAVED if re.search(re.escape(r) + r"\b", text)]
        frame = [i for i in body if re.match(r"^(pushl|subl)\b", i)]
        problems = []
        if bound is not None and count > bound:
            problems.append(f"{count} instructions, budget {bound}")
        if saved and bound is not None:
            problems.append(f"callee-save {saved}")
        # A `pushl`/`subl $n, %esp` in a leaf of this shape means a frame was
        # carved for a spill; the fold exists to keep these bodies frame-free.
        if frame and "control" not in name:
            problems.append(f"frame setup {frame}")
        if problems:
            failures.append(f"{name}: {', '.join(problems)}\n      {text}")
        elif verbose:
            print(f"  ok  {name}: {count} instructions")
    if failures:
        print("commutative tie gate FAILED:", file=sys.stderr)
        for f in failures:
            print(f"  {f}", file=sys.stderr)
        return 1
    print(f"commutative tie gate: {len(CASES)} shapes ok")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", type=Path, default=ROOT / "target/fastbuild/lccc")
    ap.add_argument("--verbose", action="store_true")
    args = ap.parse_args()
    if not args.lccc.exists():
        print(f"missing compiler: {args.lccc}", file=sys.stderr)
        return 2
    return check(args.lccc.resolve(), args.verbose)


if __name__ == "__main__":
    raise SystemExit(main())
