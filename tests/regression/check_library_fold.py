#!/usr/bin/env python3
"""Bounded library folds: independent values, mechanism and policy controls.

Case count is coverage, not a count of delivered backlog effects. Aliases and
widths deliberately share an effect ID. --baseline requires an independent
current-main binary and records which effects had a real emitted-call gap.
The default native oracle is exactly GCC 16.2.0. No timing claims here.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
HEADER = r'''
typedef __SIZE_TYPE__ size_t;
extern size_t strlen(const char *);
extern size_t strnlen(const char *, size_t);
extern char *strchr(const char *, int);
extern char *strrchr(const char *, int);
extern void *memchr(const void *, int, size_t);
extern char *strstr(const char *, const char *);
extern char *strpbrk(const char *, const char *);
extern size_t strspn(const char *, const char *);
extern size_t strcspn(const char *, const char *);
extern int strcmp(const char *, const char *);
extern int strncmp(const char *, const char *, size_t);
extern int memcmp(const void *, const void *, size_t);
extern int bcmp(const void *, const void *, size_t);
extern void *memmove(void *, const void *, size_t);
extern void *mempcpy(void *, const void *, size_t);
extern char *strcat(char *, const char *);
extern char *strncat(char *, const char *, size_t);
extern char *strncpy(char *, const char *, size_t);
extern char *stpncpy(char *, const char *, size_t);
#define NI __attribute__((noinline))
'''


@dataclass(frozen=True)
class Case:
    name: str
    callee: str
    body: str
    expected: int
    effect: str


CASES = [
    Case('bounded_literal', 'strnlen', 'return __builtin_strnlen("abc\\0def", 8);', 3, 'literal-bounded-length'),
    Case('bounded_zero', 'strnlen', 'return __builtin_strnlen(p, 0);', 0, 'zero-bounded-length'),
    Case('first_byte', 'strchr', 'const char*s="ababa"; return __builtin_strchr(s,98)-s;', 1, 'literal-first-search'),
    Case('last_byte', 'strrchr', 'const char*s="ababa"; return __builtin_strrchr(s,98)-s;', 3, 'literal-last-search'),
    Case('first_nul', 'strchr', 'const char*s="ab\\0ba"; return __builtin_strchr(s,256)-s;', 2, 'literal-first-search'),
    Case('last_high', 'strrchr', 'const char*s="\\377a\\377"; return __builtin_strrchr(s,-1)-s;', 2, 'literal-last-search'),
    Case('raw_bytes', 'memchr', 'const char*s="a\\0b\\377"; return (const char*)__builtin_memchr(s,255,4)-s;', 3, 'literal-memory-search'),
    Case('raw_absent', 'memchr', 'return __builtin_memchr("abc",122,4)!=0;', 0, 'literal-memory-search'),
    Case('raw_zero', 'memchr', 'return __builtin_memchr(p,c,0)!=0;', 0, 'zero-memory-search'),
    Case('substring', 'strstr', 'const char*s="abcabc";return __builtin_strstr(s,"bc")-s;', 1, 'literal-substring'),
    Case('substring_empty', 'strstr', 'return __builtin_strstr(p,"")==p;', 1, 'empty-substring'),
    Case('set_search', 'strpbrk', 'const char*s="cababa";return __builtin_strpbrk(s,"ab")-s;', 1, 'literal-set-search'),
    Case('set_empty', 'strpbrk', 'return __builtin_strpbrk(p,"")!=0;', 0, 'empty-set-search'),
    Case('set_empty_haystack', 'strpbrk', 'return __builtin_strpbrk("",q)!=0;', 0, 'empty-set-search'),
    Case('accept_span', 'strspn', 'return __builtin_strspn("abac","ab");', 3, 'literal-accept-span'),
    Case('accept_empty', 'strspn', 'return __builtin_strspn(p,"");', 0, 'empty-accept-span'),
    Case('reject_span', 'strcspn', 'return __builtin_strcspn("abac","cx");', 3, 'literal-reject-span'),
    Case('reject_empty_haystack', 'strcspn', 'return __builtin_strcspn("",q);', 0, 'empty-reject-haystack'),
    Case('same_string', 'strcmp', 'return __builtin_strcmp(p,p);', 0, 'reflexive-compare'),
    Case('same_bounded_string', 'strncmp', 'return __builtin_strncmp(p,p,n);', 0, 'reflexive-compare'),
    Case('same_memory', 'memcmp', 'return __builtin_memcmp(p,p,n);', 0, 'reflexive-compare'),
    Case('same_bcmp', 'bcmp', 'return __builtin_bcmp(p,p,n);', 0, 'reflexive-compare'),
    Case('zero_compare', 'memcmp', 'return __builtin_memcmp(p,q,0);', 0, 'zero-compare'),
    Case('zero_bounded_compare', 'strncmp', 'return __builtin_strncmp(p,q,0);', 0, 'zero-compare'),
    Case('same_move', 'memmove', 'return __builtin_memmove(p,p,n)==p;', 1, 'reflexive-move'),
    Case('zero_endcopy', 'mempcpy', 'return __builtin_mempcpy(p,q,0)==p;', 1, 'zero-endcopy'),
    Case('zero_string_copy', 'strncpy', 'return __builtin_strncpy(p,q,0)==p;', 1, 'zero-bounded-string-copy'),
    Case('zero_string_endcopy', 'stpncpy', 'return __builtin_stpncpy(p,q,0)==p;', 1, 'zero-bounded-string-copy'),
    Case('empty_append', 'strcat', 'return __builtin_strcat(p,"")==p;', 1, 'empty-append'),
    Case('empty_bounded_append', 'strncat', 'return __builtin_strncat(p,"",n)==p;', 1, 'empty-append'),
    Case('zero_append', 'strncat', 'return __builtin_strncat(p,q,0)==p;', 1, 'zero-bounded-append'),
]


def source(cases=CASES, plain=False, runtime=True):
    lines = [HEADER]
    for case in cases:
        body = case.body.replace('__builtin_', '') if plain else case.body
        lines.append(f'NI long lf_{case.name}(char*p,const char*q,size_t n,int c){{'
                     '(void)p;(void)q;(void)n;(void)c;' + body + '}')
    if runtime:
        lines.append('volatile unsigned input=0; int main(void){'
                     'for(unsigned k=0;k<9;k++){char p[32]="ababa",q[32]="xy";'
                     'size_t n=(k+input)%8; int c=(int)k*129-257;')
        for i, case in enumerate(cases):
            lines.append(f'if(lf_{case.name}(p,q,n,c)!={case.expected})return {i+1};')
        lines.append('for(unsigned j=0;j<5;j++){if(p[j]!=(j%2?98:97))return 100;}'
                     'if(p[5]!=0||q[0]!=120||q[1]!=121||q[2]!=0)return 101;'
                     '}return 0;}')
    return '\n'.join(lines) + '\n'


def clean_env():
    return {k: v for k, v in os.environ.items()
            if not k.startswith(('CCC_', 'LCCC_')) and k not in ('LD_PRELOAD',)} | {
                'LC_ALL': 'C', 'CCC_VERIFY_IR': 'abort'}


def checked(command, env=None):
    r = subprocess.run([str(x) for x in command], env=env, capture_output=True,
                       text=True, timeout=90)
    if r.returncode or r.stderr or r.stdout:
        raise RuntimeError(f'{command!r}: status {r.returncode}\n{r.stdout}\n{r.stderr}')
    return r


def body(assembly, name):
    start = re.search(r'^' + re.escape(name) + r':\s*$', assembly, re.M)
    if start is None:
        raise ValueError('missing function ' + name)
    tail = assembly[start.end():]
    end = re.search(r'^\s*\.size\s+' + re.escape(name) + r'\s*,', tail, re.M)
    if end is None:
        raise ValueError('missing function end ' + name)
    return tail[:end.start()]


def has_callee(assembly, case):
    # Inspect relocatable references too, not just x86 CALL: tail branches and
    # AArch64/RISC-V call sequences must not escape the mechanism check.
    return bool(re.search(r'(?<![\w.])' + re.escape(case.callee) + r'(?![\w.])',
                          body(assembly, 'lf_' + case.name)))


def sha(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--lccc', default='target/fastbuild/lccc')
    ap.add_argument('--gcc', default='gcc-16')
    ap.add_argument('--baseline')
    ap.add_argument('--require-cross', action='store_true')
    ap.add_argument('--json')
    ns = ap.parse_args()
    rows, failures = [], []
    env = clean_env()
    candidate = Path(ns.lccc).resolve()
    version = subprocess.check_output([ns.gcc, '-dumpfullversion'], text=True).strip()
    if version != '16.2.0':
        raise SystemExit(f'exact GCC 16.2.0 required, got {version!r}')
    report = {'complete': False, 'baseline': str(ns.baseline), 'compiler_sha256': sha(candidate),
              'gcc': version, 'rows': rows, 'failures': failures, 'case_count_is_not_effect_count': True}
    def record(name, passed, **data):
        row = {'name': name, 'passed': passed, **data}; rows.append(row)
        if not passed:
            failures.append(name); print('FAIL', name, data, flush=True)
    try:
        with tempfile.TemporaryDirectory(prefix='lccc-library-fold-') as tmp:
            p = Path(tmp); src = p / 'probe.c'; src.write_text(source())
            flags = ['-std=gnu17', '-Wall', '-Wextra', '-Werror']
            for label, compiler in [('gcc-libc', ns.gcc), ('candidate', candidate)]:
                # The independent oracle executes actual libc, rather than
                # asking another optimizer to perform the same identities.
                # Explicit zero strncpy is intentionally diagnosed by GCC;
                # plain calls under -fno-builtin avoid that diagnostic without
                # suppressing any warning or changing the tested operation.
                src.write_text(source(plain=label == 'gcc-libc'))
                extra = ['-fno-builtin'] if label == 'gcc-libc' else []
                for opt in ['-O0', '-O1', '-O2', '-O3', '-Os', '-Oz']:
                    exe = p / 'run'
                    checked([compiler, *flags, *extra, opt, src, '-o', exe], env)
                    checked([exe], env)
                    record(f'runtime/{label}/{opt}', True, source_sha256=sha(src))
            src.write_text(source())
            targets = [('x86_64', candidate)]
            for arch, file in [('i686', 'lccc-i686'), ('aarch64', 'lccc-arm'), ('riscv64', 'lccc-riscv')]:
                driver = candidate.with_name(file)
                if driver.is_file(): targets.append((arch, driver))
                elif ns.require_cross: raise ValueError('missing cross driver: ' + str(driver))
            for arch, compiler in targets:
                for opt in ['-O1', '-O2', '-Os']:
                    for mode, extra_env in [('on', {}), ('off', {'CCC_DISABLE_PASSES': 'library_fold'})]:
                        asm = p / f'{arch}-{opt}-{mode}.s'
                        checked([compiler, *flags, opt, '-S', src, '-o', asm], env | extra_env)
                        text = asm.read_text()
                        for case in CASES:
                            seen = has_callee(text, case)
                            # Some zero cases already fold in old frontend or
                            # backend paths; only positive on-state is required
                            # here. Baseline accounting below records that fact.
                            if mode == 'on': record(f'mechanism/{arch}/{opt}/{case.name}', not seen)
                            else: record(f'disabled/{arch}/{opt}/{case.name}', True, call_retained=seen)
                if ns.baseline:
                    compiler_base = Path(ns.baseline).resolve()
                    if arch != 'x86_64': compiler_base = compiler_base.with_name(compiler.name)
                    asm = p / f'{arch}-baseline.s'
                    checked([compiler_base, *flags, '-O2', '-S', src, '-o', asm], env)
                    for case in CASES:
                        record(f'baseline/{arch}/{case.name}', True, effect=case.effect,
                               call_retained=has_callee(asm.read_text(), case))
            src.write_text(source(plain=True, runtime=False))
            withdrawals = ['-fno-builtin', '-ffreestanding', *['-fno-builtin-' + c for c in sorted({x.callee for x in CASES})]]
            for flag in withdrawals:
                asm = p / 'policy.s'
                checked([candidate, *flags, '-O2', flag, '-S', src, '-o', asm], env)
                for case in CASES:
                    if flag in ['-fno-builtin', '-ffreestanding'] or flag == '-fno-builtin-' + case.callee:
                        record(f'policy/{flag}/{case.name}', has_callee(asm.read_text(), case))
            src.write_text(source())
            for flag in ['-fno-builtin', '-ffreestanding']:
                asm = p / 'explicit.s'
                checked([candidate, *flags, '-O2', flag, '-S', src, '-o', asm], env)
                for case in CASES:
                    record(f'explicit/{flag}/{case.name}', not has_callee(asm.read_text(), case))
        report['complete'] = True
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        failures.append(str(error)); print('FAIL', error, flush=True)
    finally:
        if ns.json:
            path = Path(ns.json); path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(report, indent=2) + '\n')
    print(f'library-fold: {sum(x["passed"] for x in rows)} checks, {len(failures)} failures; '
          f'{len(CASES)} cases are not an effect count', flush=True)
    return int(bool(failures) or not report['complete'])


if __name__ == '__main__':
    raise SystemExit(main())
