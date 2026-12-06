#!/usr/bin/env python3
"""Private unsigned quotient observations: values and non-vacuous codegen."""
import argparse
import os
from pathlib import Path
import re
import tempfile

from check_llvm_missed_zero_choice import body, run

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/llvm_quotient_observation.c"
POSITIVE = ("quotient_ge2", "quotient_gt7", "quotient_lt4", "quotient_le15", "quotient32", "quotient_high")
CONTROLS = ("quotient_shared", "quotient_unknown", "quotient_nonpower", "quotient_signed")


def divides(assembly, name):
    return any(re.match(r"i?div[bwlq]?\b", line) for line in body(assembly, name))


def check_codegen(enabled, disabled):
    for name in POSITIVE:
        if divides(enabled, name):
            raise ValueError(f"division survives in private quotient observation {name}")
        if not divides(disabled, name):
            raise ValueError(f"disabled control does not distinguish {name}")
        if not any(re.match(r"shr[bwlq]?\b", line) for line in body(enabled, name)):
            raise ValueError(f"bounded logical shift missing in {name}")
    for name in CONTROLS:
        if not divides(enabled, name):
            raise ValueError(f"division unexpectedly disappeared from refusal control {name}")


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
        run([args.compiler, "-O2", "-Wall", "-Wextra", "-Werror", str(SOURCE), "-o", str(directory / "disabled")], env=disabled)
        run([str(directory / "disabled")])
        assembly = {}
        for label, settings in (("enabled", env), ("disabled", disabled)):
            path = directory / f"{label}.s"
            run([args.compiler, "-O2", "-S", str(SOURCE), "-o", str(path)], env=settings)
            assembly[label] = path.read_text()
        check_codegen(assembly["enabled"], assembly["disabled"])
        # A same-output or non-discriminating gate must fail its own mutation.
        try:
            check_codegen(assembly["disabled"], assembly["disabled"])
        except ValueError:
            pass
        else:
            raise ValueError("checker accepted a non-folding compiler")
    print("PASS quotient observations: exact references, exhaustive byte pairs, full-width overflow boundaries, sharing/zero/signed refusals and IR/SSA/RA")


if __name__ == "__main__":
    main()
