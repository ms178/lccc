#!/usr/bin/env python3
"""GP-18 exact object-extent contracts, native and freestanding four-target.

The GCC/Clang oracles differ in optimization-time precision and in their
handling of effects in an unevaluated query. Tests assert exact extents only
where independently known; the GCC-specific effect rule is marked in source.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from check_alloca_builtins import TARGETS

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'tests/regression/builtin_object_size.c'
FLAGS = ['-std=gnu17', '-Wall', '-Wextra', '-Werror']
ENV = dict(os.environ, CCC_VERIFY_IR='abort', CCC_VERIFY_REGALLOC='1')


def checked(command, *, exit_code=0):
    result = subprocess.run([str(c) for c in command], env=ENV, capture_output=True,
                            timeout=45, check=False)
    if result.returncode != exit_code or result.stderr:
        raise RuntimeError(f'{command}: rc={result.returncode}, expected={exit_code}; '
                           f'{result.stderr.decode(errors="replace")}')
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--lccc', default='target/fastbuild/lccc')
    parser.add_argument('--gcc', default='gcc-16')
    parser.add_argument('--clang', required=True)
    parser.add_argument('--cross', action='store_true')
    args = parser.parse_args()
    if checked([args.gcc, '-dumpfullversion']).strip() != b'16.2.0':
        raise RuntimeError('expected exact GCC 16.2.0')
    if not re.search(rb'clang version 23\.1\.7\b', checked([args.clang, '--version'])):
        raise RuntimeError('expected exact Clang 23.1.7')
    candidate = Path(args.lccc).resolve()
    runs = 0
    with tempfile.TemporaryDirectory(prefix='lccc-object-size-') as tmp:
        work = Path(tmp)
        for cc in [args.gcc, args.clang, candidate]:
            for arch in [[], ['-m32']]:
                for opt in ['-O0', '-O2', '-O3', '-Os']:
                    exe = work / f'extent-{Path(cc).name}-{opt[1:]}-{32 if arch else 64}'
                    checked([cc, *FLAGS, *arch, opt, SOURCE, '-o', exe])
                    checked([exe])
                    runs += 1
        if args.cross:
            for target, (driver, _machine, emulator, stub) in TARGETS.items():
                cc = candidate.parent / driver
                start = work / 'start.s'
                start.write_text(stub)
                checked([cc, '-c', start, '-o', work / 'start.o'])
                for opt in ['-O0', '-O2', '-O3', '-Os']:
                    exe = work / 'cross'
                    checked([cc, *FLAGS, opt, '-ffreestanding', '-fno-builtin',
                             '-nostdlib', '-static', SOURCE, work / 'start.o', '-o', exe])
                    checked([*([emulator] if emulator else []), exe])
                    runs += 1
        text = SOURCE.read_text()
        mutations = [
            ('BOS(bytes, 0)', '(size_t)8', 1),
            ('BOS((void *)(unsigned long)(unsigned char)(unsigned long)a, 0)', '(size_t)24', 10),
            ('BOS(f.bytes, 0)', '(size_t)8', 24),
        ]
        for before, after, code in mutations:
            if text.count(before) != 1:
                raise RuntimeError(f'mutation witness drifted: {before}')
            mutant = work / 'mutant.c'
            mutant.write_text(text.replace(before, after))
            checked([args.gcc, *FLAGS, '-O2', mutant,
                     '-o', work / 'mutant'])
            checked([work / 'mutant'], exit_code=code)
    print(f'PASS object extents: {runs} execution cells; {len(mutations)} mutations detected')
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f'FAIL object extents: {error}')
