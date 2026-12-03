#!/usr/bin/env python3
"""Affine-loop exit proof: native oracles, effect counts, codegen and ablation."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_llvm_missed_zero_choice import body, run

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/loop_closed_form.c"
SHORT_FOLDS = ("cf_wrap_up", "cf_wrap_down", "cf_signed_cross")
LONG_FOLDS = ("cf_long_odd", "cf_long_even", "cf_long_64", "cf_full_orbit")
JUMP = re.compile(r"^j\w*\b")
CALL = re.compile(r"^call\w*\b")


def instructions(text, name):
    # Clang appends a comment to function labels; the shared parser expects
    # the label on its own line. This gate reads x86 assembly only.
    return body("\n".join(line.split("#", 1)[0] for line in text.splitlines()), name)


def supports_m32(gcc, tmp):
    source = tmp / "probe.c"
    source.write_text("int main(void) { return 0; }\n")
    binary = tmp / "probe"
    result = subprocess.run([gcc, "-m32", str(source), "-o", str(binary)], capture_output=True, timeout=60)
    if result.returncode:
        return False
    try:
        return subprocess.run([str(binary)], capture_output=True, timeout=10).returncode == 0
    except OSError:
        return False


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=os.environ.get("CCC", str(ROOT / "target/fastbuild/lccc")))
    ap.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    ap.add_argument("--clang")
    ap.add_argument("--report", type=Path)
    args = ap.parse_args()
    compilers = [args.gcc] + ([args.clang] if args.clang else [])
    report = {
        "oracles": {cc: run([cc, "--version"]).decode().splitlines()[0] for cc in compilers},
        "instruction_counts": {}, "runtime_modes": [],
    }
    env = os.environ | {"CCC_VERIFY_IR": "abort", "CCC_VALIDATE_SSA": "1", "CCC_VERIFY_REGALLOC": "1"}
    off = env | {"CCC_DISABLE_PASSES": "loop_closed_form"}
    common = ["-fwrapv", "-fno-builtin", "-Wall", "-Wextra", "-Werror"]
    with tempfile.TemporaryDirectory(prefix="lccc-closed-form-") as tmp_name:
        tmp = Path(tmp_name)
        # Check all optimized shapes before running a potentially enormous
        # trip count. The disabled leg must still contain the finite loops.
        for arch in ([], ["-m32"]):
            arch_name = "i686" if arch else "x86_64"
            for opt in ("-O2", "-O3", "-Os"):
                for mode, settings in (("on", env), ("off", off)):
                    asm_path = tmp / "compiler.s"
                    run([args.compiler, *arch, opt, *common, "-S", str(SOURCE), "-o", str(asm_path)], env=settings)
                    asm = asm_path.read_text()
                    for name in SHORT_FOLDS + LONG_FOLDS:
                        code = instructions(asm, name)
                        jumps = any(JUMP.match(line) for line in code)
                        if mode == "on" and (jumps or any(CALL.match(line) for line in code)):
                            raise ValueError(f"surviving counting loop: {arch_name} {opt} {name}: {code}")
                        if mode == "off" and not jumps:
                            raise ValueError(f"ablation did not restore the loop: {arch_name} {opt} {name}: {code}")
                        if mode == "on" and not arch and name != "cf_long_64" and len(code) != 2:
                            raise ValueError(f"missed two-instruction exit value: {opt} {name}: {code}")
                        report["instruction_counts"].setdefault(f"{arch_name} {opt} {name}", {})[mode] = len(code)
                    if not any(JUMP.match(line) for line in instructions(asm, "cf_unreachable")):
                        raise ValueError("an unreachable residue-class bound must not become an exit")

        for cc in compilers:
            asm_path = tmp / "oracle.s"
            run([cc, "-O2", *common, "-S", str(SOURCE), "-o", str(asm_path)])
            asm = asm_path.read_text()
            for name in SHORT_FOLDS + LONG_FOLDS:
                report["instruction_counts"][f"x86_64 -O2 {name}"][cc] = len(instructions(asm, name))

        arches = [[]]
        if supports_m32(args.gcc, tmp):
            arches.append(["-m32"])
            report["m32_runtime"] = "enabled"
        else:
            report["m32_runtime"] = "skipped: GCC cannot link/run -m32; assembly contracts still checked"
        for arch in arches:
            arch_name = "i686" if arch else "x86_64"
            expected = {}
            for long_trips in (False, True):
                defines = ["-DCLOSED_FORM_LONG_TRIPS"] if long_trips else []
                for cc in compilers:
                    binary = tmp / "oracle"
                    run([cc, *arch, "-O2", *common, *defines, str(SOURCE), "-o", str(binary)])
                    result = run([str(binary)])
                    if long_trips in expected and result != expected[long_trips]:
                        raise ValueError(f"oracle disagreement: {arch_name}, long={long_trips}")
                    expected[long_trips] = result
                modes = [(opt, env) for opt in (("-O2", "-O3", "-Os") if long_trips else ("-O0", "-O1", "-O2", "-O3", "-Os"))]
                if not long_trips:
                    modes.append(("-O2", off))
                for opt, settings in modes:
                    binary = tmp / "compiled"
                    run([args.compiler, *arch, opt, *common, *defines, str(SOURCE), "-o", str(binary)], env=settings)
                    if run([str(binary)]) != expected[long_trips]:
                        raise ValueError(f"runtime mismatch: {arch_name} {opt}, long={long_trips}, disabled={settings is off}")
                    report["runtime_modes"].append({"arch": arch_name, "opt": opt, "long_trips": long_trips, "disabled": settings is off})
            report[f"{arch_name}_checksums"] = {str(k): v.decode().strip() for k, v in expected.items()}
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(f"PASS loop closed form: {len(report['runtime_modes'])} runtime modes; {report['m32_runtime']}")
    for name in SHORT_FOLDS + LONG_FOLDS:
        print(name, report["instruction_counts"][f"x86_64 -O2 {name}"])


if __name__ == "__main__":
    main()
