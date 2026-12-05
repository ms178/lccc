#!/usr/bin/env python3
"""Differential correctness and negative control for the zlib-ng match kernel.

This is not a performance benchmark. GCC 16.2 and LCCC must agree at four
optimization levels; --m32 also requires the executable i686 multilib. The
kernel itself checks every mismatch offset and alignment against a byte-wise
reference. A deliberately broken GCC build must trip that self-check.
"""
from __future__ import annotations

import argparse
import os
import re
import signal
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/benchmark/programs/zlib_ng_compare256.c"
EXPECTED = b"zlib_ng_compare256 checksum=10322246725779703789\n"
GUARDS = ROOT / "tests/regression/fixtures/zlib/compare256_guard.c"
SHAPES = ROOT / "tests/regression/bounded_scan_shapes.c"
ENV = dict(os.environ, CCC_VERIFY_IR='abort', CCC_VERIFY_REGALLOC='1')
ENV.pop('CCC_DISABLE_PASSES', None)
ENV.pop('CCC_EARLY_EXIT_UNROLL_FACTOR', None)


def run(command: list[str], *, timeout: int = 30, env=None) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(command, capture_output=True, timeout=timeout, check=False, env=ENV if env is None else env)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise RuntimeError(f"cannot execute {command!r}: {error}") from error


def compile_one(compiler: str, source: Path, output: Path, flags: list[str]) -> None:
    result = run([compiler, *flags, "-DPASSES=2", str(source), "-o", str(output)])
    if result.returncode or result.stderr or not output.is_file():
        raise RuntimeError(f"{compiler} {flags}: compile failed ({result.returncode}): "
                           f"{result.stderr.decode(errors='replace')}")


def guard_pages(compiler, work, flags, *, env=None, source=SOURCE, expected_exit=0):
    obj, binary = work / 'kernel.o', work / 'guard'
    commands = [
        [compiler, *flags, '-DPASSES=2', '-Dmain=benchmark_main', '-c', str(source), '-o', str(obj)],
        [compiler, *flags, '-no-pie', str(GUARDS), str(obj), '-o', str(binary)],
        [str(binary)],
    ]
    for index, command in enumerate(commands):
        result = run(command, env=env)
        want = expected_exit if index == len(commands) - 1 else 0
        if result.returncode != want or result.stderr:
            raise RuntimeError(f'guard-page command {command}: rc={result.returncode}, '
                               f'{result.stderr.decode(errors="replace")}')


def unroll_control(compiler, work):
    off = ENV | {'CCC_DISABLE_PASSES': 'early_exit_unroll'}
    counts = {}
    shared = ENV | {'CCC_DISABLE_PASSES': 'early_exit_return'}
    modes = [('-O2', ENV, 'on'), ('-O2', off, 'off'),
             ('-O2', shared, 'shared'), ('-Os', ENV, 'size')]
    modes += [('-O2', ENV | {'CCC_EARLY_EXIT_UNROLL_FACTOR': str(factor)}, f'factor{factor}')
              for factor in (1, 2, 4, 8)]
    modes += [('-Os', ENV | {'CCC_EARLY_EXIT_UNROLL_FACTOR': '8'}, 'size-override'),
              ('-O2', off | {'CCC_EARLY_EXIT_UNROLL_FACTOR': '8'}, 'disabled-override'),
              ('-O2', ENV | {'CCC_EARLY_EXIT_UNROLL_FACTOR': '3'}, 'invalid-factor'),
              ('-O2', ENV | {'CCC_EARLY_EXIT_UNROLL_FACTOR': 'bogus'}, 'invalid-text')]
    for opt, env, label in modes:
        assembly = work / f'unroll-{label}.s'
        result = run([compiler, opt, '-S', str(SOURCE), '-o', str(assembly)], env=env)
        if result.returncode or result.stderr:
            raise RuntimeError(f'unroll control failed to compile: {result.stderr!r}')
        match = re.search(r'^zlib_compare256_64:.*?^\.size zlib_compare256_64,[^\n]*$',
                          assembly.read_text(), re.M | re.S)
        if not match:
            raise RuntimeError('missing compare256 codegen witness')
        counts[label] = len(re.findall(r'^\s*cmpq\b', match.group(), re.M))
        if label in ('on', 'factor2', 'factor4'):
            if re.search(r'^\s*pushq\b', match.group(), re.M):
                raise RuntimeError('compact scan exits regressed to callee-saved register homes')
            scans = len(re.findall(r'^\s*(?:tzcntq|bsfq)\b', match.group(), re.M))
            if scans != counts[label]:
                raise RuntimeError('each guarded exit must have its own nonzero bit-scan refinement')
    expected = {'on': 2, 'off': 1, 'shared': 2, 'size': 1,
                'factor1': 1, 'factor2': 2, 'factor4': 4, 'factor8': 8,
                'size-override': 1, 'disabled-override': 1, 'invalid-factor': 2, 'invalid-text': 2}
    if counts != expected:
        raise RuntimeError(f'bounded O2 unroll/disable/size contract changed: {counts}')
    for opt, env, _ in modes:
        guard_pages(compiler, work, [opt], env=env)
    guard_pages(compiler, work, ['-O2'], env=off)
    guard_pages(compiler, work, ['-O2'], env=shared)
    result = work / 'disabled'
    compiled = run([compiler, '-O2', '-DPASSES=2', str(SOURCE), '-o', str(result)], env=off)
    if compiled.returncode or compiled.stderr:
        raise RuntimeError(f'disabled unroll compile failed: {compiled.stderr!r}')
    executed = run([str(result)])
    if executed.returncode or executed.stdout != EXPECTED or executed.stderr:
        raise RuntimeError('disabled unroll lost the canonical checksum')
    return counts


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lccc", default="target/fastbuild/lccc")
    parser.add_argument("--gcc", default="gcc-16")
    parser.add_argument("--clang", help="optional Clang 23.1.7 executable")
    parser.add_argument("--m32", action="store_true", help="require executable i686 multilib")
    args = parser.parse_args()
    version = run([args.gcc, "-dumpfullversion"])
    if version.returncode or version.stdout.strip() != b"16.2.0":
        raise RuntimeError(f"expected GCC 16.2.0, got {version.stdout!r} {version.stderr!r}")
    compilers = [("gcc", args.gcc), ("lccc", str(Path(args.lccc).resolve()))]
    if args.clang:
        version = run([args.clang, "--version"])
        if version.returncode or not re.search(rb"clang version 23\.1\.7\b", version.stdout):
            raise RuntimeError(f"expected Clang 23.1.7, got {version.stdout!r}")
        compilers.append(("clang", args.clang))
    count = 0
    with tempfile.TemporaryDirectory(prefix="lccc-zlib-compare256-") as directory:
        work = Path(directory)
        for arch in ([], ["-m32"]) if args.m32 else ([],):
            for label, compiler in compilers:
                for opt in ("-O0", "-O2", "-O3", "-Os"):
                    binary = work / f"{label}-{opt[1:]}-{'32' if arch else '64'}"
                    compile_one(compiler, SOURCE, binary, [*arch, opt])
                    result = run([str(binary)])
                    if result.returncode or result.stdout != EXPECTED or result.stderr:
                        raise RuntimeError(f"{label} {arch} {opt}: execution mismatch: "
                                           f"rc={result.returncode}, stdout={result.stdout!r}, "
                                           f"stderr={result.stderr!r}")
                    guard_pages(compiler, work, [*arch, opt])
                    compile_one(compiler, SHAPES, work / 'shapes', [*arch, opt, '-Wall', '-Wextra', '-Werror'])
                    shapes = run([str(work / 'shapes')])
                    if shapes.returncode or shapes.stdout or shapes.stderr:
                        raise RuntimeError(f'{label} {arch} {opt}: held-out scan shapes failed: {shapes}')
                    count += 1
        counts = unroll_control(str(Path(args.lccc).resolve()), work)
        original = SOURCE.read_text()
        needle = "    return MATCH_LENGTH;\n}"
        if original.count(needle) != 1:
            raise RuntimeError("negative-control mutation no longer identifies the kernel return")
        mutant = work / "mutant.c"
        mutant.write_text(original.replace(needle, "    return MATCH_LENGTH - 1;\n}", 1))
        binary = work / "mutant"
        compile_one(args.gcc, mutant, binary, ["-O2"])
        result = run([str(binary)])
        if result.returncode != 2 or result.stdout:
            raise RuntimeError(f"negative control escaped self-check: rc={result.returncode}, "
                               f"stdout={result.stdout!r}, stderr={result.stderr!r}")
        # A genuine speculative read must fault at the protected boundary;
        # a return-value mutation alone cannot establish that oracle's strength.
        needle = "        uint64_t sv, mv, diff;"
        if original.count(needle) != 1:
            raise RuntimeError('speculative-load mutation lost its source witness')
        speculative = work / 'speculative.c'
        speculative.write_text(original.replace(needle, needle +
            "\n        volatile unsigned char too_far = src0[8]; (void)too_far;", 1))
        guard_pages(args.gcc, work, ['-O2'], source=speculative, expected_exit=-signal.SIGSEGV)
    print(f"PASS: zlib-ng compare256: {count} cross-compiler/optimization/ABI runs; "
          "exhaustive offsets/alignments, guarded tails, seven held-out shapes; "
          f"unroll controls {counts}, detected return-value and speculative-load mutations")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except RuntimeError as error:
        raise SystemExit(f"FAIL: {error}")
