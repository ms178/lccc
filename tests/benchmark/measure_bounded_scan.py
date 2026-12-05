#!/usr/bin/env python3
"""Price bounded scan unroll budgets against an unchanged kernel and driver.

The exact GCC/Clang/ICX trio is required in hosted mode (--icx). Local runs may
omit ICX but cannot claim that comparison. These are kernel measurements, not
compression throughput; QEMU is never used for timings. Raw samples stay in
scratch/CI artifacts, not checked-in engineering evidence.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / 'tests/benchmark/programs/zlib_ng_compare256.c'
DRIVER = ROOT / 'tests/benchmark/fixtures/bounded_scan_driver.c'
GUARD = ROOT / 'tests/regression/fixtures/zlib/compare256_guard.c'
MODES = ('early', 'late', 'equal', 'mixed')


def checked(command, env):
    result = subprocess.run([str(x) for x in command], capture_output=True, env=env, timeout=120)
    if result.returncode or result.stderr:
        raise RuntimeError(f'{command}: rc={result.returncode}: {result.stderr.decode(errors="replace")}')
    return result.stdout.decode()


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def parse_sample(text, mode, passes):
    elapsed, calls, checksum = map(int, text.split())
    positions = [[c % 8 for c in range(64)], [248 + c % 8 for c in range(64)],
                 [256] * 64, [(c * 73) % 256 if c != 63 else 256 for c in range(64)]][mode]
    if elapsed <= 0 or calls != passes * 64 or checksum != passes * sum(p + c for c, p in enumerate(positions)):
        raise ValueError('timing driver returned an invalid time/call count/checksum')
    return elapsed / calls


def summary(samples):
    median = statistics.median(samples)
    return {'median': median, 'min': min(samples), 'max': max(samples),
            'relative_mad': statistics.median(abs(x - median) for x in samples) / median,
            'samples': samples}


def link_executable(arm, compilers, kernel, helper, target, env):
    # ICX's object can reference _intel_fast_memcpy even when the timed
    # function itself is inline-only. Let its driver supply the runtime;
    # keep the SAME GCC-built helper object and unchanged kernel in every arm.
    driver = compilers['icx'] if arm == 'icx' else compilers['gcc']
    checked([driver, '-no-pie', kernel, helper, '-o', target], env)
    return driver


def measurement_env(source):
    # Remove inherited experiments, not the authenticated runtime selected by
    # ci_export_gcc_runtime.sh. A private sysroot is toolchain configuration.
    env = {k: v for k, v in source.items()
           if k == 'LCCC_SYSROOT' or not k.startswith(('CCC_', 'LCCC_'))}
    env.update(CCC_VERIFY_IR='abort', CCC_VERIFY_REGALLOC='1')
    return env


@contextmanager
def saved_record(output, record):
    """Retain an explicitly incomplete receipt if compilation/correctness fails."""
    output = Path(output)
    output.parent.mkdir(parents=True, exist_ok=True)
    try:
        yield
    except Exception as error:
        record['failure'] = f'{type(error).__name__}: {error}'
        raise
    finally:
        output.write_text(json.dumps(record, indent=2) + '\n')


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc', default='target/fastbuild/lccc')
    ap.add_argument('--baseline', required=True)
    ap.add_argument('--gcc', default='gcc-16')
    ap.add_argument('--clang', required=True)
    ap.add_argument('--icx')
    ap.add_argument('--rounds', type=int, default=11)
    ap.add_argument('--passes', type=int, default=262144)
    ap.add_argument('--native', action='store_true')
    ap.add_argument('--json', required=True)
    args = ap.parse_args()
    if args.rounds < 9 or not 1 <= args.passes <= 10000000:
        raise ValueError('at least nine paired rounds and a valid positive work size are required')
    env = measurement_env(os.environ)
    compilers = {'candidate': args.lccc, 'baseline': args.baseline,
                 'gcc': args.gcc, 'clang': args.clang}
    if args.icx:
        compilers['icx'] = args.icx
    compilers = {k: str(Path(shutil.which(v) or v).resolve()) for k, v in compilers.items()}
    identities = {k: {'path': p, 'sha256': digest(p), 'version': checked([p, '--version'], env).splitlines()[0]}
                  for k, p in compilers.items()}
    if checked([compilers['gcc'], '-dumpfullversion'], env).strip() != '16.2.0':
        raise ValueError('requires GCC 16.2.0')
    if checked([compilers['clang'], '-dumpversion'], env).strip() != '23.1.7':
        raise ValueError('requires Clang 23.1.7')
    if args.icx and not re.search(r'Compiler 2026\.2(?:\.\d+)?\b', identities['icx']['version']):
        raise ValueError('requires Intel PPA ICX 2026.2')
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    flags = ['-std=gnu17', '-Wall', '-Wextra', '-Werror', '-fno-pie', '-fno-pic']
    if args.native:
        flags.append('-march=native')
    arms = [(name, cc, '-O2', {}) for name, cc in compilers.items()]
    arms += [('disabled', compilers['candidate'], '-O2', {'CCC_DISABLE_PASSES': 'early_exit_unroll'}),
             ('o3', compilers['candidate'], '-O3', {}),
             ('shared_exit', compilers['candidate'], '-O2', {'CCC_DISABLE_PASSES': 'early_exit_return'})]
    arms += [(f'factor{n}', compilers['candidate'], '-O2', {'CCC_EARLY_EXIT_UNROLL_FACTOR': str(n)})
             for n in (1, 2, 4, 8)]
    record = {'complete': False, 'scope': 'same-kernel x86-64 native execution; not whole-program speed',
              'host': platform.platform(), 'cpu': cpu,
              'cpu_model': next((s.split(':', 1)[1].strip() for s in Path('/proc/cpuinfo').read_text().splitlines()
                                 if s.startswith('model name')), 'unknown'),
              'compilers': identities, 'flags': flags, 'rounds': args.rounds, 'passes': args.passes,
              'source_sha256': digest(SOURCE), 'driver_sha256': digest(DRIVER), 'objects': {},
              'round_order': [], 'ns_per_call': {}, 'paired_candidate_ratios': {}}
    with saved_record(args.json, record), tempfile.TemporaryDirectory(prefix='lccc-scan-budgets-') as tmp:
        p = Path(tmp)
        driver, guard, control = p / 'driver.o', p / 'guard.o', p / 'control.o'
        for src, obj in [(DRIVER, driver), (GUARD, guard)]:
            checked([compilers['gcc'], *flags, '-O2', '-c', src, '-o', obj], env)
        control_src = p / 'control.c'
        control_src.write_text('int benchmark_main(void); int main(void) { return benchmark_main(); }\n')
        checked([compilers['gcc'], *flags, '-O2', '-c', control_src, '-o', control], env)
        executables = {}
        for name, cc, opt, extra in arms:
            record['active_arm'] = name
            arm_env = env | extra
            obj, asm, exe = p / f'{name}.o', p / f'{name}.s', p / name
            common = [cc, *flags, opt, '-DPASSES=2', '-Dmain=benchmark_main']
            checked([*common, '-c', SOURCE, '-o', obj], arm_env)
            checked([*common, '-S', SOURCE, '-o', asm], arm_env)
            for label, helper in [('guard', guard), ('control', control), ('timer', driver)]:
                target = exe if label == 'timer' else p / f'{name}-{label}'
                link_driver = link_executable(name, compilers, obj, helper, target, env)
                if label != 'timer':
                    output = checked([target], env)
                    expected = '' if label == 'guard' else 'zlib_ng_compare256 checksum=10322246725779703789\n'
                    if output != expected:
                        raise ValueError(f'{name} failed {label}: {output!r}')
            symbol = next(line for line in checked(['nm', '-S', obj], env).splitlines()
                          if line.endswith(' zlib_compare256_64'))
            record['objects'][name] = {'sha256': digest(obj), 'symbol_bytes': int(symbol.split()[1], 16),
                                       'flags': [*flags, opt], 'env': extra, 'link_driver': link_driver}
            if name.startswith('factor') or name in ('candidate', 'disabled'):
                kernel = re.search(r'^zlib_compare256_64:.*?^\.size zlib_compare256_64,[^\n]*$',
                                   asm.read_text(), re.M | re.S)
                if not kernel:
                    raise ValueError(f'missing assembly witness: {name}')
                count = len(re.findall(r'^\s*cmpq\b', kernel.group(), re.M))
                wanted = int(name[6:]) if name.startswith('factor') else 1 if name == 'disabled' else None
                if wanted is not None and count != wanted:
                    raise ValueError(f'{name} did not take effect: {count} word comparisons, expected {wanted}')
                record['objects'][name]['word_comparisons'] = count
                record['objects'][name]['callee_saved_pushes'] = len(re.findall(r'^\s*pushq\b', kernel.group(), re.M))
            executables[name] = exe
        record.pop('active_arm')
        samples = {mode: {name: [] for name in executables} for mode in MODES}
        # Warm every executable/distribution before collecting paired samples.
        for mode in range(4):
            for exe in executables.values():
                parse_sample(checked([exe, mode, 4096], env), mode, 4096)
        rng = random.Random(20261203)
        for _ in range(args.rounds):
            order = [(mode, name) for mode in range(4) for name in executables]
            rng.shuffle(order)
            record['round_order'].append(order)
            for mode, name in order:
                value = parse_sample(checked([executables[name], mode, args.passes], env), mode, args.passes)
                samples[MODES[mode]][name].append(value)
        for mode in MODES:
            record['ns_per_call'][mode] = {name: summary(values) for name, values in samples[mode].items()}
            record['paired_candidate_ratios'][mode] = {
                name: summary([a / b for a, b in zip(samples[mode]['candidate'], values)])
                for name, values in samples[mode].items() if name != 'candidate'}
            print(mode, 'ns/call', ' '.join(f'{name}={statistics.median(v):.3f}' for name, v in samples[mode].items()))
        record['complete'] = True
    print('PASS: exact values and guarded tails for every arm; paired timing samples saved to', args.json)


if __name__ == '__main__':
    main()
