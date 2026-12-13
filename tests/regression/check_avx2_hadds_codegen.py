#!/usr/bin/env python3
"""Require `_mm256_hadds_epi16` to lower to native VPHADDSW on both x86 ABIs.

This is a code-generation contract, not a runtime-performance measurement:
under `-O2 -mavx2` the targeted function must contain exactly one 256-bit
`vphaddsw` instruction, as GCC does. The x86-64 probe exercises the public
header wrapper; the i686 probe calls the typed GNU builtin directly so it does
not depend on 32-bit libc headers being installed.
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
"""
SOURCE_I686 = r"""
typedef short v16hi __attribute__((vector_size(32)));
__attribute__((noinline, used))
v16hi hadds_probe(v16hi a, v16hi b) {
    return __builtin_ia32_phaddsw256(a, b);
}
"""
FLAGS = ("-O2", "-mavx2")
I686_FLAGS = (*FLAGS, "-m32")
FUNCTION = re.compile(
    r"^\s*[0-9a-fA-F]+ <hadds_probe>:\n(?P<body>.*?)(?=^\s*[0-9a-fA-F]+ <|\Z)",
    re.M | re.S,
)
NATIVE = re.compile(r"\bvphaddsw\b")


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
) -> tuple[int, str]:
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
    match = FUNCTION.search(disassembly.stdout)
    if match is None:
        raise RuntimeError(f"{compiler}: disassembly has no hadds_probe function")
    body = match.group("body")
    instructions = [line.strip() for line in body.splitlines() if NATIVE.search(line)]
    return len(instructions), body


def check(
    compiler: str,
    label: str,
    source: Path,
    obj: Path,
    flags: tuple[str, ...],
) -> list[str]:
    try:
        count, body = compile_and_disassemble(compiler, source, obj, flags)
    except (OSError, subprocess.TimeoutExpired, RuntimeError) as error:
        return [f"{label}: {error}"]
    if count != 1:
        excerpt = " | ".join(line.strip() for line in body.splitlines() if line.strip())
        return [f"{label}: expected one native vphaddsw, found {count}; function: {excerpt}"]
    native_line = next(line for line in body.splitlines() if NATIVE.search(line))
    if "%ymm" not in native_line:
        return [f"{label}: expected a 256-bit vphaddsw form, got {native_line.strip()}"]
    return []


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", type=Path, required=True)
    parser.add_argument("--gcc", default="gcc-16", help="GCC reference compiler (default: gcc-16)")
    args = parser.parse_args()

    lccc = str(args.lccc.resolve())
    errors: list[str] = []
    with tempfile.TemporaryDirectory(prefix="avx2-hadds-codegen-") as directory:
        tmp = Path(directory)
        source_x64 = tmp / "hadds-x64.c"
        source_x64.write_text(SOURCE_X64)
        source_i686 = tmp / "hadds-i686.c"
        source_i686.write_text(SOURCE_I686)
        for label, compiler in (("lccc", lccc), ("gcc", args.gcc)):
            errors.extend(check(compiler, f"{label}-x86_64", source_x64,
                                tmp / f"hadds-{label}-x64.o", FLAGS))
            errors.extend(check(compiler, f"{label}-i686", source_i686,
                                tmp / f"hadds-{label}-i686.o", I686_FLAGS))

    if errors:
        print("avx2-hadds-codegen: FAILED")
        for error in errors:
            print(f"  {error}")
        return 1
    print("avx2-hadds-codegen: OK (native 256-bit vphaddsw on x86-64 and i686)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
