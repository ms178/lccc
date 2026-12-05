#!/usr/bin/env python3
"""GP-18 aligned alloca: GCC diagnostics, exact runtime values, four-target audit.

Clang 23.1.7 does not implement the GCC max-hint spelling or floating alignment
arguments. It checks the shared subset, not a substituted oracle for those
GNU-specific contracts. Cross execution is freestanding correctness, not timing.
"""
from __future__ import annotations

import argparse
from fractions import Fraction
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from check_library_fold_cross import TARGETS

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'tests/regression/builtin_alloca_aligned.c'
BINDINGS = ROOT / 'tests/regression/builtin_alloca_binding.c'
CONDITIONALS = ROOT / 'tests/regression/conditional_gnu_truth.c'
QUERIES = ROOT / 'tests/regression/constant_query_scope.c'
CONSTRUCTORS = ROOT / 'tests/regression/builtin_complex_components.c'
FLAGS = ['-std=gnu17', '-Wall', '-Wextra', '-Werror', '-fno-pic', '-fno-pie']
# (expression, accepted at O0, accepted with optimization).
DIAGNOSTICS = [
    ('__builtin_alloca(n)', True, True),
    ('__builtin_alloca()', False, False),
    ('__builtin_alloca(n, n)', False, False),
    ('__builtin_alloca_with_align(n, 1 << 9)', True, True),
    ('__builtin_alloca_with_align(n, 512UL)', True, True),
    ('__builtin_alloca_with_align(n, (unsigned char)128)', True, True),
    ('__builtin_alloca_with_align(n, (signed char)128)', False, False),
    ('__builtin_alloca_with_align(n, (unsigned short)66048)', True, True),
    ('__builtin_alloca_with_align(n, (unsigned long)(((unsigned __int128)1 << 64) + 512))', True, True),
    ('__builtin_alloca_with_align(n, 0 ? n++ : 512)', True, True),
    ('__builtin_alloca_with_align(n, __builtin_choose_expr(1, 512, n++))', True, True),
    ('__builtin_alloca_with_align(n, A)', True, True),
    ('__builtin_alloca_with_align(n, 512.5)', True, True),
    ('__builtin_alloca_with_align(n, 512.5L)', True, True),
    ('__builtin_alloca_with_align(n, 1U << 31)', True, True),
    ('__builtin_alloca_with_align(n, sizeof(long long) * 64)', True, True),
    ('__builtin_alloca_with_align(n, c)', False, True),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(c) ? 3 : 512)', True, False),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(c) ? 512 : 3)', False, True),
    ('__builtin_alloca_with_align(n, (__builtin_constant_p(c) ? 128 : 512) * sizeof(char))', True, True),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? n : 512)', True, False),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 512 : 128)', True, False),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 3 : 512)', True, False),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 512 : 3)', False, False),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 512 : 512)', True, True),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 512UL : 512)', True, True),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n) ? 512.0 : 512.0)', True, True),
    ('__builtin_alloca_with_align(n, __builtin_constant_p(n++) ? 512 : 512)', True, True),
    ('__builtin_alloca_with_align(n, (__builtin_constant_p(n) * 0) + 512)', True, True),
    ('__builtin_alloca_with_align(n, __builtin_choose_expr(__builtin_constant_p(n), n, 512))', True, True),
    ('__builtin_alloca_with_align(n, n ? 512 : 512)', True, True),
    ('__builtin_alloca_with_align(n, (n * 0) + 512)', True, True),
    ('__builtin_alloca_with_align(n, n++ ? 512 : 512)', False, False),
    ('__builtin_alloca_with_align(n, vc ? 512 : 512)', False, False),
    ('__builtin_alloca_with_align(n, atomic_value ? 512 : 512)', False, False),
    ('__builtin_alloca_with_align(n, atomic_value * 0 + 512)', False, False),
    ('__builtin_alloca_with_align(n, (n++ * 0) + 512)', False, False),
    ('__builtin_alloca_with_align(n, (vc * 0) + 512)', False, False),
    ('__builtin_alloca_with_align(n, vc)', False, False),
    ('__builtin_alloca_with_align(n, (1, 512))', False, False),
    ('__builtin_alloca_with_align(n, 0)', False, False),
    ('__builtin_alloca_with_align(n, 4)', False, False),
    ('__builtin_alloca_with_align(n, 24)', False, False),
    ('__builtin_alloca_with_align(n, -8)', False, False),
    ('__builtin_alloca_with_align(n, 1ULL << 32)', False, False),
    ('__builtin_alloca_with_align(n, n)', False, False),
    ('__builtin_alloca_with_align(n, (n++, 512))', False, False),
    ('__builtin_alloca_with_align(n)', False, False),
    ('__builtin_alloca_with_align(n, 512, 32)', False, False),
    ('__builtin_alloca_with_align(&n, 128)', False, False),
    ('__builtin_alloca_with_align_and_max(n, 512, 1)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, 0)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, -1)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, 3.5)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, sizeof(n++))', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, c)', False, True),
    ('__builtin_alloca_with_align_and_max(n, 512, __builtin_constant_p(n) ? n : 1)', True, False),
    ('__builtin_alloca_with_align_and_max(n, 512, __builtin_constant_p(n) ? -1 : 4294967295U)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, __builtin_constant_p(n) ? -1L : 4294967295U)', True, False),
    ('__builtin_alloca_with_align_and_max(n, 512, n)', False, False),
    ('__builtin_alloca_with_align_and_max(n, 512, n++)', False, False),
    ('__builtin_alloca_with_align_and_max(n, 512)', False, False),
    ('__builtin_alloca_with_align_and_max(n, 512, 32, 1)', False, False),
]

# The formal size_t conversion projects the REAL component, after the
# component's own casts/rounding. Unknown discarded values are not effects;
# volatile/atomic reads and evaluated calls/increments remain refusals.
COMPLEX_IMMEDIATES = [
    ('512.0 + 3.0i', True),
    ('512.5f + 3.0fi', True),
    ('512.5L + 3.0Li', True),
    ('(_Complex double)512', True),
    ('(_Complex float)(16777217.0 + 1.0i) - 16776704.0', True),
    ('(9007199254740993.0L + 3.0Li) - 9007199254740481.0L', True),
    ('__real__(512.0 + 3.0i)', True),
    ('__imag__(3.0 + 512.0i)', True),
    ('(__SIZE_TYPE__)(512.5 + 3.0i)', True),
    ('-(-512.0 + 3.0i)', True),
    ('~(512.0 + 3.0i)', True),
    ('4.0i * -128.0i', True),
    ('(512.0 + 1.0i) * (1.0 + 0.0i)', True),
    ('(1024.0 + 4.0i) / (2.0 + 0.0i)', True),
    ('(512.0 + 1024.0i) / (1.0 + 2.0i)', True),
    ('(512.0 + 512.0i) / (1.0 + 1.0i)', True),
    ('1024.0i / 2.0i', True),
    ('(1024.0 + 512.0i) / (2.0 + 1.0i)', True),
    ('((134217729.0 + 134217728.0i) * (134217727.0 + 134217728.0i)) + 513.0', True),
    ('((4097.0f + 4096.0fi) * (4095.0f + 4096.0fi)) + 513.0f', True),
    ('((0x1p16000L + 0x1p16000Li) / (0x1p16000L + 0x1p16000Li)) * 512.0L', True),
    ('((0x1p-16000L + 0x1p-16000Li) / (0x1p-16000L + 0x1p-16000Li)) * 512.0L', True),
    ('((_Bool)(0.0 + 3.0i)) * 512', True),
    ('(__real__(512.0 + 3.0i)) + 0', True),
    ('(__imag__(3.0 + 512.0i)) / 2', True),
    ('__builtin_complex(512.0, 3.0)', True),
    ('__builtin_complex(512.0, (double)n)', True),
    ('__builtin_complex(512.0, (double)sizeof(n++))', True),
    ('__builtin_complex(512.0L, 3.0L)', True),
    ('__builtin_complex(512.0, 1.0 + (double)n)', True),
    ('__builtin_complex(512.0, (double)(n + 1))', True),
    ('__builtin_complex(512.0, (double)(n << 1))', True),
    ('__builtin_complex(512.0, (double)(n & 255))', True),
    ('__builtin_complex(512.0, (double)(n / 2))', True),
    ('__builtin_complex(512.0, __builtin_nan(""))', True),
    ('__builtin_complex(512.0, __builtin_inf())', True),
    ('+__builtin_complex(512.0, (double)n)', True),
    ('~__builtin_complex(512.0, (double)n)', True),
    ('(_Complex float)__builtin_complex(512.0, (double)n)', True),
    ('__builtin_complex(512.0, (double)n) + (0.0 + 0.0i)', True),
    ('0 ? (_Complex double)n++ : 512.0 + 3.0i', True),
    ('__builtin_choose_expr(1, 512.0 + 3.0i, (_Complex double)n++)', True),
    ('_Generic(n, unsigned long: 512.0 + 3.0i, default: 3.0 + 512.0i)', True),
    ('0.0 + 512.0i', False),
    ('3.0 + 512.0i', False),
    ('__builtin_complex((double)n, 512.0)', False),
    ('__builtin_complex(512.0, (double)n++)', False),
    ('__builtin_complex(512.0, (double)vc)', False),
    ('__builtin_complex(512.0, (double)atomic_value)', False),
    ('__builtin_complex(512.0, (double)(n++ + 1))', False),
    ('__builtin_complex(512.0, (double)(1 / n))', False),
    ('__builtin_complex(512.0, (double)(n ? n : 3))', False),
    ('-__builtin_complex(-512.0, (double)n)', False),
    ('0.0 + __builtin_complex(512.0, (double)n)', False),
    ('512.0 + __builtin_complex(0.0, (double)n)', False),
    ('__builtin_complex(512.0, (double)n) * 1.0', False),
    ('__builtin_complex(512.0, (double)n) / 1.0', False),
    ('512.0 + (double)n * 1.0i', False),
    ('n ? 512.0 + 1.0i : 512.0 + 2.0i', False),
    ('(1024.0 + 4.0i) / (2.0 + 1.0i)', False),
    ('__real__((0x1p800 + 0x1p800i) * (0x1p800 + 0x1p800i)) + 512.0', False),
    ('__imag__((0x1p800 + 0x1p800i) * (0x1p800 - 0x1p800i)) + 512.0', False),
    ('__real__((0x1p16000L + 0x1p16000Li) * (0x1p16000L + 0x1p16000Li)) + 512.0L', False),
    ('__real__((0x1p-1074 + 0x1p-1074i) * (0.5 + 0.0i)) + 512.0', False),
    ('__real__((0x1p-1074 + 0x1p-1074i) / (2.0 + 0.0i)) + 512.0', False),
    ('__real__((0x1p-1022 + 0.0i) * (0x1.fffffffffffffp-1 + 0.0i)) + 512.0', False),
    ('__real__((1.0 + 0x1p-1074i) * (0.5 + 0.0i)) * 1024.0', False),
    ('__real__((0x1p-1074 + 0x1p-1074i) * (1.0 + 0.0i)) + 512.0', True),
    ('__real__((0x1p-1073 + 0x1p-1073i) * (0.5 + 0.0i)) + 512.0', True),
    ('__real__((1.0 + 0x1p-1074i) * (1.0 + 0.0i)) * 512.0', True),
]
def exact_complex_rounding_cases():
    """Independent rational oracle, not Python's host complex arithmetic.

    Amplify a one-ulp mistake to a non-power-of-two alignment. This catches
    double rounding even when ordinary conversion to size_t would hide it.
    Generated values are normal; hand-written rows cover extreme exponents.
    """
    def power(n):
        return Fraction(2 ** n) if n >= 0 else Fraction(1, 2 ** -n)

    def exponent(value):
        value = abs(value)
        e = value.numerator.bit_length() - value.denominator.bit_length()
        return e - int(value < power(e))

    def rounded(value, precision):
        if not value:
            return value
        quantum = power(exponent(value) - precision + 1)
        scaled = abs(value) / quantum
        integer, rest = divmod(scaled.numerator, scaled.denominator)
        integer += (2 * rest > scaled.denominator
                    or (2 * rest == scaled.denominator and integer % 2))
        return (-1 if value < 0 else 1) * integer * quantum

    def literal(value, suffix):
        value = Fraction(value)
        # Every generated operand/answer is dyadic. This spelling also
        # avoids a decimal parser rounding in the independent oracle.
        assert value.denominator & (value.denominator - 1) == 0
        sign = '-' if value < 0 else ''
        return f'{sign}0x{abs(value.numerator):x}p-{value.denominator.bit_length() - 1}{suffix}'

    for precision, suffix in ((24, 'f'), (53, '')):
        seed = 713
        for operation in ('*', '/'):
            for _ in range(16):
                values = []
                for _ in range(4):
                    seed = (1664525 * seed + 1013904223) & 0xffffffff
                    values.append((1 << (precision // 2)) + (seed % 8191) - 4095)
                a, b, c, d = values
                exact = Fraction(a * c - b * d) if operation == '*' else Fraction(a * c + b * d, c * c + d * d)
                expected = rounded(exact, precision)
                scale = power(precision - 1 - exponent(expected or Fraction(1)))
                left = f'({literal(a, suffix)} + {literal(b, suffix)}i)'
                right = f'({literal(c, suffix)} + {literal(d, suffix)}i)'
                residual = f'(__real__({left} {operation} {right}) - {literal(expected, suffix)})'
                yield f'512.0{suffix} + {residual} * {literal(scale, suffix)}', True


COMPLEX_IMMEDIATES.extend(exact_complex_rounding_cases())
# A left-deep product visits both components of each predecessor. Refusals
# and values need memoization; without it 96 levels require exponential work.
chain = '512.0 + 3.0i'
for _ in range(96):
    chain = f'({chain}) * (1.0 + 0.0i)'
COMPLEX_IMMEDIATES.append((chain, True))
DIAGNOSTICS += [(f'__builtin_alloca_with_align(n, {expr})', valid, valid)
                for expr, valid in COMPLEX_IMMEDIATES]
DIAGNOSTICS += [
    ('__builtin_alloca_with_align_and_max(n, 512, 3.5 + 8.0i)', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, __builtin_complex(3.5, (double)n))', True, True),
    ('__builtin_alloca_with_align_and_max(n, 512, __builtin_complex(3.5, (double)n++))', False, False),
]


def invoke(command, env):
    result = subprocess.run([str(x) for x in command], env=env, capture_output=True, timeout=90)
    return result


def checked(command, env):
    result = invoke(command, env)
    if result.returncode or result.stderr:
        raise RuntimeError(f'{command}: rc={result.returncode}, stderr={result.stderr.decode(errors="replace")}')
    return result.stdout


def diagnose(cc, tmp, env):
    count = 0
    for opt, phase in ((o, p) for o in ('-O0', '-O2') for p in ('-S', '-fsyntax-only')):
        for index, (expr, plain, optimized) in enumerate(DIAGNOSTICS):
            src = tmp / 'diagnostic.c'
            src.write_text('enum { A = 512 }; static const int c = 512; static const volatile int vc = 512; static _Atomic int atomic_value;\n'
                           'void f(unsigned long n) { void *p = ' + expr + '; '
                           '__asm__ volatile("" :: "r"(p) : "memory"); }\n')
            # The unused const declaration is intentional in the matrix.
            result = invoke([cc, opt, '-Werror', phase, src, '-o', tmp / 'diagnostic.s'], env)
            want = plain if opt == '-O0' else optimized
            if (result.returncode == 0) != want or (want and result.stderr):
                raise RuntimeError(f'{cc} {opt} {phase} diagnostic row {index} {expr}: '
                                   f'expected accept={want}, rc={result.returncode}: '
                                   f'{result.stderr.decode(errors="replace")}')
            if want and phase == '-S' and '__builtin_alloca' in (tmp / 'diagnostic.s').read_text():
                raise RuntimeError(f'{cc}: accepted stack intrinsic escaped as a library call: {expr}')
            if not want and (result.returncode < 0 or b'panic' in result.stderr.lower()):
                raise RuntimeError(f'{cc}: invalid call crashed the compiler')
            count += 1
    # Explicit declarations used to bypass the immediate checks and could
    # reach lowering as an unresolved library call (or an unchecked max).
    for name, extra_types, values in [
        ('__builtin_alloca_with_align', ', __SIZE_TYPE__', ('n', '512')),
        ('__builtin_alloca_with_align_and_max', ', __SIZE_TYPE__, __SIZE_TYPE__', ('512, n', '512, 1')),
    ]:
        for index, value in enumerate(values):
            src = tmp / 'declared.c'
            src.write_text(f'extern void *{name}(__SIZE_TYPE__{extra_types});\n'
                           f'void f(__SIZE_TYPE__ n) {{ void *p = {name}(n, {value}); '
                           '__asm__ volatile("" :: "r"(p) : "memory"); }\n')
            for phase in ('-S', '-fsyntax-only'):
                result = invoke([cc, '-O2', '-Werror', phase, src, '-o', tmp / 'declared.s'], env)
                want = index == 1
                if (result.returncode == 0) != want or (want and result.stderr):
                    raise RuntimeError(f'{cc} explicit declaration {name}/{value}: {result.stderr!r}')
                if not want and (result.returncode < 0 or b'error:' not in result.stderr):
                    raise RuntimeError(f'{cc}: missing an ordinary constraint diagnostic')
                count += 1
    for args, want in [('1.0f, 2.0f', True), ('1.0, 2.0', True), ('1.0L, 2.0L', True),
                       ('', False), ('1.0', False), ('1.0, 2.0, 3.0', False),
                       ('1, 2', False), ('1.0f, 2.0', False), ('1.0, 2.0L', False),
                       ('1.0, &n', False)]:
        src = tmp / 'constructor.c'
        src.write_text(f'void f(unsigned long n) {{ (void)__builtin_complex({args}); }}\n')
        for opt in ('-O0', '-O2'):
            for phase in ('-S', '-fsyntax-only'):
                result = invoke([cc, opt, '-Werror', phase, src, '-o', tmp / 'constructor.s'], env)
                if (result.returncode == 0) != want or (want and result.stderr):
                    raise RuntimeError(f'{cc} constructor {args}: {result.stderr!r}')
                if not want and (result.returncode < 0 or b'error:' not in result.stderr
                                 or b'panic' in result.stderr.lower()):
                    raise RuntimeError(f'{cc}: invalid constructor did not produce an ordinary diagnostic')
                count += 1
    return count


def runtime(cc, tmp, env, *, shared=False, flags=(), source=SOURCE):
    count = 0
    for opt in ('-O0', '-O1', '-O2', '-O3', '-Os'):
        binary = tmp / 'alloca-test'
        query_flags = [f'-DEXPECT_OBJECT_QUERY={int(opt != "-O0")}'] if source == QUERIES else []
        checked([cc, *FLAGS, *flags, opt, *query_flags, *(['-DSHARED_CLANG'] if shared else []),
                 '-no-pie', source, '-o', binary], env)
        try:
            checked([binary], env)
        except RuntimeError as error:
            raise RuntimeError(f'{cc} {opt} {flags} {source.name}: {error}') from error
        count += 1
    return count


def quad_test_runtime(clang, tmp, env):
    if not clang:
        raise RuntimeError('four-target long-double execution requires the exact Clang test-runtime builder')
    source = ROOT / 'tests/regression/fixtures/compiler_rt_quad'
    objects = {}
    for arch in ('aarch64', 'riscv64'):
        objects[arch] = []
        for name in ('floatunditf', 'fixunstfdi', 'addtf3', 'subtf3', 'comparetf2', 'fp_mode'):
            obj = tmp / f'{arch}-{name}.o'
            checked([clang, f'--target={arch}-linux-gnu', '-O2', '-ffreestanding',
                     '-fno-builtin', '-Wall', '-Wextra', '-Werror', '-fno-pic', '-fno-pie',
                     '-c', source / f'{name}.c', '-o', obj], env)
            objects[arch].append(obj)
    return objects


def cross(candidate, tmp, env, *, source=SOURCE, runtime_objects, clang):
    count = 0
    for arch, (driver, machine, emulator, stub) in TARGETS.items():
        cc = candidate if arch == 'x86_64' else candidate.with_name(driver)
        executor = [shutil.which(emulator)] if emulator else []
        if not cc.is_file() or (executor and not executor[0]):
            raise RuntimeError(f'missing required compiler/emulator: {arch}')
        startup = tmp / 'start.s'
        startup.write_text(stub)
        start_obj = tmp / 'start.o'
        checked([cc, '-c', startup, '-o', start_obj], env)
        for opt in ('-O0', '-O2', '-O3', '-Os'):
            obj, exe = tmp / 'alloca.o', tmp / 'alloca'
            query_flags = [f'-DEXPECT_OBJECT_QUERY={int(opt != "-O0")}'] if source == QUERIES else []
            checked([cc, *FLAGS, '-ffreestanding', opt, *query_flags, '-c', source, '-o', obj], env)
            checked([cc, '-nostdlib', '-static', start_obj, obj, *runtime_objects.get(arch, ()), '-o', exe], env)
            header = checked(['readelf', '-h', exe], env).decode()
            segments = checked(['readelf', '-l', exe], env).decode()
            if machine not in header or 'INTERP' in segments:
                raise RuntimeError(f'wrong architecture/loader for {arch}')
            try:
                checked([*executor, exe], env)
            except RuntimeError as error:
                raise RuntimeError(f'{arch} {opt} {source.name}: {error}') from error
            count += 1
        # An independent compiler exercises the same helper ABI and witness;
        # QEMU correctness is not counted as a native performance result.
        if arch in runtime_objects and source in (SOURCE, CONSTRUCTORS):
            for opt in ('-O0', '-O2'):
                shared = ['-DSHARED_CLANG'] if source == SOURCE else []
                checked([clang, f'--target={arch}-linux-gnu', *FLAGS, '-ffreestanding',
                         opt, *shared, '-c', source, '-o', obj], env)
                checked([cc, '-nostdlib', '-static', start_obj, obj, *runtime_objects[arch], '-o', exe], env)
                checked([*executor, exe], env)
                count += 1
    return count


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc', default='target/fastbuild/lccc')
    ap.add_argument('--gcc', default='gcc-16')
    ap.add_argument('--clang')
    ap.add_argument('--m32', action='store_true')
    ap.add_argument('--cross', action='store_true')
    args = ap.parse_args()
    env = dict(os.environ, CCC_VERIFY_IR='abort', CCC_VERIFY_REGALLOC='1')
    env.pop('CCC_DISABLE_PASSES', None)
    candidate = Path(args.lccc).resolve()
    if checked([args.gcc, '-dumpfullversion'], env).strip() != b'16.2.0':
        raise ValueError('requires exact GCC 16.2.0')
    if args.clang and checked([args.clang, '-dumpversion'], env).strip() != b'23.1.7':
        raise ValueError('requires exact Clang 23.1.7')
    with tempfile.TemporaryDirectory(prefix='lccc-aligned-alloca-') as td:
        tmp = Path(td)
        diagnostics = diagnose(args.gcc, tmp, env) + diagnose(candidate, tmp, env)
        runs = bindings = choices = queries = constructors = 0
        for flags in ([(), ('-m32',)] if args.m32 else [()]):
            for cc in (args.gcc, candidate):
                runs += runtime(cc, tmp, env, flags=flags)
                constructors += runtime(cc, tmp, env, flags=flags, source=CONSTRUCTORS)
                bindings += runtime(cc, tmp, env, flags=flags, source=BINDINGS)
                choices += runtime(cc, tmp, env, flags=flags, source=CONDITIONALS)
                # Query propagation is GCC-specific; Clang's O0/file-scope
                # answers differ and are not an oracle for this contract.
                queries += runtime(cc, tmp, env, flags=flags, source=QUERIES)
            if args.clang:
                runs += runtime(args.clang, tmp, env, flags=flags, shared=True)
                constructors += runtime(args.clang, tmp, env, flags=flags, source=CONSTRUCTORS)
                choices += runtime(args.clang, tmp, env, flags=flags, source=CONDITIONALS)
        # Explicit builtins remain available when ordinary libc inference is off.
        runs += runtime(candidate, tmp, env, flags=('-fno-builtin', '-ffreestanding'))
        bindings += runtime(candidate, tmp, env, flags=('-fno-builtin', '-ffreestanding'), source=BINDINGS)
        choices += runtime(candidate, tmp, env, flags=('-fno-builtin', '-ffreestanding'), source=CONDITIONALS)
        queries += runtime(candidate, tmp, env, flags=('-fno-builtin', '-ffreestanding'), source=QUERIES)
        if args.cross:
            support = dict(runtime_objects=quad_test_runtime(args.clang, tmp, env), clang=args.clang)
            runs += cross(candidate, tmp, env, **support)
            constructors += cross(candidate, tmp, env, source=CONSTRUCTORS, **support)
            bindings += cross(candidate, tmp, env, source=BINDINGS, **support)
            choices += cross(candidate, tmp, env, source=CONDITIONALS, **support)
            queries += cross(candidate, tmp, env, source=QUERIES, **support)
        # Independent wrong-value mutations prove that neither a file-scope
        # nor an O0 local query may silently fall back to ordinary value folding.
        for old, new, status in (
            ('static int file_query = __builtin_constant_p(file_constant);',
             'static int file_query = 1;', 1),
            ('return __builtin_constant_p(value);', '(void)value; return 1;', 2),
        ):
            text = QUERIES.read_text()
            assert text.count(old) == 1
            mutant = tmp / 'query-mutant.c'
            mutant.write_text(text.replace(old, new))
            binary = tmp / 'query-mutant'
            checked([args.gcc, *FLAGS, '-O0', '-DEXPECT_OBJECT_QUERY=0', '-no-pie', mutant, '-o', binary], env)
            if invoke([binary], env).returncode != status:
                raise RuntimeError('query-context self-check missed a wrong-value mutation')
        # Independent failures for the constructor's wide component and
        # signed-zero contracts; the fixture must not pass with either erased.
        for old, new, status in (
            ('return __builtin_complex(read_l(0), read_l(1));',
             'return __builtin_complex((long double)(double)read_l(0), (long double)(double)read_l(1));', 3),
            ('real_d = -0.0;', 'real_d = 0.0;', 5),
        ):
            text = CONSTRUCTORS.read_text()
            assert text.count(old) == 1
            mutant = tmp / 'constructor-mutant.c'
            mutant.write_text(text.replace(old, new))
            binary = tmp / 'constructor-mutant'
            checked([args.gcc, *FLAGS, '-O2', '-no-pie', mutant, '-o', binary], env)
            if invoke([binary], env).returncode != status:
                raise RuntimeError('constructor self-check missed a wrong-value mutation')
        # The self-check must detect a mismatched byte, not merely run to exit 0.
        mutant = tmp / 'mutant.c'
        needle = 'if (p[i] != (unsigned char)(tag + i * 13)) return 1;'
        assert SOURCE.read_text().count(needle) == 1
        mutant.write_text(SOURCE.read_text().replace(needle, needle.replace('!=', '==')))
        binary = tmp / 'mutant'
        checked([args.gcc, *FLAGS, '-O2', '-no-pie', mutant, '-o', binary], env)
        if invoke([binary], env).returncode != 1:
            raise RuntimeError('self-check failed to detect the byte-comparison mutation')
    print(f'PASS aligned alloca: {diagnostics} diagnostics, {runs} allocation runtime modes '
          f'(258 sizes each), {bindings} binding runtime modes, {choices} typed conditional modes, '
          f'{queries} query-context modes, {constructors} constructor modes, '
          f'exact max hints and five detected mutations')


if __name__ == '__main__':
    main()
