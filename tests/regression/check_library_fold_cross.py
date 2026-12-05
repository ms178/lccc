#!/usr/bin/env python3
"""Execute the library-fold value/buffer contract on all four supported ISAs.

A separate -O0 freestanding helper object supplies only the tested libc
semantics; it is not a libc certification or timing oracle. The companion
native gate independently runs actual libc. Missing drivers/emulators fail.
"""
from __future__ import annotations
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
from check_library_fold import ROOT, CASES, source, checked, clean_env, sha

TARGETS = {
    'x86_64': ('lccc', 'Advanced Micro Devices X86-64', None,
        '.text\n.globl _start\n_start:\n call main\n movl %eax, %edi\n movl $60, %eax\n syscall\n.section .note.GNU-stack,"",@progbits\n'),
    'i686': ('lccc-i686', 'Intel 80386', None,
        '.text\n.globl _start\n_start:\n call main\n movl %eax, %ebx\n movl $1, %eax\n int $0x80\n.section .note.GNU-stack,"",@progbits\n'),
    'aarch64': ('lccc-arm', 'AArch64', 'qemu-aarch64',
        '.text\n.globl _start\n_start:\n bl main\n mov x8, #93\n svc #0\n'),
    'riscv64': ('lccc-riscv', 'RISC-V', 'qemu-riscv64',
        '.text\n.globl _start\n_start:\n .option push\n .option norelax\n la gp, __global_pointer$\n .option pop\n call main\n li a7, 93\n ecall\n'),
}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc', default='target/fastbuild/lccc')
    ap.add_argument('--baseline')
    ap.add_argument('--json')
    ns = ap.parse_args()
    env = clean_env(); candidate = Path(ns.lccc).resolve()
    record = {'complete': False, 'runs': [], 'failures': [],
              'cases_per_run': len(CASES), 'input_rows_per_case': 9,
              'buffer_bytes_checked_per_case_row': 32,
              'scope': 'four-ISA values and exact write extents, not timing or complete libc'}
    helpers = ROOT / 'tests/regression/fixtures/library_fold/freestanding_libc.c'
    try:
        with tempfile.TemporaryDirectory(prefix='lccc-library-cross-') as tmp:
            p = Path(tmp); src = p / 'values.c'; src.write_text(source())
            adversarial = ROOT / 'tests/regression/fixtures/library_fold/adversarial.c'
            long_double = ROOT / 'tests/regression/memcmp_long_double_image.c'
            for arch, (driver, machine, emulator, stub) in TARGETS.items():
                cc = candidate if arch == 'x86_64' else candidate.with_name(driver)
                if not cc.is_file(): raise ValueError('missing driver: ' + str(cc))
                executor = []
                if emulator:
                    path = shutil.which(emulator)
                    if not path: raise ValueError('missing emulator: ' + emulator)
                    executor = [path]
                    version = subprocess.check_output([path, '--version'], text=True).splitlines()[0]
                else: version = 'native Linux'
                entry = p / f'{arch}-start.s'; entry.write_text(stub)
                entry_obj = entry.with_suffix('.o')
                checked([cc, '-c', entry, '-o', entry_obj], env)
                helper_obj = p / f'{arch}-helpers.o'
                checked([cc, '-std=gnu17', '-O0', '-Wall', '-Wextra', '-Werror',
                         '-fno-builtin', '-ffreestanding', '-fno-pic', '-fno-pie',
                         '-c', helpers, '-o', helper_obj], env)
                arms = [('candidate', cc, {})]
                if ns.baseline:
                    baseline = Path(ns.baseline).resolve()
                    if arch != 'x86_64': baseline = baseline.with_name(driver)
                    arms.insert(0, ('baseline', baseline, {}))
                for label, compiler, extra in arms + [('disabled', cc, {'CCC_DISABLE_PASSES': 'library_fold'})]:
                    for opt in (['-O2'] if label == 'disabled' else ['-O0', '-O2', '-Os']):
                        obj = p / f'{arch}-{label}-{opt[1:]}.o'; exe = obj.with_suffix('')
                        # Hosted semantic assumptions are intentional for the
                        # tested object; only the link/helper object is freestanding.
                        checked([compiler, '-std=gnu17', '-Wall', '-Wextra', '-Werror', opt,
                                 '-fno-pic', '-fno-pie', '-c', src, '-o', obj], env | extra)
                        checked([cc, '-nostdlib', '-static', entry_obj, obj, helper_obj, '-o', exe], env)
                        header = subprocess.check_output(['readelf', '-h', exe], text=True)
                        segments = subprocess.check_output(['readelf', '-l', exe], text=True)
                        if machine not in header or 'INTERP' in segments:
                            raise ValueError('wrong ISA or unexpected dynamic loader: ' + str(exe))
                        checked([*executor, exe], env)
                        adversarial_obj = p / f'{arch}-{label}-{opt[1:]}-adversarial.o'
                        adversarial_exe = adversarial_obj.with_suffix('')
                        checked([compiler, '-std=gnu17', '-Wall', '-Wextra', '-Werror', opt,
                                 '-fno-pic', '-fno-pie', '-c', adversarial, '-o', adversarial_obj], env | extra)
                        checked([cc, '-nostdlib', '-static', entry_obj, adversarial_obj, helper_obj, '-o', adversarial_exe], env)
                        checked([*executor, adversarial_exe], env)
                        ld_obj = p / f'{arch}-{label}-{opt[1:]}-long-double.o'
                        ld_exe = ld_obj.with_suffix('')
                        checked([compiler, '-std=gnu17', '-Wall', '-Wextra', '-Werror', opt,
                                 '-DLF_FREESTANDING', '-fno-pic', '-fno-pie', '-c', long_double, '-o', ld_obj], env | extra)
                        checked([cc, '-nostdlib', '-static', entry_obj, ld_obj, helper_obj, '-o', ld_exe], env)
                        checked([*executor, ld_exe], env)
                        row = dict(arch=arch, arm=label, optimization=opt, executor=version,
                                   long_double_source_sha256=sha(long_double),
                                   long_double_executable_sha256=sha(ld_exe),
                                   source_sha256=sha(src), adversarial_source_sha256=sha(adversarial),
                                   adversarial_executable_sha256=sha(adversarial_exe),
                                   helper_source_sha256=sha(helpers),
                                   helper_object_sha256=sha(helper_obj), compiler_sha256=sha(compiler),
                                   object_sha256=sha(obj), executable_sha256=sha(exe), passed=True)
                        record['runs'].append(row)
                        print(f'PASS {arch}/{label}/{opt}: {len(CASES)} kernels, 9 input rows each', flush=True)
        record['complete'] = True
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        record['failures'].append(str(error)); print('FAIL', error, flush=True)
    finally:
        if ns.json:
            path = Path(ns.json); path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(record, indent=2) + '\n')
    print(f'library-fold cross: {len(record["runs"])} successful runs; '
          f'{len(record["failures"])} failures', flush=True)
    return int(not record['complete'] or bool(record['failures']))


if __name__ == '__main__':
    raise SystemExit(main())
