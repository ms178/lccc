#!/usr/bin/env python3
"""Require native AVX2 horizontal add/sub instructions on both x86 ABIs.

This is a code-generation contract, not a runtime-performance measurement:
under ``-O2 -mavx2`` each targeted wrapper must contain exactly one native
256-bit VPHADD/VPHSub instruction. The x86-64 probes exercise the public
header wrappers; the i686 probes call the typed GNU builtins directly so they
do not depend on 32-bit libc headers being installed. On LCCC/i686, they also
pin the memory-source fold that avoids staging the second input through YMM1.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE_X64 = r"""
#include <immintrin.h>
__attribute__((noinline, used))
__m256i hadds_probe(__m256i a, __m256i b) {
    return _mm256_hadds_epi16(a, b);
}
__attribute__((noinline, used))
__m256i hsubw_probe(__m256i a, __m256i b) {
    return _mm256_hsub_epi16(a, b);
}
__attribute__((noinline, used))
__m256i hsubd_probe(__m256i a, __m256i b) {
    return _mm256_hsub_epi32(a, b);
}
__attribute__((noinline, used))
__m256i hsubsw_probe(__m256i a, __m256i b) {
    return _mm256_hsubs_epi16(a, b);
}
"""
SOURCE_I686 = r"""
typedef short v16hi __attribute__((vector_size(32)));
typedef int v8si __attribute__((vector_size(32)));
__attribute__((noinline, used))
v16hi hadds_probe(v16hi a, v16hi b) {
    return __builtin_ia32_phaddsw256(a, b);
}
__attribute__((noinline, used))
v16hi hsubw_probe(v16hi a, v16hi b) {
    return __builtin_ia32_phsubw256(a, b);
}
__attribute__((noinline, used))
v8si hsubd_probe(v8si a, v8si b) {
    return __builtin_ia32_phsubd256(a, b);
}
__attribute__((noinline, used))
v16hi hsubsw_probe(v16hi a, v16hi b) {
    return __builtin_ia32_phsubsw256(a, b);
}
"""
FLAGS = ("-O2", "-mavx2")
I686_FLAGS = (*FLAGS, "-m32")
CASES = (
    ("hadds_probe", "vphaddsw"),
    ("hsubw_probe", "vphsubw"),
    ("hsubd_probe", "vphsubd"),
    ("hsubsw_probe", "vphsubsw"),
)
FUNCTION_HEADER = re.compile(r"^\s*[0-9a-fA-F]+ <([^>]+)>:\s*$", re.M)


def run(command: list[str], *, cwd: Path, timeout: int = 120) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        command,
        cwd=cwd,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def compile_and_disassemble(
    compiler: str, source: Path, obj: Path, flags: tuple[str, ...]
) -> str:
    compile_result = run(
        [compiler, *flags, "-c", str(source), "-o", str(obj)],
        cwd=ROOT,
    )
    if compile_result.returncode != 0:
        diagnostic = compile_result.stderr.strip().splitlines()[:3]
        raise RuntimeError(
            f"{compiler} {' '.join(flags)} failed: {' | '.join(diagnostic)}"
        )
    disassembly = run(["objdump", "-d", "--no-show-raw-insn", str(obj)], cwd=ROOT)
    if disassembly.returncode != 0:
        raise RuntimeError(f"objdump failed: {disassembly.stderr.strip()[:300]}")
    return disassembly.stdout


def function_body(disassembly: str, name: str) -> str | None:
    lines = disassembly.splitlines()
    start = next(
        (index for index, line in enumerate(lines)
         if (match := FUNCTION_HEADER.match(line)) and match.group(1) == name),
        None,
    )
    if start is None:
        return None
    end = next(
        (index for index in range(start + 1, len(lines))
         if FUNCTION_HEADER.match(lines[index])),
        len(lines),
    )
    return "\n".join(lines[start + 1:end])


def check(
    compiler: str,
    label: str,
    source: Path,
    obj: Path,
    flags: tuple[str, ...],
) -> list[str]:
    try:
        disassembly = compile_and_disassemble(compiler, source, obj, flags)
    except (OSError, subprocess.TimeoutExpired, RuntimeError) as error:
        return [f"{label}: {error}"]

    errors: list[str] = []
    for function, mnemonic in CASES:
        body = function_body(disassembly, function)
        if body is None:
            errors.append(f"{label}-{function}: function missing from disassembly")
            continue
        native = [
            line.strip() for line in body.splitlines()
            if re.search(rf"\b{re.escape(mnemonic)}\b", line)
        ]
        if len(native) != 1:
            excerpt = " | ".join(line.strip() for line in body.splitlines() if line.strip())
            errors.append(
                f"{label}-{function}: expected one native {mnemonic}, found {len(native)}; "
                f"function: {excerpt}"
            )
        elif "%ymm" not in native[0]:
            errors.append(
                f"{label}-{function}: expected a 256-bit {mnemonic} form, got {native[0]}"
            )
        if label == "lccc-i686" and len(native) == 1:
            # The i686 pointer-form emitter should keep args[0] in the
            # VEX.vvvv register and fold args[1] into the r/m memory operand.
            # This is especially important for horizontal subtraction, where
            # swapping the sources changes the result halves.
            memory_source = re.search(
                rf"\b{re.escape(mnemonic)}\b\s+[^,\n]*\([^,\n]*\)"
                rf"\s*,\s*%ymm\d+\s*,\s*%ymm\d+\b",
                native[0],
            )
            if not memory_source:
                errors.append(
                    f"{label}-{function}: expected {mnemonic} to read arg1 from "
                    f"its memory home, got {native[0]}"
                )
            if re.search(r"\bvmovdqu\b[^\n]*,\s*%ymm1\b", body):
                errors.append(
                    f"{label}-{function}: arg1 is still staged through %ymm1"
                )
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", type=Path, required=True)
    parser.add_argument("--gcc", default="gcc-16", help="GCC reference compiler (default: gcc-16)")
    args = parser.parse_args()

    lccc = str(args.lccc.resolve())
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="avx2-horizontal-codegen-") as directory:
        tmp = Path(directory)
        source_x64 = tmp / "horizontal-x64.c"
        source_x64.write_text(SOURCE_X64)
        source_i686 = tmp / "horizontal-i686.c"
        source_i686.write_text(SOURCE_I686)
        for label, compiler in (("lccc", lccc), ("gcc", args.gcc)):
            errors.extend(check(compiler, f"{label}-x86_64", source_x64,
                                tmp / f"horizontal-{label}-x64.o", FLAGS))
            errors.extend(check(compiler, f"{label}-i686", source_i686,
                                tmp / f"horizontal-{label}-i686.o", I686_FLAGS))

    if errors:
        print("avx2-horizontal-codegen: FAILED")
        for error in errors:
            print(f"  {error}")
        return 1
    print("avx2-horizontal-codegen: OK (native VPHADDSW and VPHSUBW/D/SW on x86-64 and i686)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
