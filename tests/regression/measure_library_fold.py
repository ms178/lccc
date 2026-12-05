#!/usr/bin/env python3
"""Paired native library-fold microkernels and independent compiler-work controls.

Every timing sample verifies the return checksum, complete destination/source
buffers and stream state. Kernels and the common GCC-built driver are separate
objects (no LTO), so caller optimization cannot delete the measured calls.
Default acceptance requires exactly GCC 16.2, Clang 23.1.6 and ICX 2026.2.x.
--local-screen is explicitly partial evidence, never the hosted acceptance mode.
"""
from __future__ import annotations

import argparse
from dataclasses import replace
import json
import math
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import tempfile
import time

from check_library_fold import ROOT, CASES, HEADER, source, clean_env, sha
from check_ipa_pta_live_range import require_timing_oracles, host_cpu, escape_annotation

FLAGS = ['-std=gnu17', '-O2', '-Wall', '-Wextra', '-Werror']


def representatives():
    """One representative per semantic rule, never count aliases as effects.

    GCC diagnoses deliberate zero strncpy and snprintf truncation under -Wall.
    Use the already-tested stpncpy alias for the former, and nontruncating
    bounds for the latter. All compilers receive the SAME source; no warning
    is suppressed. Truncation still has mandatory native/cross value tests.
    """
    chosen = {}
    for case in CASES:
        chosen.setdefault(case.effect, case)
        if case.name == 'zero_string_endcopy':
            chosen[case.effect] = case
    result = []
    for case in chosen.values():
        if case.name in ('bounded_literal_format', 'bounded_string_format'):
            case = replace(case, body=case.body.replace('snprintf(p,4,', 'snprintf(p,6,'),
                           writes=('104', '101', '108', '108', '111', '0'))
        # Clang diagnoses string + integer as suspicious under -Wall.
        # The address-of-index form is the identical pointer expression.
        case = replace(case, body=re.sub(r'("[^"\n]*")\+([0-9]+)', r'&\1[\2]', case.body))
        result.append(case)
    return result


def kernel_source(cases):
    # Use the platform's actual FILE declaration, not the fixture's opaque
    # pointer stand-in: Clang checks standard library prototype redeclarations.
    text = source(cases, plain=True, runtime=False)
    assert text.startswith(HEADER)
    return ('#define _GNU_SOURCE 1\n#include <string.h>\n#include <strings.h>\n'
            '#include <stdio.h>\n#include <stdlib.h>\n#define NI __attribute__((noinline))\n'
            + text[len(HEADER):])


def driver_source(cases):
    declarations, entries = [], []
    for case in cases:
        declarations.append(f'extern long lf_{case.name}(char*,const char*,size_t,int,void*);')
        expected = ['97', '98', '97', '98', '97'] + ['0'] * 27
        expected[:len(case.writes)] = ['255' if s == '(unsigned char)c' else s for s in case.writes]
        entries.append('{lf_' + case.name + ',' + str(case.expected) + ',{' + ','.join(expected) + '}}')
    return '''#define _POSIX_C_SOURCE 200809L
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <stdint.h>
''' + '\n'.join(declarations) + '''
struct entry { long (*fn)(char*,const char*,size_t,int,void*); long expected; unsigned char bytes[32]; };
static const struct entry entries[] = {''' + ',\n'.join(entries) + '''};
static uint64_t now_ns(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) { exit(90); }
    return (uint64_t)t.tv_sec * UINT64_C(1000000000) + (uint64_t)t.tv_nsec;
}
int main(int argc, char **argv) {
    if (argc != 3) { return 91; }
    unsigned index = (unsigned)strtoul(argv[1], 0, 10);
    uint64_t count = strtoull(argv[2], 0, 10);
    if (index >= sizeof(entries)/sizeof(entries[0]) || !count) { return 92; }
    const struct entry *entry = &entries[index];
    char p[32] = "ababa", q[32] = "xy";
    FILE *stream = tmpfile();
    if (!stream) { return 93; }
    uint64_t sum = 0, start = now_ns();
    for (uint64_t i = 0; i < count; ++i) {
        sum += (uint64_t)entry->fn(p, q, 5, 255, stream);
    }
    uint64_t elapsed = now_ns() - start;
    if (sum != count * (uint64_t)entry->expected) { return 94; }
    uint64_t hash = UINT64_C(14695981039346656037);
    for (unsigned i = 0; i < 32; ++i) {
        if ((unsigned char)p[i] != entry->bytes[i]) { return 95; }
        if ((unsigned char)q[i] != (i == 0 ? 120 : i == 1 ? 121 : 0)) { return 96; }
        hash = (hash ^ (unsigned char)p[i]) * UINT64_C(1099511628211);
    }
    if (ferror(stream) || feof(stream) || ftell(stream)) { return 97; }
    if (fclose(stream)) { return 98; }
    printf("%llu %llu %llu\\n", (unsigned long long)elapsed,
           (unsigned long long)sum, (unsigned long long)hash);
    return elapsed == 0;
}
'''


def run(command, env, output=False):
    begin = time.perf_counter_ns()
    p = subprocess.run([str(x) for x in command], env=env, capture_output=True,
                       text=True, timeout=120)
    elapsed = time.perf_counter_ns() - begin
    if p.returncode or p.stderr or (p.stdout and not output):
        raise RuntimeError(f'{command!r}: exit {p.returncode}, stdout={p.stdout[:2000]!r}, stderr={p.stderr[:4000]!r}')
    return p.stdout, elapsed


def sample(exe, index, iterations, env, case):
    text, _ = run([exe, index, iterations], env, output=True)
    if not re.fullmatch(r'[0-9]+ [0-9]+ [0-9]+\n', text):
        raise ValueError('malformed sample: ' + text)
    elapsed, checksum, buffer_hash = map(int, text.split())
    if elapsed <= 0 or checksum != case.expected * iterations % (1 << 64):
        raise ValueError('invalid duration or checksum: ' + text)
    return elapsed / iterations, checksum, buffer_hash


def summary(samples):
    if not samples or any(not math.isfinite(x) or x <= 0 for x in samples):
        raise ValueError('nonempty positive finite samples required')
    median = statistics.median(samples)
    return dict(samples=samples, median=median, minimum=min(samples), maximum=max(samples),
                mad=statistics.median(abs(x - median) for x in samples))


def sign_test(left, right):
    if len(left) != len(right) or not left:
        raise ValueError('paired samples required')
    differences = [a - b for a, b in zip(left, right) if a != b]
    n = len(differences)
    k = min(sum(x > 0 for x in differences), sum(x < 0 for x in differences))
    return min(1.0, 2 * sum(math.comb(n, i) for i in range(k + 1)) / (1 << n))


def function_sizes(obj):
    text = subprocess.check_output(['nm', '-S', '--defined-only', str(obj)], text=True)
    return {m[3][3:]: int(m[1], 16) for line in text.splitlines()
            if len(m := line.split()) == 4 and m[2] in ('t', 'T') and m[3].startswith('lf_')}


def validate_interactions(directory, arms, env):
    """Run the corpus-discovered seams through every available exact oracle.

    Native/cross correctness gates own the m32 and four-ISA matrices. This
    hosted matrix supplies the otherwise unavailable exact Clang/ICX arms on
    the host CPU; a wrong result is never admitted as a timing sample.
    """
    rows = []
    for name, expected in [('memcmp_long_double_image', 'OK long double image\n'),
                           ('memcmp_spilled_pointer_i686', 'OK 0\n')]:
        source = ROOT / 'tests/regression' / (name + '.c')
        for role, compiler, extra_env in arms:
            for opt in ['-O0', '-O2', '-O3', '-Os']:
                for mode, pic in [('pic', ['-fPIC', '-pie']),
                                  ('no-pic', ['-fno-pic', '-fno-pie', '-no-pie'])]:
                    flags = ['-std=gnu17', '-Wall', '-Wextra', '-Werror', '-m64',
                             '-fno-fast-math', '-ffp-contract=off', opt, *pic]
                    exe = directory / f'{name}-{role}-{opt[1:]}-{mode}'
                    run([compiler, *flags, source, '-o', exe], env | extra_env)
                    stdout, _ = run([exe], env, output=True)
                    if stdout != expected:
                        raise ValueError(f'interaction {name}/{role}/{opt}/{mode}: '
                                         f'expected {expected!r}, got {stdout!r}')
                    rows.append(dict(source=str(source.relative_to(ROOT)), source_sha256=sha(source),
                                     role=role, flags=flags, environment=extra_env,
                                     executable_sha256=sha(exe), stdout=stdout, passed=True))
    return rows


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc', default='target/fastbuild/lccc')
    ap.add_argument('--gcc', default='gcc-16')
    ap.add_argument('--clang', default='clang')
    ap.add_argument('--icx', default='icx')
    ap.add_argument('--baseline')
    ap.add_argument('--local-screen', action='store_true')
    ap.add_argument('--reps', type=int, default=9)
    ap.add_argument('--json', required=True)
    ns = ap.parse_args()
    report = dict(complete=False, mode='local-partial' if ns.local_screen else 'exact-trio',
                  effects=[], compile_work=[], failures=[], compilers={}, host=host_cpu(),
                  benchmark_scope='native microkernels; not application speedups or hardware-counter evidence')
    try:
        if ns.reps < 9:
            raise ValueError('at least nine paired repetitions required')
        if ns.local_screen:
            version = subprocess.check_output([ns.gcc, '-dumpfullversion'], text=True).strip()
            if version != '16.2.0':
                raise ValueError('exact GCC 16.2.0 required even for a local screen')
            report['compilers'] = {'gcc': {'compiler': ns.gcc, 'version': version}}
        else:
            ns.skip_performance = ns.skip_oracles = False
            report['compilers'] = require_timing_oracles(ns)
        available = sorted(os.sched_getaffinity(0))
        cpu = available[0]
        os.sched_setaffinity(0, {cpu})
        report.update(cpu=cpu, repetitions=ns.reps, seed=72403,
                      libc=subprocess.check_output(['getconf', 'GNU_LIBC_VERSION'], text=True).strip())
        env = clean_env()
        arms = [('candidate', str(Path(ns.lccc).resolve()), {}),
                ('disabled', str(Path(ns.lccc).resolve()), {'CCC_DISABLE_PASSES': 'library_fold'})]
        if ns.baseline:
            arms.append(('baseline', str(Path(ns.baseline).resolve()), {}))
        arms += [(role, data['compiler'], {}) for role, data in report['compilers'].items()]
        for role, cc, extra in arms:
            resolved = shutil.which(cc)
            if not resolved:
                raise ValueError('missing compiler: ' + cc)
            report['compilers'].setdefault(role, {'compiler': cc})
            report['compilers'][role].update(resolved=str(Path(resolved).resolve()), sha256=sha(Path(resolved).resolve()))
        print('::notice::LIBRARY_IDENTITY ' + escape_annotation(json.dumps({
            key: report[key] for key in ('mode', 'compilers', 'host', 'cpu', 'repetitions', 'libc')}, sort_keys=True)), flush=True)
        cases = representatives()
        with tempfile.TemporaryDirectory(prefix='lccc-library-measure-') as tmp:
            p = Path(tmp); kernels = p / 'kernels.c'; driver = p / 'driver.c'
            report['interactions'] = validate_interactions(p, arms, env)
            # All five compilers receive this identical source, including
            # ordinary names rather than compiler-specific builtin aliases.
            kernels.write_text(kernel_source(cases))
            driver.write_text(driver_source(cases))
            driver_obj = p / 'driver.o'
            run([ns.gcc, *FLAGS, '-fno-lto', '-c', driver, '-o', driver_obj], env)
            report.update(source_sha256=sha(kernels), driver_source_sha256=sha(driver),
                          driver_object_sha256=sha(driver_obj), flags=FLAGS + ['-fno-lto'],
                          kernel_source=kernels.read_text())
            binaries, sizes = {}, {}
            for role, cc, extra in arms:
                obj = p / f'{role}.o'; exe = p / role
                run([cc, *FLAGS, '-fno-lto', '-c', kernels, '-o', obj], env | extra)
                run([ns.gcc, '-fno-lto', driver_obj, obj, '-o', exe], env)
                binaries[role] = exe; sizes[role] = function_sizes(obj)
                report['compilers'][role].update(object_sha256=sha(obj), executable_sha256=sha(exe))
            rng = random.Random(report['seed'])
            for index, case in enumerate(cases):
                calibration, _, _ = sample(binaries['candidate'], index, 1_000_000, env, case)
                iterations = min(32_000_000, max(1_000_000, math.ceil(15_000_000 / calibration)))
                samples = {role: [] for role, _, _ in arms}
                orders, checksums = [], []
                for round_id in range(ns.reps + 1):
                    order = list(binaries); rng.shuffle(order); orders.append(order)
                    round_checks = []
                    for role in order:
                        duration, checksum, buffer_hash = sample(binaries[role], index, iterations, env, case)
                        round_checks.append((checksum, buffer_hash))
                        if round_id:
                            samples[role].append(duration)
                    if len(set(round_checks)) != 1:
                        raise ValueError(f'{case.effect}: output disagreement in round {round_id}')
                    checksums.append(round_checks[0])
                row = dict(effect=case.effect, representative=case.name, iterations=iterations,
                           timings_ns_per_call={role: summary(data) for role, data in samples.items()},
                           orders_including_warmup=orders, checksums_including_warmup=checksums,
                           function_bytes={role: data[case.name] for role, data in sizes.items()})
                candidate = row['timings_ns_per_call']['candidate']['median']
                disabled = row['timings_ns_per_call']['disabled']['median']
                row['candidate_over_disabled'] = candidate / disabled
                row['paired_sign_p'] = sign_test(samples['candidate'], samples['disabled'])
                row['significant_regression'] = row['candidate_over_disabled'] > 1.05 and row['paired_sign_p'] <= 0.05
                if row['significant_regression']:
                    report['failures'].append('native regression: ' + case.effect)
                report['effects'].append(row)
                # Detailed rows remain in the log and the lossless receipt.
                # Per-effect notices exhaust GitHub's job-wide annotation cap
                # and can silently discard the later receipt chunks.
                print('LIBRARY_EFFECT ' + json.dumps(row, sort_keys=True), flush=True)
            # Separate compile latency from generated-program runtime. A TU
            # with no relevant call should bypass literal/fact/use analysis.
            for name, src in [('kernels', kernels),
                              ('gzip_longest_match', ROOT / 'tests/benchmark/programs/gzip_longest_match.c'),
                              ('expat_xml_scan', ROOT / 'tests/benchmark/programs/expat_xml_scan.c')]:
                samples = {role: [] for role, _, _ in arms}; identities = {}; orders = []
                for round_id in range(ns.reps + 1):
                    order = list(arms); rng.shuffle(order); orders.append([x[0] for x in order])
                    for role, cc, extra in order:
                        obj = p / f'compile-{name}-{role}.o'
                        _, elapsed = run([cc, *FLAGS, '-fno-lto', '-c', src, '-o', obj], env | extra)
                        digest = sha(obj)
                        if role in identities and digest != identities[role]:
                            raise ValueError('nondeterministic object: ' + name + '/' + role)
                        identities[role] = digest
                        if round_id:
                            samples[role].append(elapsed / 1_000_000)
                row = dict(source=name, source_sha256=sha(src), object_sha256=identities,
                           timings_ms={role: summary(data) for role, data in samples.items()},
                           orders_including_warmup=orders,
                           candidate_over_disabled=statistics.median(samples['candidate']) / statistics.median(samples['disabled']),
                           paired_sign_p=sign_test(samples['candidate'], samples['disabled']))
                report['compile_work'].append(row)
                print('LIBRARY_COMPILE ' + json.dumps(row, sort_keys=True), flush=True)
        report['complete'] = True
    except (OSError, ValueError, RuntimeError, KeyError, subprocess.SubprocessError) as error:
        report['failures'].append(str(error)); print('::error::LIBRARY_FAILURE ' + escape_annotation(str(error)), flush=True)
    finally:
        path = Path(ns.json); path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(report, indent=2) + '\n')
    print(f'library measurement: {len(report["effects"])} effects, {len(report["failures"])} failures, {report["mode"]}', flush=True)
    return int(not report['complete'] or bool(report['failures']))


if __name__ == '__main__':
    raise SystemExit(main())
