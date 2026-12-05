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
extern char *strcpy(char *, const char *);
extern char *stpcpy(char *, const char *);
extern int sprintf(char *, const char *, ...);
extern int snprintf(char *, size_t, const char *, ...);
extern size_t fread(void *, size_t, size_t, void *);
extern size_t fwrite(const void *, size_t, size_t, void *);
extern void free(void *);
extern void *tmpfile(void);
extern int fclose(void *);
extern int ferror(void *);
extern int feof(void *);
extern long ftell(void *);
#define NI __attribute__((noinline))
'''


@dataclass(frozen=True)
class Case:
    name: str
    callee: str
    body: str
    expected: int
    effect: str
    writes: tuple[str, ...] = ()
    size_keep: bool = False
    explicit: bool = True
    replacement: str | None = None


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


# A separate reproduced rule per effect, not one entry per spelling or target.
CASES += [
    Case('offset_length', 'strlen', 'return __builtin_strlen("abcdef"+2);', 4, 'literal-offset-provenance'),
    Case('bounded_equal_literals', 'strncmp', 'return __builtin_strncmp("abX"+1,"abY"+1,1);', 0, 'bounded-equal-literals'),
    Case('self_substring', 'strstr', 'return __builtin_strstr(p,p)==p;', 1, 'reflexive-substring'),
    Case('self_reject', 'strcspn', 'return __builtin_strcspn(p,p);', 0, 'reflexive-reject-span'),
    Case('self_set', 'strpbrk', 'return __builtin_strpbrk(p,p)==p;', 1, 'reflexive-set-search'),
    Case('self_span', 'strspn', 'return __builtin_strspn(p,p);', 5, 'reflexive-accept-span', replacement='strlen'),
    Case('nul_scan', 'strchr', 'return __builtin_strchr(p,0)-p;', 5, 'nul-search-length', replacement='strlen'),
    Case('singleton_set', 'strpbrk', 'return __builtin_strpbrk(p,"b")-p;', 1, 'singleton-set-search', replacement='strchr'),
    Case('singleton_substring', 'strstr', 'return __builtin_strstr(p,"b")-p;', 1, 'singleton-substring', replacement='strchr'),
    Case('literal_copy', 'strcpy', 'return __builtin_strcpy(p,"abc")==p;', 1, 'literal-copy', ('97','98','99','0')),
    Case('literal_endcopy', 'stpcpy', 'return __builtin_stpcpy(p,"abc")-p;', 3, 'literal-endcopy', ('97','98','99','0')),
    Case('bounded_literal_copy', 'strncpy', 'return __builtin_strncpy(p,"abc",8)==p;', 1, 'bounded-literal-copy', ('97','98','99','0','0','0','0','0'), True),
    Case('bounded_literal_endcopy', 'stpncpy', 'return __builtin_stpncpy(p,"abc",8)-p;', 3, 'bounded-literal-endcopy', ('97','98','99','0','0','0','0','0'), True),
    Case('small_memory_endcopy', 'mempcpy', 'return (char*)__builtin_mempcpy(p,q,8)-p;', 8, 'small-memory-endcopy', ('120','121','0','0','0','0','0','0'), True),
    Case('one_byte_compare', 'memcmp', 'return __builtin_memcmp(p,q,1);', -23, 'one-byte-compare'),
    Case('empty_string_compare', 'strcmp', 'return __builtin_strcmp(p,"");', 97, 'empty-string-compare'),
    Case('length_zero_test', 'strlen', 'return __builtin_strlen(p)==0;', 0, 'zero-only-length'),
    Case('one_byte_search', 'memchr', 'return __builtin_memchr(p,97,1)==p;', 1, 'one-byte-search'),
    Case('literal_format', 'sprintf', 'return __builtin_sprintf(p,"hello");', 5, 'literal-format', ('104','101','108','108','111','0'), True),
    Case('character_format', 'sprintf', 'return __builtin_sprintf(p,"%c",c);', 1, 'character-format', ('(unsigned char)c','0')),
    Case('string_format', 'sprintf', 'return __builtin_sprintf(p,"%s","hello");', 5, 'string-format', ('104','101','108','108','111','0'), True),
    Case('bounded_literal_format', 'snprintf', 'return __builtin_snprintf(p,4,"hello");', 5, 'bounded-literal-format', ('104','101','108','0')),
    Case('bounded_character_format', 'snprintf', 'return __builtin_snprintf(p,4,"%c",c);', 1, 'bounded-character-format', ('(unsigned char)c','0')),
    Case('bounded_string_format', 'snprintf', 'return __builtin_snprintf(p,4,"%s","hello");', 5, 'bounded-string-format', ('104','101','108','0')),
    Case('zero_read', 'fread', 'return fread(p,0,n,stream);', 0, 'zero-element-read', explicit=False),
    Case('zero_write', 'fwrite', 'return __builtin_fwrite(p,0,n,stream);', 0, 'zero-element-write'),
    Case('null_free', 'free', '__builtin_free((void*)0);return 0;', 0, 'null-free'),
    Case('empty_reject_set', 'strcspn', 'return __builtin_strcspn(p,"");', 5, 'empty-reject-set-length', replacement='strlen'),
    Case('word_equality', 'memcmp', 'return __builtin_memcmp(p,q,8)==0;', 0, 'fixed-byte-equality', size_keep=True),
]
assert len({case.effect for case in CASES}) == 50


def source(cases=CASES, plain=False, runtime=True):
    lines = [HEADER]
    for case in cases:
        body = case.body.replace('__builtin_', '') if plain else case.body
        lines.append(f'NI long lf_{case.name}(char*p,const char*q,size_t n,int c,void*stream){{'
                     '(void)p;(void)q;(void)n;(void)c;(void)stream;' + body + '}')
    if runtime:
        lines.append('volatile unsigned input=0; int main(void){void*stream=tmpfile();'
                     'if(!stream)return 120;'
                     'for(unsigned k=0;k<9;k++){size_t n=(k+input)%8; int c=(int)k*129-257;')
        for i, case in enumerate(cases):
            expected = ['97','98','97','98','97'] + ['0'] * 27
            expected[:len(case.writes)] = case.writes
            lines.append('{char p[32]="ababa",q[32]="xy"; unsigned char expected[32]={'
                         + ','.join(expected) + '};'
                         + f'if(lf_{case.name}(p,q,n,c,stream)!={case.expected})return {i+1};'
                         + 'for(unsigned j=0;j<32;j++){if((unsigned char)p[j]!=expected[j])return 100;}'
                         + 'if(q[0]!=120||q[1]!=121||q[2]!=0)return 101;}')
        lines.append('}if(feof(stream)||ferror(stream)||ftell(stream)!=0)return 102;'
                     'return fclose(stream)!=0;}')
    return '\n'.join(lines) + '\n'


def clean_env():
    return {k: v for k, v in os.environ.items()
            if not k.startswith(('CCC_', 'LCCC_')) and k not in ('LD_PRELOAD',)} | {
                'LC_ALL': 'C', 'CCC_VERIFY_IR': 'abort'}


def checked(command, env=None, *, expected_stdout=''):
    r = subprocess.run([str(x) for x in command], env=env, capture_output=True,
                       text=True, timeout=90)
    if r.returncode or r.stderr or r.stdout != expected_stdout:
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
            # Exhaustive byte-domain, full-value observation and argument
            # side-effect controls against native libc, independently of the
            # tiny freestanding helper used by the four-ISA execution gate.
            adversarial = (ROOT / 'tests/regression/fixtures/library_fold/adversarial.c').read_text()
            for label, compiler in [('gcc-libc', ns.gcc), ('candidate', candidate)]:
                src.write_text(HEADER + (adversarial.replace('__builtin_', '')
                                        if label == 'gcc-libc' else adversarial))
                extra = ['-fno-builtin'] if label == 'gcc-libc' else []
                for opt in ['-O0', '-O1', '-O2', '-O3', '-Os', '-Oz']:
                    exe = p / 'adversarial'
                    checked([compiler, *flags, *extra, opt, src, '-o', exe], env)
                    checked([exe], env)
                    record(f'adversarial/{label}/{opt}', True, source_sha256=sha(src))
            boundary = ROOT / 'tests/regression/fixtures/library_fold'
            driver = p / 'boundary-driver.o'
            checked([ns.gcc, *flags, '-O2', '-c', boundary / 'boundary_driver.c', '-o', driver], env)
            guard_arms = [('candidate', candidate, {}),
                          ('disabled', candidate, {'CCC_DISABLE_PASSES': 'library_fold'})]
            if ns.baseline:
                guard_arms.append(('baseline', Path(ns.baseline).resolve(), {}))
            for label, compiler, extra_env in guard_arms:
                for opt in (['-O2'] if label == 'disabled' else ['-O0', '-O2', '-Os']):
                    obj = p / f'boundary-{label}-{opt[1:]}.o'; exe = obj.with_suffix('')
                    checked([compiler, *flags, opt, '-c', boundary / 'boundary_kernels.c', '-o', obj], env | extra_env)
                    checked([ns.gcc, driver, obj, '-o', exe], env)
                    checked([exe], env)
                    record(f'guard-pages/{label}/{opt}', True, object_sha256=sha(obj), executable_sha256=sha(exe))
            # Full-pipeline interaction regressions found by the hosted
            # corpus: x87 object bytes vs internal binary128, and an i686
            # scratch proof invalidated by a late pointer spill. Exercise
            # actual executables (not just -S, whose default PIC policy can
            # change register pressure), both data models and PIC policies.
            interaction_arms = [('candidate', candidate, {}), ('gcc', ns.gcc, {}),
                                ('disabled', candidate, {'CCC_DISABLE_PASSES': 'library_fold'})]
            if ns.baseline:
                interaction_arms.append(('baseline', Path(ns.baseline).resolve(), {}))
            for name in ['memcmp_long_double_image', 'memcmp_spilled_pointer_i686']:
                regression = ROOT / 'tests/regression' / (name + '.c')
                for label, compiler, extra_env in interaction_arms:
                    opts = ['-O0', '-O1', '-O2', '-O3', '-Os', '-Oz'] if label in ('candidate', 'gcc') else ['-O2', '-Os']
                    for model in ['-m64', '-m32']:
                        for pic, extra in [('pic', ['-fPIC', '-pie']),
                                           ('no-pic', ['-fno-pic', '-fno-pie', '-no-pie'])]:
                            for opt in opts:
                                exe = p / 'interaction'
                                checked([compiler, *flags, model, *extra, opt, regression, '-o', exe], env | extra_env)
                                expected = 'OK long double image\n' if name == 'memcmp_long_double_image' else 'OK 0\n'
                                # These corpus fixtures print their verdict.
                                # Require it exactly, with no stderr, rather
                                # than accepting any output with exit zero.
                                result = checked([exe], env, expected_stdout=expected)
                                record(f'interaction/{name}/{label}/{model}/{pic}/{opt}', True,
                                       stdout=result.stdout, source_sha256=sha(regression), executable_sha256=sha(exe))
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
                            # Every selected rule has a reproduced old call.
                            # The size budget is independently negative-tested;
                            # an off arm must retain the original call.
                            if mode == 'on':
                                expected_call = opt == '-Os' and case.size_keep
                                record(f'mechanism/{arch}/{opt}/{case.name}', seen == expected_call,
                                       call_retained=seen, expected_call=expected_call)
                            else:
                                record(f'disabled/{arch}/{opt}/{case.name}', seen, call_retained=seen)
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
                    record(f'explicit/{flag}/{case.name}', has_callee(asm.read_text(), case) == (not case.explicit or case.replacement is not None))
            # Definitions after the caller and asm redirection must still
            # withdraw the original or synthesized symbol's assumptions.
            for label, declarations, kernel, definition, retained, want in [
                ('definition', 'extern size_t strnlen(const char*,size_t);',
                 'return strnlen(p,0);',
                 'volatile unsigned calls; NI size_t strnlen(const char*p,size_t n){(void)p;(void)n;++calls;return 77;}', 'strnlen', 77),
                ('redirect', 'extern size_t strnlen(const char*,size_t) __asm__("redirected");',
                 'return strnlen(p,0);',
                 'volatile unsigned calls; NI size_t redirected(const char*p,size_t n){(void)p;(void)n;++calls;return 66;}', 'redirected', 66),
                ('replacement-length', 'extern char *strchr(const char*,int);',
                 'return strchr(p,0)-p;',
                 'NI size_t strlen(const char*p){(void)p;return 99;}', 'strchr', 3),
                ('replacement-search', 'extern char *strstr(const char*,const char*);',
                 'return strstr(p,"b")-p;',
                 'NI char *strchr(const char*p,int c){(void)p;(void)c;return 0;}', 'strstr', 1),
            ]:
                src.write_text('typedef __SIZE_TYPE__ size_t;\n#define NI __attribute__((noinline))\n'
                               + declarations + '\nNI long lf_policy(char*p){' + kernel + '}\n'
                               + definition + f'\nint main(void){{char p[]="abc";return lf_policy(p)!={want};}}\n')
                for arch, compiler in targets:
                    asm = p / f'{label}-{arch}.s'
                    checked([compiler, *flags, '-O2', '-S', src, '-o', asm], env)
                    seen = re.search(r'(?<![\w.])' + retained + r'(?![\w.])', body(asm.read_text(), 'lf_policy'))
                    record(f'interposition/{label}/{arch}', bool(seen))
                    if arch == 'x86_64':
                        exe = p / label
                        checked([compiler, *flags, '-O2', src, '-o', exe], env)
                        checked([exe], env)
                        record(f'interposition-runtime/{label}', True)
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
