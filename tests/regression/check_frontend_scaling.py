#!/usr/bin/env python3
"""Exact-trio, same-host frontend scaling after the source-warning red-team audit.

All compilers receive the SAME -O1 -Wall -Wextra -Werror -fsyntax-only inputs.
This measures parse/sema/diagnostic throughput, NOT generated-program speed or
identical warning coverage. GCC-only -Wlogical-op contracts live in the separate
backlog50 expression gate. No performance run is allowed without GCC 16.2.0,
Clang 23.1.6 and authenticated/provisioned ICX 2026.2.x (provisioning is the
caller's responsibility; the shared preflight checks executable identities).

The ratio ceiling is intentionally broad: a fourfold input increase must not
retain the old cubic nonconstant-ICE behavior. Exact instruction counts and
before/after profiles are separate evidence, not a claim of universal linearity.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import subprocess
import tempfile
import time

from check_ipa_pta_live_range import require_timing_oracles

SIZES = (64, 256, 1024)
FLAGS = ('-std=gnu17', '-O1', '-Wall', '-Wextra', '-Werror', '-fsyntax-only')


def source(kind: str, size: int) -> str:
    if kind not in ('and', 'or') or size not in SIZES:
        raise ValueError('only reviewed logical-chain shapes and sizes are allowed')
    op = ' && ' if kind == 'and' else ' || '
    return 'int f(int x){return ' + op.join(f'(x>{i})' for i in range(size)) + ';}\n'


def statistics_for(samples: list[float]) -> dict:
    if not samples or any(not math.isfinite(value) or value <= 0 for value in samples):
        raise ValueError('successful positive timing samples are required')
    median = statistics.median(samples)
    return {'seconds': samples, 'median': median, 'min': min(samples), 'max': max(samples),
            'mad': statistics.median(abs(value - median) for value in samples)}


def runtime_source() -> str:
    """Values are independently enumerated in Python, not inferred from an oracle.

    Exercise the signed/unsigned counterexample and real disjoint predicate at
    native -O0/-O2, as well as exact 32/64-bit boundary values. No UB or overflow.
    """
    values = (-(1 << 31), -(1 << 31) + 1, -3, -2, -1, 0, 1, 2, 3, (1 << 31) - 1)
    rows = []
    for value in values:
        unsigned = value % (1 << 32)
        a = int(unsigned < 1 or value > -1)
        b = int(unsigned < 1 and value < -1)
        c = int(value % (1 << 64) < 1 or value > -1)
        rows.append(f'{{{value}, {a}, {b}, {c}}}')
    return '''
static int a(int x) { return x < 1U || x > -1; }
static int b(int x) { return x < 1U && x < -1; }
static int c(int x) { return x < 1ULL || x > -1LL; }
int main(void) {
    static const long long cases[][4] = {''' + ','.join(rows) + '''};
    for (unsigned i = 0; i < sizeof(cases)/sizeof(cases[0]); ++i) {
        int x = (int)cases[i][0];
        if (a(x) != cases[i][1] || b(x) != cases[i][2] || c(x) != cases[i][3]) return 1;
    }
    return 0;
}
'''


def run(command: list[str], env: dict[str, str]) -> float:
    start = time.perf_counter()
    result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=45)
    elapsed = time.perf_counter() - start
    if result.returncode or result.stdout or result.stderr:
        raise RuntimeError(f'{command!r}: rc={result.returncode}, stdout={result.stdout[:1000]!r}, '
                           f'stderr={result.stderr[:4000]!r}')
    return elapsed


def notice(title: str, value: dict) -> None:
    text = json.dumps(value, sort_keys=True).replace('%', '%25').replace('\r', '%0D').replace('\n', '%0A')
    print(f'::notice title={title}::{text}', flush=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--lccc', default='target/fastbuild/lccc')
    parser.add_argument('--gcc', default='gcc-16')
    parser.add_argument('--clang', default=str(Path.home() / '.cache/lccc/llvm-oracle-23.1.7/bin/clang'))
    parser.add_argument('--icx', default=os.environ.get('LCCC_ICX_BIN', 'icx'))
    parser.add_argument('--baseline', help='optional preserved fastbuild binary; never rebuilt here')
    parser.add_argument('--reps', type=int, default=9)
    parser.add_argument('--output', type=Path, default=Path('target/frontend-scaling.json'))
    args = parser.parse_args()
    if not 5 <= args.reps <= 31:
        parser.error('--reps must be between 5 and 31')
    args.skip_performance = args.skip_oracles = False
    try:
        identities = require_timing_oracles(args)
    except ValueError as error:
        parser.error(str(error))
    compilers = {'lccc': str(Path(args.lccc).resolve()), 'gcc': args.gcc,
                 'clang': args.clang, 'icx': args.icx}
    if args.baseline:
        compilers['baseline'] = str(Path(args.baseline).resolve())
    env = {**os.environ, 'LC_ALL': 'C'}
    # No compiler-disable environment may turn this into a different experiment.
    for name in ('LCCC_STRICT_OPTIONS', 'CCC_DISABLE_PASSES', 'CCC_ENABLE_PASSES'):
        env.pop(name, None)
    host = {'platform': platform.platform(), 'machine': platform.machine()}
    if Path('/proc/cpuinfo').is_file():
        host['cpu'] = next((line.split(':', 1)[1].strip() for line in Path('/proc/cpuinfo').read_text().splitlines()
                            if line.startswith('model name')), 'unknown')
    if hasattr(os, 'sched_getaffinity'):
        affinity = sorted(os.sched_getaffinity(0))
        os.sched_setaffinity(0, {affinity[0]})
        host['available_cpus'] = affinity
        host['measurement_cpu'] = affinity[0]
    report = {'schema': 1, 'kind': 'frontend throughput, not generated runtime performance',
              'flags': list(FLAGS), 'timing_oracles': identities, 'host': host,
              'repetitions': args.reps, 'warmups': 2, 'rows': [], 'scaling': [],
              'runtime_correctness': [], 'failures': []}
    report['lccc_sha256'] = hashlib.sha256(Path(compilers['lccc']).read_bytes()).hexdigest()
    if args.baseline:
        report['baseline_sha256'] = hashlib.sha256(Path(compilers['baseline']).read_bytes()).hexdigest()
    try:
        with tempfile.TemporaryDirectory(prefix='lccc-frontend-scaling-') as directory:
            root = Path(directory)
            runtime = root / 'runtime.c'
            runtime.write_text(runtime_source())
            for name, compiler in compilers.items():
                for level in ('-O0', '-O2'):
                    binary = root / f'{name}-{level[1:]}'
                    # Intentional suspicious expressions are diagnosed in the
                    # live GCC gate. Here only the generated values are tested.
                    run([compiler, '-std=gnu17', level, '-w', str(runtime), '-o', str(binary)], env)
                    run([str(binary)], env)
                    report['runtime_correctness'].append({'compiler': name, 'flags': [level, '-w'], 'pass': True})
            for kind in ('and', 'or'):
                for size in SIZES:
                    path = root / 'chain.c'
                    text = source(kind, size)
                    path.write_text(text)
                    samples = {name: [] for name in compilers}
                    names = list(compilers)
                    for repetition in range(args.reps + 2):
                        order = names[repetition % len(names):] + names[:repetition % len(names)]
                        for name in order:
                            elapsed = run([compilers[name], *FLAGS, str(path)], env)
                            if repetition >= 2:
                                samples[name].append(elapsed)
                    report['rows'].append({'kind': kind, 'size': size,
                                           'source_sha256': hashlib.sha256(text.encode()).hexdigest(),
                                           'timings': {name: statistics_for(values) for name, values in samples.items()}})
                rows = {row['size']: row for row in report['rows'] if row['kind'] == kind}
                ratio = rows[1024]['timings']['lccc']['median'] / rows[256]['timings']['lccc']['median']
                report['scaling'].append({'kind': kind, 'size_ratio': 4, 'time_ratio': ratio, 'ceiling': 24})
                if ratio > 24:
                    report['failures'].append(f'{kind}: 4x source scaled by {ratio:.2f}x (ceiling 24x)')
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        report['failures'].append(str(error))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + '\n')
    if os.environ.get('GITHUB_ACTIONS'):
        notice('Frontend scaling context', {key: report[key] for key in ('timing_oracles', 'host', 'repetitions', 'flags', 'lccc_sha256')})
        for kind in ('and', 'or'):
            notice('Frontend scaling measurements', {
                'kind': kind, 'runtime_checks': len(report['runtime_correctness']),
                'rows': [{**{key: row[key] for key in ('kind', 'size')},
                          'medians': {name: data['median'] for name, data in row['timings'].items()},
                          'mad': {name: data['mad'] for name, data in row['timings'].items()}}
                         for row in report['rows'] if row['kind'] == kind],
                'scaling': [row for row in report['scaling'] if row['kind'] == kind],
                'failures': report['failures'],
            })
    print(json.dumps({'scaling': report['scaling'], 'failures': report['failures']}, indent=2))
    return bool(report['failures'])


if __name__ == '__main__':
    raise SystemExit(main())
