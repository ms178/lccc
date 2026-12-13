#!/usr/bin/env python3
"""i686 64-bit multiply: a provably-zero high word must not be multiplied.

For the low 64 bits of ``(ahi:alo) * blo`` the ``ahi*blo`` cross term is
exactly zero when the left operand's high word is provably zero -- which is
the case for a zero-extending cast from a 32-bit-or-narrower unsigned type.
The whole three-instruction staging

    movl %edx, %ecx
    imull <blo>, %ecx
    addl %ecx, %edx

is then dead weight: nothing else reads ``%ecx`` and ``%edx`` (the loaded
high half) is dead for that shape, so ``%edx`` can hold the low factor for
the implicit-operand ``mull`` and only one instruction is needed. That is
GCC's shape for ``(u64)a * b``.

The mirror ``rhs`` case already existed (``rhs_zero_hi``); this pins both,
in the fused multiply-accumulate chain and in the standalone multiply, so a
future change cannot silently reintroduce the cross term.

Run: python3 tests/regression/check_i686_zext_mul_cross_term.py
"""

from __future__ import annotations

import re
import subprocess
import sys
import tempfile
from pathlib import Path

COMPILER = Path("target/fastbuild/lccc")

SOURCE = """\
typedef unsigned u32;
typedef unsigned long long u64;
typedef long long i64;
typedef int i32;

__attribute__((noinline)) u64 z_mul(u32 a, u32 b) { return (u64)a * b; }
__attribute__((noinline)) u64 z_mul_imm(u32 a) { return (u64)a * 9u; }
__attribute__((noinline)) u64 z_madd(u32 a, u32 b) { return (u64)a * b + 7u; }
__attribute__((noinline)) i64 s_mul(i32 a, i32 b) { return (i64)a * (i64)b; }

u64 call_all(u32 a, u32 b) {
    return z_mul(a, b) + z_mul_imm(a) + z_madd(a, b) + (u64)s_mul((i32)a, (i32)b);
}
"""


def body(asm: str, name: str) -> list[str]:
    match = re.search(rf"^{name}:\s*\n(.*?)^[ \t]*\.size[ \t]+{name}", asm, re.S | re.M)
    if match is None:
        raise SystemExit(f"function {name} missing from the assembly")
    return [
        line.strip()
        for line in match.group(1).splitlines()
        if re.match(r"^ {4}[a-z]", line) and not line.strip().startswith(".cfi")
    ]


def main() -> int:
    if not COMPILER.exists():
        print(f"skip: {COMPILER} not built", file=sys.stderr)
        return 0
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "zext_mul.c"
        src.write_text(SOURCE)
        out = subprocess.run(
            [str(COMPILER), "-m32", "-O2", "-S", "-o", "-", str(src)],
            capture_output=True,
            text=True,
        )
        if out.returncode != 0:
            print(out.stderr, file=sys.stderr)
            return 1
        asm = out.stdout

    failures: list[str] = []

    # A zero-extended operand must never feed a cross-term `imull`.
    for name in ("z_mul", "z_mul_imm", "z_madd"):
        insns = body(asm, name)
        joined = "\n".join(insns)
        if "mull" not in joined:
            failures.append(f"{name}: no `mull` -- the multiply vanished")
        # The lifeline register is what the cross term needs.
        if "movl %edx, %ecx" in joined:
            failures.append(f"{name}: `movl %edx, %ecx` lifeline reintroduced")
        if "addl %ecx, %edx" in joined:
            failures.append(f"{name}: `addl %ecx, %edx` cross term reintroduced")

    # The signed widening multiply is NOT zero-extended: its high word is sign
    # replication, so the cross term must stay.
    signed = "\n".join(body(asm, "s_mul"))
    if "mull" not in signed:
        failures.append("s_mul: no `mull`")
    if "addl %ecx, %edx" not in signed and "imull" not in signed:
        failures.append("s_mul: signed cross term was wrongly eliminated")

    if failures:
        for failure in failures:
            print(f"FAIL {failure}", file=sys.stderr)
        return 1
    print("OK: zero-extended 64-bit multiplies drop the cross term; signed keeps it")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
