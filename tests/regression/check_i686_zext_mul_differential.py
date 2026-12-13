#!/usr/bin/env python3
"""Differential correctness for the i686 64-bit multiply fast paths.

Hand-computed expectations in C tests are a trap: the arithmetic that matters
here is *two's-complement truncation*, and a wrong expectation looks exactly
like a miscompile. So this oracle never states an expected value. It compares

  * the same program built at -O0/-O1/-O2/-O3/-Os, and
  * the same program built by GCC,

against one another. Any disagreement is a real code-generation difference;
agreement across all six builds means the optimized multiply paths (the dead
cross term for provably-zero high words, the fused multiply-accumulate chain,
the truncate/re-widen nesting, and the signed widening multiply) produce
bit-identical results to the unoptimized and to the reference compiler.

Run: python3 tests/regression/check_i686_zext_mul_differential.py
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
COMPILER = Path("target/fastbuild/lccc")
SOURCE = HERE / "i686_zext_mul_differential.c"
LEVELS = ("-O0", "-O1", "-O2", "-O3", "-Os")


def build(cc: list[str], level: str, exe: Path) -> bool:
    out = subprocess.run(
        [*cc, "-m32", level, "-o", str(exe), str(SOURCE)],
        capture_output=True,
        text=True,
    )
    if out.returncode != 0:
        print(out.stderr, file=sys.stderr)
        return False
    return True


def main() -> int:
    if not COMPILER.exists():
        print(f"skip: {COMPILER} not built", file=sys.stderr)
        return 0
    if not SOURCE.exists():
        print(f"skip: {SOURCE} missing", file=sys.stderr)
        return 0

    with tempfile.TemporaryDirectory() as tmp:
        tmpdir = Path(tmp)
        outputs: dict[str, bytes] = {}
        for level in LEVELS:
            exe = tmpdir / f"lccc{level}"
            if not build([str(COMPILER)], level, exe):
                return 1
            outputs[f"lccc {level}"] = subprocess.run(
                [str(exe)], capture_output=True
            ).stdout

        gcc = shutil.which("gcc-16") or shutil.which("gcc")
        if gcc:
            exe = tmpdir / "gcc"
            if build([gcc], "-O2", exe):
                outputs[f"gcc -O2 ({Path(gcc).name})"] = subprocess.run(
                    [str(exe)], capture_output=True
                ).stdout
        else:
            print("note: no reference gcc found; comparing lccc levels only",
                  file=sys.stderr)

    reference_name, reference = next(iter(outputs.items()))
    failures = [
        name
        for name, data in outputs.items()
        if data != reference
    ]
    if failures:
        for name in failures:
            print(f"FAIL {name} disagrees with {reference_name}", file=sys.stderr)
        return 1
    print(f"OK: {len(outputs)} builds agree bit-for-bit ({', '.join(outputs)})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
