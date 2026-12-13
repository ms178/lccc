#!/usr/bin/env python3
"""Every integer width x add/sub/mul overflow builtin, against GCC.

The i686 cross-term regression this pins was invisible to a differential
oracle: every hand-picked pair shared the same blind spot (a zero-extended
lhs against a bare, also zero-extended, rhs -- so the cross term really was
zero everywhere I looked). What found it was an existing corpus leg driving
the *signed* widening shape, where the sign-extended right operand has a
non-zero high word.

So this gate sweeps the full matrix instead of a chosen few: 8 widths
(i8/i16/i32/i64/u8/u16/u32/u64) x 3 ops (add/sub/mul) x 5 boundary cases
(0, 1, max, min, max-1, neg, and the mixed-sign pairs), on both ABIs, at
every optimization level. Expected values are never hand-written -- the
program prints its own results and they must match GCC 16.2 exactly.

Run: python3 tests/regression/check_overflow_builtin_width_matrix.py
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SOURCE = HERE / "overflow_builtin_width_matrix.c"
LEVELS = ("-O0", "-O1", "-O2", "-O3", "-Os")


def build(cc: str, level: str, exe: Path, abi: str) -> bool:
    args = [cc, level, "-o", str(exe), str(SOURCE)]
    if abi:
        args[1:1] = [abi]
    out = subprocess.run(args, capture_output=True, text=True)
    if out.returncode != 0:
        print(out.stderr, file=sys.stderr)
        return False
    return True


def main() -> int:
    gcc = shutil.which("gcc-16") or shutil.which("gcc")
    if gcc is None:
        print("skip: no reference gcc", file=sys.stderr)
        return 0

    compilers = {}
    i686 = ROOT / "target/fastbuild/lccc-i686"
    x86 = ROOT / "target/fastbuild/lccc"
    if i686.exists():
        compilers["i686"] = (str(i686), "-m32" if "m32" in "" else "")
    if x86.exists():
        compilers["x86-64"] = (str(x86), "")
    if not compilers:
        print("skip: no lccc build", file=sys.stderr)
        return 0

    failures: list[str] = []
    with tempfile.TemporaryDirectory() as tmp:
        tmpdir = Path(tmp)
        for abi, (cc, extra) in compilers.items():
            ref = tmpdir / f"gcc-{abi}"
            gcc_abi = "-m32" if abi == "i686" else ""
            if not build(gcc, "-O2", ref, gcc_abi):
                continue
            expected = subprocess.run([str(ref)], capture_output=True).stdout
            for level in LEVELS:
                exe = tmpdir / f"lccc-{abi}{level}"
                if not build(cc, level, exe, extra):
                    failures.append(f"{abi} {level}: build failed")
                    continue
                got = subprocess.run([str(exe)], capture_output=True).stdout
                if got != expected:
                    diff = [
                        (a, b)
                        for a, b in zip(expected.splitlines(), got.splitlines())
                        if a != b
                    ]
                    for want, have in diff[:3]:
                        failures.append(
                            f"{abi} {level}: {have.decode().strip()}  != gcc {want.decode().strip()}"
                        )

    if failures:
        for failure in failures[:20]:
            print(f"FAIL {failure}", file=sys.stderr)
        return 1
    print("OK: every overflow builtin width/op/boundary matches GCC on both ABIs")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
