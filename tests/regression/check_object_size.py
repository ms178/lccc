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
DYNAMIC = ROOT / 'tests/regression/builtin_dynamic_object_size.c'
COUNTED = ROOT / 'tests/regression/builtin_object_size_counted.c'
BINDING = ROOT / 'tests/regression/builtin_object_size_binding.c'
FLAGS = ['-std=gnu17', '-Wall', '-Wextra', '-Werror']
ENV = dict(os.environ, CCC_VERIFY_IR='abort', CCC_VERIFY_REGALLOC='1')


def checked(command, *, exit_code=0):
    result = subprocess.run([str(c) for c in command], env=ENV, capture_output=True,
                            timeout=45, check=False)
    if result.returncode != exit_code or result.stderr:
        raise RuntimeError(f'{command}: rc={result.returncode}, expected={exit_code}; '
                           f'{result.stderr.decode(errors="replace")}')
    return result.stdout



def diagnostics(candidate, gcc, work):
    cases = {
        'zero': 'p,0', 'float': 'p,2.9', 'complex': 'p,(1.0+2.0i)',
        'enum': 'p,E', 'local': 'p,k', 'parameter': 'p,n',
        'comma': 'p,(0,2)', 'comma-effects': 'p,(n++,2)',
        'comma-arithmetic': 'p,(n++,1)+1', 'query': 'p,__builtin_constant_p(n)?1:2',
        'negative': 'p,-1', 'large': 'p,17',
        'few': 'p', 'many': 'p,0,1', 'empty': '',
        'integer-pointer': '1,0', 'floating-pointer': '1.0,0',
        'record-pointer': 's,0', 'pointer-mode': 'p,p',
        'record-mode': 'p,s', 'null-pointer': '0,0',
        'cast-mode': 'p,(unsigned char)257', 'negative-fraction': 'p,-0.9',
        'overflow': 'p,4294967297ULL',
        'nan': 'p,__builtin_nan("")', 'infinity': 'p,__builtin_inf()',
        'huge-float': 'p,1e100', 'mask-zero': 'p,(n&0)+1',
        'effectful-mask': 'p,(n++&0)+1', 'effectful-product': 'p,(n++*0)+1',
    }
    count = 0
    for name in ['__builtin_object_size', '__builtin_dynamic_object_size']:
        for label, operands in cases.items():
            source = work / 'diagnostic.c'
            source.write_text('typedef __SIZE_TYPE__ size_t; struct S {int a;}; '
                'size_t f(char *p,int n) {const int k=1; enum {E=3}; struct S s={0}; '
                '(void)p;(void)n;(void)k;(void)s; return ' + name + '(' + operands + '); }\n')
            for opt in ['-O0', '-O2']:
                # GCC diagnoses some mode errors only at expansion, so syntax
                # checking uses the assembly verdict as its semantic oracle.
                ref = subprocess.run([gcc, opt, '-Werror', '-S', str(source), '-o', '/dev/null'],
                    env=ENV, capture_output=True, timeout=45, check=False)
                for driver, _machine, _emulator, _stub in TARGETS.values():
                    for phase in ['-fsyntax-only', '-S']:
                        command = [str(candidate.parent / driver), opt, '-Werror', phase,
                                   str(source), '-o', '/dev/null']
                        result = subprocess.run(command, env=ENV, capture_output=True,
                                                timeout=45, check=False)
                        if (result.returncode == 0) != (ref.returncode == 0):
                            raise RuntimeError(f'{name}/{label}/{opt}/{driver}/{phase}: '
                                f'GCC rc={ref.returncode}: {ref.stderr!r}; candidate '
                                f'rc={result.returncode}: {result.stderr!r}')
                        if result.returncode < 0 or (result.returncode == 0 and result.stderr):
                            raise RuntimeError(f'crash or accepted warning: {command}: {result.stderr!r}')
                        count += 1
    # An explicitly declared compiler interface keeps its immediate constraint.
    # A local function-pointer object with that name is an ordinary binding.
    for name in ['__builtin_object_size', '__builtin_dynamic_object_size']:
        for declaration, expression, good in [
            (f'extern size_t {name}(const void *, int);', f'{name}(p,n)', False),
            (f'extern size_t {name}(const void *, int);', f'{name}(p,1)', True),
            ('', f'({name})(p,1)', True),
        ]:
            source = work / 'declared.c'
            source.write_text('typedef __SIZE_TYPE__ size_t;' + declaration +
                'size_t f(char *p,int n) {(void)n;return ' + expression + ';}\n')
            for opt in ['-O0', '-O2']:
                result = subprocess.run([str(candidate), opt, '-Werror', '-S', str(source), '-o', '/dev/null'],
                    env=ENV, capture_output=True, timeout=45, check=False)
                if (result.returncode == 0) != good or result.returncode < 0:
                    raise RuntimeError(f'declared object query: {source.read_text()} {result.stderr!r}')
                count += 1
    # The newly encountered signed/unsigned conditional warning must be
    # repaired, not hidden by weakening warning flags in the execution test.
    for expression in ['(n ? 24 : 9)', '(n ? 24 : -9)',
                       '(n ? (n ? 1 : 2) : 3)', '(signed char)(n ? 1 : 255)',
                       '(n ? -1 : 0)', '(n ? (unsigned char)255 : 2)']:
        source = work / 'sign-conditional.c'
        source.write_text('int f(unsigned long u,int n) { return u == ' + expression + '; }\n')
        for opt in ['-O0', '-O2']:
            ref = subprocess.run([gcc, opt, '-Werror=sign-compare', '-fsyntax-only', str(source)],
                env=ENV, capture_output=True, timeout=45, check=False)
            for driver, _machine, _emulator, _stub in TARGETS.values():
                result = subprocess.run([str(candidate.parent / driver), opt, '-Werror=sign-compare',
                    '-fsyntax-only', str(source)], env=ENV, capture_output=True, timeout=45, check=False)
                if (result.returncode == 0) != (ref.returncode == 0) or result.returncode < 0:
                    raise RuntimeError(f'conditional sign warning {expression}: '
                        f'GCC {ref.stderr!r}; {driver} {result.stderr!r}')
                count += 1
    return count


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
                    for fixture in [DYNAMIC, BINDING, *([] if cc == args.clang else [COUNTED])]:
                        precise = ['-DTEST_PRECISE_EXTENTS=1'] if cc == candidate else []
                        checked([cc, *FLAGS, *arch, opt, *precise, fixture, '-o', exe])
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
                    for fixture in [DYNAMIC, COUNTED, BINDING]:
                        checked([cc, *FLAGS, opt, '-DTEST_PRECISE_EXTENTS=1',
                                 '-ffreestanding', '-fno-builtin', '-nostdlib', '-static',
                                 fixture, work / 'start.o', '-o', exe])
                        checked([*([emulator] if emulator else []), exe])
                        runs += 1
        diagnostic_count = diagnostics(candidate, args.gcc, work)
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
        dynamic_mutations = [
            (DYNAMIC, 'Q(a, 0)', '(size_t)8', 10),
            (DYNAMIC, 'Q(condition ? a : b, 0)', '(size_t)24', 22),
            (DYNAMIC, 'Q(a + -volatile_index, 0)', '(size_t)24', 41),
            (COUNTED, 'Q(word_sample.data, 0)', '(size_t)4', 22),
        ]
        for fixture, before, after, code in dynamic_mutations:
            text = fixture.read_text()
            if text.count(before) != 1:
                raise RuntimeError(f'dynamic mutation witness drifted: {before}')
            mutant = work / 'dynamic-mutant.c'
            mutant.write_text(text.replace(before, after))
            checked([candidate, *FLAGS, '-O2', '-DTEST_PRECISE_EXTENTS=1',
                     mutant, '-o', work / 'dynamic-mutant'])
            checked([work / 'dynamic-mutant'], exit_code=code)
    print(f'PASS object extents: {runs} execution cells; {diagnostic_count} diagnostics; '
          f'{len(mutations) + len(dynamic_mutations)} mutations detected')
    return 0


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f'FAIL object extents: {error}')
