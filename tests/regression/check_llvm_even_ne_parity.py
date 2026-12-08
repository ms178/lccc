#!/usr/bin/env python3
"""Even-constant parity guard: semantics, narrow IR shape and code-size attribution."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_llvm_missed_zero_choice import run

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/even_ne_parity.c"
FOLDED = (
    "even_u32",
    "even_u32_reversed",
    "even_i32",
    "even_u64",
    "even_i64",
)
REFUSALS = (
    "even_u8",  # the promoted parity operand is not the same-width IR value
    "odd_constant",
    "wider_mask",
    "different_input",
    "odd_bit_test",
)


def compiler_ir(compiler, output, env):
    result = subprocess.run(
        [compiler, "-O2", "-S", str(SOURCE), "-o", str(output)],
        env=env,
        capture_output=True,
        timeout=120,
    )
    stderr = result.stderr.decode(errors="replace")
    if result.returncode or re.search(r"\bwarning:", stderr, re.I):
        raise RuntimeError(
            f"failed/warning-producing IR dump {compiler!r}: {stderr}"
        )
    return stderr


def ir_function(text, name):
    pattern = rf"^=== IR {re.escape(name)} ===\s*$(.*?)(?=^=== IR |\Z)"
    match = re.search(pattern, text, re.M | re.S)
    if not match:
        raise ValueError(f"missing final-IR function {name}")
    return match.group(1)


def assembly_body(text, name):
    starts = list(re.finditer(r"^\s*" + re.escape(name) + r":\s*(?:#.*)?$", text, re.M))
    if len(starts) != 1:
        raise ValueError(f"missing/duplicate assembly function {name}")
    rest = text[starts[0].end():]
    end = re.search(r"^\s*\.size\s+" + re.escape(name) + r"\s*,", rest, re.M)
    if end is None:
        raise ValueError(f"missing assembly end for {name}")
    instructions = []
    for line in rest[:end.start()].splitlines():
        line = line.split("#", 1)[0].strip()
        if line and not line.startswith(".") and not line.endswith(":"):
            instructions.append(line)
    return instructions


def check_ir(on, off):
    for name in FOLDED:
        enabled = ir_function(on, name)
        skipped = ir_function(off, name)
        if enabled.count("op: Xor") != 1 or "op: Ne" not in enabled or "op: Eq" in enabled:
            raise ValueError(f"{name}: expected the final XOR form, found:\n{enabled}")
        if "op: Xor" in skipped or "op: Eq" not in skipped or "op: And" not in skipped:
            raise ValueError(f"{name}: family skip did not restore the original predicate pair:\n{skipped}")

    for name in REFUSALS:
        enabled = ir_function(on, name)
        skipped = ir_function(off, name)
        if "op: Xor" in enabled or "op: Xor" in skipped:
            raise ValueError(f"{name}: a documented near-miss unexpectedly used the parity fold")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--compiler",
        default=os.environ.get("CCC", str(ROOT / "target/fastbuild/lccc")),
    )
    parser.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    parser.add_argument("--clang", default=os.environ.get("CLANG", "clang-23"))
    parser.add_argument("--json")
    args = parser.parse_args()

    gcc_version = run([args.gcc, "-dumpfullversion"]).decode().strip()
    if gcc_version != "16.2.0":
        raise ValueError(f"GCC 16.2.0 oracle required, found {gcc_version!r}")
    clang_version = run([args.clang, "-dumpversion"]).decode().strip()
    if clang_version != "23.1.7":
        raise ValueError(f"Clang 23.1.7 oracle required, found {clang_version!r}")

    verified_env = os.environ | {
        "CCC_VERIFY_IR": "abort",
        "CCC_VERIFY_REGALLOC": "1",
        "CCC_VALIDATE_SSA": "1",
        "CCC_SIMPLIFY_SKIP": "",
    }
    enabled_env = verified_env | {"CCC_SIMPLIFY_SKIP": "", "LCCC_DUMP_IR": "1"}
    skipped_env = verified_env | {
        "CCC_SIMPLIFY_SKIP": "ne_even_parity",
        "LCCC_DUMP_IR": "1",
    }

    with tempfile.TemporaryDirectory() as temporary:
        directory = Path(temporary)
        reference_output = None
        for label, compiler in (("GCC", args.gcc), ("Clang", args.clang)):
            binary = directory / label.lower()
            run([
                compiler,
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                str(SOURCE),
                "-o",
                str(binary),
            ])
            output = run([str(binary)])
            if reference_output is not None and output != reference_output:
                raise ValueError("GCC and Clang disagree on the parity regression checksum")
            reference_output = output

        modes = [
            ["-O0"],
            ["-O1"],
            ["-O2"],
            ["-O3"],
            ["-Os"],
            ["-O3", "-g"],
            ["-O2", "-m32"],
            ["-O2", "-fwrapv"],
        ]
        for flags in modes:
            binary = directory / "native"
            run([
                args.compiler,
                *flags,
                "-Wall",
                "-Wextra",
                "-Werror",
                str(SOURCE),
                "-o",
                str(binary),
            ], env=verified_env)
            if run([str(binary)]) != reference_output:
                raise ValueError(f"LCCC output mismatch at {flags}")

        disabled_binary = directory / "skipped"
        run([
            args.compiler,
            "-O2",
            "-Wall",
            "-Wextra",
            "-Werror",
            str(SOURCE),
            "-o",
            str(disabled_binary),
        ], env=verified_env | {"CCC_SIMPLIFY_SKIP": "ne_even_parity"})
        if run([str(disabled_binary)]) != reference_output:
            raise ValueError("ne_even_parity skip-control output mismatch")

        ir_on = compiler_ir(args.compiler, directory / "ir-on.s", enabled_env)
        ir_off = compiler_ir(args.compiler, directory / "ir-off.s", skipped_env)
        check_ir(ir_on, ir_off)

        assembly = {}
        for label, compiler, env in (
            ("lccc-enabled", args.compiler, enabled_env),
            ("lccc-skipped", args.compiler, skipped_env),
            ("gcc", args.gcc, verified_env),
            ("clang", args.clang, verified_env),
        ):
            path = directory / f"{label}.s"
            run([
                compiler,
                "-O2",
                "-march=x86-64-v3",
                "-S",
                str(SOURCE),
                "-o",
                str(path),
            ], env=env)
            assembly[label] = path.read_text()

        comparisons = []
        for name in FOLDED:
            enabled = assembly_body(assembly["lccc-enabled"], name)
            skipped = assembly_body(assembly["lccc-skipped"], name)
            if not any(re.match(r"xor[bwlq]?\b", line) for line in enabled):
                raise ValueError(f"{name}: enabled x86 code has no XOR: {enabled}")
            if len(enabled) >= len(skipped):
                raise ValueError(
                    f"{name}: parity fold did not reduce x86 instruction count "
                    f"({len(skipped)} -> {len(enabled)}): {enabled}"
                )
            comparisons.append({
                "name": name,
                "instructions": {
                    "lccc_enabled": len(enabled),
                    "lccc_skipped": len(skipped),
                    "gcc_16_2": len(assembly_body(assembly["gcc"], name)),
                    "clang_23_1_7": len(assembly_body(assembly["clang"], name)),
                },
            })

        for name in REFUSALS:
            enabled = assembly_body(assembly["lccc-enabled"], name)
            skipped = assembly_body(assembly["lccc-skipped"], name)
            if enabled != skipped:
                raise ValueError(f"{name}: skip switch changed a near-miss function's code")

        report = {
            "gcc_version": gcc_version,
            "clang_version": clang_version,
            "correct": True,
            "optimization_modes": ["-O0", "-O1", "-O2", "-O3", "-Os", "-O3 -g", "-O2 -m32", "-O2 -fwrapv"],
            "folded_forms": comparisons,
            "refusal_controls": list(REFUSALS),
            "timing_claim": False,
            "note": "Instruction counts are a code-shape check, not a runtime-performance measurement.",
        }
        if args.json:
            Path(args.json).write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps(report))

    print(
        "PASS even-NE parity: GCC/Clang checksum agreement, verified LCCC runtime "
        "at eight modes, exact IR shape/skip control, improved x86 code shape, "
        "and documented near-miss refusals (no timing claim)"
    )


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError) as error:
        detail = str(error).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print(f"::error title=Even-NE parity::{detail}")
        raise
