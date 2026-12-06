#!/usr/bin/env python3
"""Bounded shift rewrites: values, refusal cases and discriminating codegen."""
import argparse
import os
from pathlib import Path
import re
import tempfile

from check_llvm_missed_zero_choice import body, run

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/llvm_bounded_shift_algebra.c"


def shifts(assembly, name):
    return [line for line in body(assembly, name)
            if re.match(r"(?:sal|shl|shr|sar)[bwlq]?\b", line)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", default=os.environ.get("CCC", str(ROOT / "target/fastbuild/lccc")))
    parser.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    parser.add_argument("--clang", default=os.environ.get("CLANG"))
    args = parser.parse_args()
    if run([args.gcc, "-dumpfullversion"]).decode().strip() != "16.2.0":
        raise ValueError("exact GCC 16.2.0 reference required")
    if args.clang and run([args.clang, "-dumpversion"]).decode().strip() != "23.1.7":
        raise ValueError("exact Clang 23.1.7 reference required")
    env = os.environ | {"CCC_VERIFY_IR": "abort", "CCC_VALIDATE_SSA": "1", "CCC_VERIFY_REGALLOC": "1"}
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        for compiler in [args.gcc] + ([args.clang] if args.clang else []):
            run([compiler, "-O2", "-Wall", "-Wextra", "-Werror", str(SOURCE), "-o", str(directory / "reference")])
            run([str(directory / "reference")])
        for flags in [[level] for level in ("-O0", "-O1", "-O2", "-O3", "-Os")] + [["-O2", "-m32"], ["-O2", "-fwrapv"], ["-O2", "-g"]]:
            run([args.compiler, *flags, "-Wall", "-Wextra", "-Werror", str(SOURCE), "-o", str(directory / "test")], env=env)
            run([str(directory / "test")])
        disabled = env | {"CCC_DISABLE_PASSES": "bit_idioms"}
        run([args.compiler, "-O2", str(SOURCE), "-o", str(directory / "disabled")], env=disabled)
        run([str(directory / "disabled")])
        assembly = {}
        for label, settings in (("enabled", env), ("disabled", disabled)):
            path = directory / f"{label}.s"
            run([args.compiler, "-O2", "-S", str(SOURCE), "-o", str(path)], env=settings)
            assembly[label] = path.read_text()
        for name in ("one_or32", "high_or64"):
            enabled = body(assembly["enabled"], name)
            if len(shifts(assembly["enabled"], name)) != 1:
                raise ValueError(f"expected one bounded shift in {name}: {enabled}")
            if any(re.match(r"neg[bwlq]?\b", line) for line in enabled):
                raise ValueError(f"negation survives in {name}: {enabled}")
        # Correct identities are not automatically profitable. These two
        # families were rejected after scalar pricing; keep their refusal
        # observable in both the matcher units and end-to-end codegen.
        for name in ("extract32", "extract64"):
            if len(shifts(assembly["enabled"], name)) <= 1:
                raise ValueError(f"unprofitable extraction unexpectedly folded: {name}")
        if not any(re.match(r"neg[bwlq]?\b", line) for line in body(assembly["enabled"], "one_xor64")):
            raise ValueError("unprofitable XOR negation unexpectedly folded")
        for name in ("one_or32",):
            if not any(re.match(r"neg[bwlq]?\b", line) for line in body(assembly["disabled"], name)):
                raise ValueError(f"disabled control lacks expected negation: {name}")
        if not any(re.match(r"sar[bwlq]?\b", line) for line in body(assembly["enabled"], "arithmetic_extract")):
            raise ValueError("arithmetic-shift negative control lost its signed fill")
    print("PASS one-hot OR algebra and extraction/XOR refusals: exact references, exhaustive narrow values, sharing/count refusals, IR/SSA/RA and discriminating codegen")


if __name__ == "__main__":
    main()
