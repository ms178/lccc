#!/usr/bin/env python3
"""Differential runtime oracle for x86 SIMD intrinsics: lccc vs GCC 16.2.

Why this exists
---------------
The header gates (`audit_sse_avx_public_api.py`, `check_avx_intrinsic_isa.py`)
prove that a name is declared and that its ISA gate matches GCC.  They do not
prove that the body computes what the instruction computes.  The red-team
audit of PR #1238 shipped intrinsics whose bodies were wrong (interleaved
horizontal ops, per-128-bit-lane shuffles written as whole-register shuffles,
an unsigned 16x16 multiply that overflowed `int`), and every header gate stayed
green.  Only executing both compilers' results against each other finds that.

What it does
------------
1. Reads GCC's reference headers (default: `gcc-16 -print-file-name=include`)
   and extracts every function-style intrinsic with its return type and
   parameter list.  GCC's own prototypes define the signature.
2. For every selected name and every candidate immediate (IMM_SET), emits a C
   test that calls the intrinsic ITERATIONS times with deterministic
   pseudo-random inputs (xorshift64, fixed seed) biased towards edge values
   (0, -1, sign boundaries, shift counts >= element width, saturation limits).
   Each iteration prints an FNV-1a hash of the result plus the 8 KiB scratch
   memory the call may write through a pointer argument.
3. GCC is the validity oracle: a (name, immediate) variant GCC rejects
   (immediate out of range, bad gather scale, ISA mismatch) is dropped.
   Anything GCC accepts, lccc must accept too (acceptance parity).
4. Compiles each batch with both compilers, runs the binaries on THIS host
   (only -m ISAs the CPU reports in /proc/cpuinfo are executed; the rest are
   acceptance-checked only), and compares per-variant hash sequences.

Output: a JSON report (per name: variants, accept/reject per compiler, runtime
verdict, first mismatching iteration) and a one-line summary.

Usage
-----
  scripts/intrinsic_diff_oracle.py --lccc target/fastbuild/lccc \
      --names _mm256_hadds_epi16,_mm256_alignr_epi8 --report /tmp/oracle.json
  scripts/intrinsic_diff_oracle.py --filter '^_mm256_' --report ...

Exit status: 0 when no runtime mismatch and no acceptance divergence among the
executed/selected names, 1 otherwise, 2 on usage or tooling errors.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]

# Immediate candidates.  GCC decides which of these are legal per intrinsic.
IMM_SET = (0, 1, 2, 3, 5, 8, 0x1B, 0x55, 0xFF)
ITERATIONS = 48
BATCH = 40

# ISA header -> the -m flags GCC needs to compile its intrinsics.
ISA_FLAGS = {
    'avxintrin.h': ['-mavx'],
    'avx2intrin.h': ['-mavx2'],
    'fmaintrin.h': ['-mfma'],
    'f16cintrin.h': ['-mf16c'],
    'gfniintrin.h': ['-mgfni'],
    'vaesintrin.h': ['-mvaes'],
    'vpclmulqdqintrin.h': ['-mvpclmulqdq'],
    'avx512fintrin.h': ['-mavx512f'],
    'avx512vlintrin.h': ['-mavx512f', '-mavx512vl'],
    'avx512bwintrin.h': ['-mavx512f', '-mavx512bw'],
    'avx512vlbwintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512bw'],
    'avx512dqintrin.h': ['-mavx512f', '-mavx512dq'],
    'avx512vldqintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512dq'],
    'avx512cdintrin.h': ['-mavx512f', '-mavx512cd'],
    'avx512vbmiintrin.h': ['-mavx512f', '-mavx512vbmi'],
    'avx512vbmivlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512vbmi'],
    'avx512ifmaintrin.h': ['-mavx512f', '-mavx512ifma'],
    'avx512ifmavlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512ifma'],
    'avx512vpopcntdqintrin.h': ['-mavx512f', '-mavx512vpopcntdq'],
    'avx512vpopcntdqvlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512vpopcntdq'],
    'avx512bitalgintrin.h': ['-mavx512f', '-mavx512bitalg'],
    'avx512bitalgvlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512bitalg'],
    'avx512vbmi2intrin.h': ['-mavx512f', '-mavx512vbmi2'],
    'avx512vbmi2vlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512vbmi2'],
    'avx512vnniintrin.h': ['-mavx512f', '-mavx512vnni'],
    'avx512vnnivlintrin.h': ['-mavx512f', '-mavx512vl', '-mavx512vnni'],
}
# -m flag -> CPUID flag name as spelled in /proc/cpuinfo.
HOST_FEATURE = {
    '-mavx': 'avx', '-mavx2': 'avx2', '-mfma': 'fma', '-mf16c': 'f16c',
    '-mgfni': 'gfni', '-mvaes': 'vaes', '-mvpclmulqdq': 'vpclmulqdq',
    '-mavx512f': 'avx512f', '-mavx512vl': 'avx512vl', '-mavx512bw': 'avx512bw',
    '-mavx512dq': 'avx512dq', '-mavx512cd': 'avx512cd', '-mavx512vbmi': 'avx512vbmi',
    '-mavx512ifma': 'avx512ifma', '-mavx512vpopcntdq': 'avx512vpopcntdq',
    '-mavx512bitalg': 'avx512bitalg', '-mavx512vbmi2': 'avx512vbmi2',
    '-mavx512vnni': 'avx512vnni',
}
ALL_FLAGS = sorted({f for fl in ISA_FLAGS.values() for f in fl})

VEC_BYTES = {'__m128': 16, '__m128d': 16, '__m128i': 16,
             '__m256': 32, '__m256d': 32, '__m256i': 32,
             '__m512': 64, '__m512d': 64, '__m512i': 64}
SCALAR = {  # canonical C spelling -> (bytes, is_signed)
    'char': (1, True), 'signed char': (1, True), 'unsigned char': (1, False),
    'short': (2, True), 'unsigned short': (2, False),
    'int': (4, True), 'unsigned int': (4, False),
    'long': (8, True), 'unsigned long': (8, False),
    'long long': (8, True), 'unsigned long long': (8, False),
    'float': (4, True), 'double': (8, True),
    '__mmask8': (1, False), '__mmask16': (2, False),
    '__mmask32': (4, False), '__mmask64': (8, False),
}
RET_TYPES = sorted(list(VEC_BYTES) + list(SCALAR) + ['void', 'void *', 'int *'],
                   key=len, reverse=True)


def _norm_type(t: str) -> str:
    t = re.sub(r'\b(const|volatile|__restrict|restrict|__extension__)\b', ' ', t)
    t = re.sub(r'\s*\*\s*', ' *', t)
    return re.sub(r'\s+', ' ', t).strip()


@dataclass
class Proto:
    name: str
    ret: str
    params: list  # (type_text, pname)
    header: str
    isa_flags: tuple
    has_imm: bool


def default_gcc() -> str:
    """GCC 16.2 reference: $LCCC_ORACLE_GCC, then PATH, then the agent toolchain shim."""
    import shutil
    env = os.environ.get('LCCC_ORACLE_GCC')
    if env:
        return env
    found = shutil.which('gcc-16')
    if found:
        return found
    return str(Path.home() / '.cache/lccc/agent-toolchains/bin/gcc-16')


def gcc_include_dir(gcc: str) -> str:
    try:
        out = subprocess.run([gcc, '-print-file-name=include'], capture_output=True, text=True)
    except OSError as exc:
        raise SystemExit(f'oracle: cannot run reference compiler {gcc!r}: {exc}')
    if out.returncode != 0 or not out.stdout.strip():
        raise SystemExit(f'oracle: cannot query include dir of {gcc!r}')
    return out.stdout.strip()


def parse_gcc_protos(include_dir: str) -> dict:
    """name -> Proto for every function-style definition in the ISA headers."""
    protos = {}
    attr = re.compile(r'__attribute__\s*\(\(.*?\)\)', re.S)
    defn = re.compile(r'\b(_mm(?:128|256|512)?_\w+)\s*\(([^()]*)\)\s*\{', re.S)
    for header, flags in ISA_FLAGS.items():
        path = Path(include_dir) / header
        if not path.exists():
            continue
        text = re.sub(r'/\*.*?\*/', '', path.read_text(errors='replace'), flags=re.S)
        for m in defn.finditer(text):
            name = m.group(1)
            if name in protos:
                continue
            pre = attr.sub(' ', text[max(0, m.start() - 600):m.start()])
            pre = re.sub(r'\b(extern|static|__inline|__inline__|inline|__funline|__gnu_inline__|__extension__)\b',
                         ' ', pre)
            chunk = re.split(r'[;{}]', pre)[-1]
            chunk = ' '.join(ln for ln in chunk.split('\n') if not ln.lstrip().startswith('#'))
            chunk = _norm_type(chunk)
            ret = next((t for t in RET_TYPES
                        if re.search(r'(^|\s)' + re.escape(t) + r'\s*$', chunk)), None)
            if ret is None:
                continue
            params = []
            raw = m.group(2).strip()
            ok = True
            if raw and raw != 'void':
                for p in raw.split(','):
                    pm = re.match(r'^(.*?)([A-Za-z_]\w*)\s*$', p.strip())
                    if not pm:
                        ok = False
                        break
                    params.append((pm.group(1).strip(), pm.group(2)))
            if not ok:
                continue
            has_imm = any(_norm_type(t) == 'int' for t, _ in params)
            protos[name] = Proto(name, ret, params, header, tuple(flags), has_imm)
    return protos


def classify_param(t: str):
    """-> ('vec', nbytes) | ('ptr', None) | ('int', None) | ('scalar', (nbytes, signed)) | None"""
    tn = _norm_type(t)
    if '*' in tn:
        return ('ptr', None)
    if tn in VEC_BYTES:
        return ('vec', VEC_BYTES[tn])
    if tn == 'int':
        return ('int', None)
    if tn in SCALAR:
        return ('scalar', SCALAR[tn])
    return None


def ret_kind(r: str):
    rn = _norm_type(r)
    if rn == 'void':
        return ('void', 0)
    if rn in VEC_BYTES:
        return ('vec', VEC_BYTES[rn])
    if rn in SCALAR:
        return ('scalar', SCALAR[rn][0])
    if '*' in rn:
        return ('ptr', 8)
    return None


C_PRELUDE = r'''
#include <immintrin.h>
#include <stdio.h>
#include <string.h>
#include <stdint.h>
static uint64_t rs;
static uint64_t nx(void) { rs ^= rs << 13; rs ^= rs >> 7; rs ^= rs << 17; return rs; }
static const uint64_t EDGE[] = {0, ~0ull, 0x7f, 0x80, 0x7fff, 0x8000, 0xffff, 0x7fffffffull,
  0x80000000ull, 0xffffffffull, 0x7fffffffffffffffull, 0x8000000000000000ull, 1, 2, 31, 32,
  33, 63, 64, 65, 15, 16, 17, 127, 128, 255, 256, 0x00ff00ffull, 0xff00ff00ull};
static void fill_bytes(unsigned char *p, size_t n) {
  for (size_t i = 0; i < n; i++) {
    if ((i & 7) == 0 && (nx() & 3) == 0) {
      uint64_t e = EDGE[nx() % (sizeof EDGE / sizeof EDGE[0])];
      size_t k = (n - i) < 8 ? (n - i) : 8;
      memcpy(p + i, &e, k); i += k - 1; continue;
    }
    p[i] = (unsigned char)nx();
  }
}
/* Index vectors for gathers/scatters: small non-negative lanes, so every
 * address stays inside MEM for scales 1..8. */
static void fill_index(unsigned char *p, size_t n, size_t lane) {
  for (size_t i = 0; i < n; i += lane) {
    uint64_t v = nx() % 300;
    memcpy(p + i, &v, lane);
  }
}
/* Finite values only: NaN payload propagation is not part of the contract. */
static void fill_float(unsigned char *p, size_t n, int dbl) {
  static const double FV[] = {0.0, -0.0, 1.0, -1.0, 0.5, -0.25, 3.0, 1e6, -1e6, 1e-3, 65504.0};
  for (size_t i = 0; i < n; i += dbl ? 8 : 4) {
    double v = (nx() & 3) == 0 ? FV[nx() % (sizeof FV / sizeof FV[0])]
             : ((double)(int64_t)(nx() % 2000001) - 1000000.0) / 64.0;
    if (dbl) memcpy(p + i, &v, 8); else { float f = (float)v; memcpy(p + i, &f, 4); }
  }
}
static uint64_t fnv(const void *p, size_t n, uint64_t h) {
  const unsigned char *c = p;
  for (size_t i = 0; i < n; i++) { h ^= c[i]; h *= 1099511628211ull; }
  return h;
}
static void emit(uint64_t it, uint64_t h) { printf("H %llu %016llx\n", (unsigned long long)it, (unsigned long long)h); }
static _Alignas(64) unsigned char MEM[8192];
'''


def gen_test(p: Proto, imm: int, fn_id: int):
    """C source for one (intrinsic, immediate) variant, or (None, reason)."""
    is_float_op = bool(re.search(r'_(ps|pd|ss|sd)\b', p.name)) and 'cvt' not in p.name
    index_op = ('gather' in p.name) or ('scatter' in p.name)
    setup, call_args = [], []
    for idx, (ptype, _pname) in enumerate(p.params):
        cls = classify_param(ptype)
        if cls is None:
            return None, f'unsupported parameter type {ptype!r}'
        kind, meta = cls
        var = f'a{idx}'
        if kind == 'vec':
            ctype = _norm_type(ptype)
            setup.append(f'union {{ {ctype} v; unsigned char b[{meta}]; }} {var}u;')
            if index_op and 'index' in _pname:
                # i32gather/i32scatter take 32-bit indices, i64 forms 64-bit.
                lane = 4 if ('i32gather' in p.name or 'i32scatter' in p.name) else 8
                setup.append(f'fill_index({var}u.b, {meta}, {lane});')
            elif is_float_op:
                setup.append(f'fill_float({var}u.b, {meta}, {1 if "_pd" in p.name or "_sd" in p.name else 0});')
            else:
                setup.append(f'fill_bytes({var}u.b, {meta});')
            setup.append(f'{ctype} {var} = {var}u.v;')
            call_args.append(var)
        elif kind == 'int':
            setup.append(f'const int {var} = {imm};')
            call_args.append(var)
        elif kind == 'scalar':
            nbytes, _signed = meta
            cty = _norm_type(ptype)
            if cty in ('float', 'double'):
                setup.append(f'unsigned char f{idx}[8]; fill_float(f{idx}, 8, {1 if cty == "double" else 0});')
                setup.append(f'{cty} {var}; memcpy(&{var}, f{idx}, sizeof {var});')
            else:
                mask = {1: '0xFFull', 2: '0xFFFFull', 4: '0xFFFFFFFFull', 8: '~0ull'}[nbytes]
                setup.append(f'uint64_t r{idx} = nx();')
                setup.append(f'{cty} {var} = ({cty})(r{idx} & {mask});')
            call_args.append(var)
        elif kind == 'ptr':
            call_args.append(f'({_norm_type(ptype)})(MEM)')
    rkind, _rbytes = ret_kind(p.ret)
    call = f'{p.name}({", ".join(call_args)})'
    out = [f'static void t{fn_id}(void) {{',
           f'  printf("BEGIN %s@%d\\n", "{p.name}", {imm});',
           f'  for (uint64_t it = 0; it < {ITERATIONS}; it++) {{',
           f'    rs = 0x9E3779B97F4A7C15ull ^ (it * 0x100000001B3ull) ^ {(fn_id * 2654435761) & 0xFFFFFFFF}ull;',
           '    if (!rs) rs = 1;',
           '    fill_bytes(MEM, sizeof MEM);']
    out += ['    ' + s for s in setup]
    if rkind == 'void':
        out.append(f'    {call};')
        out.append('    emit(it, fnv(MEM, sizeof MEM, 1469598103934665603ull));')
    else:
        out.append(f'    {_norm_type(p.ret)} res = {call};')
        out.append('    emit(it, fnv(MEM, sizeof MEM, fnv(&res, sizeof res, 1469598103934665603ull)));')
    out += ['  }', '}', '']
    return '\n'.join(out), True


ERR_LINE = re.compile(r'^[^\s:][^:\n]*:(\d+)(?::\d+)?:\s*(?:fatal\s+)?error', re.M)


@dataclass
class Batch:
    items: list  # (fn_id, Proto, imm)
    flags: tuple


def build_source(items):
    parts = [C_PRELUDE]
    spans = {}
    for fn_id, p, imm in items:
        src, _ = gen_test(p, imm, fn_id)
        if src is None:
            continue
        start = sum(s.count('\n') for s in parts) + 1
        parts.append(src)
        spans[fn_id] = (start, start + src.count('\n') - 1)
    parts.append('int main(void) {\n')
    for fn_id in spans:
        parts.append(f'  t{fn_id}();\n')
    parts.append('  return 0;\n}\n')
    return ''.join(parts), spans


def compile_exe(compiler, items, flags, workdir: Path, label: str):
    """Compile a batch.  Returns (exes, accepted_ids, rejected{fn_id: msg}).

    `exes` is a list of executables: one normally, several when a batch was
    bisected because the compiler failed without pointing at a test body."""
    rejected = {}
    current = list(items)
    for _round in range(40):
        if not current:
            return [], set(), rejected
        src, spans = build_source(current)
        srcp = workdir / f'{label}.c'
        srcp.write_text(src)
        exe = workdir / f'{label}.bin'
        r = subprocess.run([compiler, '-O2', '-w', *flags, str(srcp), '-o', str(exe)],
                           capture_output=True, text=True, timeout=900)
        if r.returncode == 0:
            return [exe], set(spans), rejected
        lines = {int(m.group(1)) for m in ERR_LINE.finditer(r.stderr)}
        bad = {fid for fid, (a, b) in spans.items() if any(a <= ln <= b for ln in lines)}
        if not bad:
            # Errors that map to no test body: an internal error or a
            # driver fault.  Bisect so one poisoned test cannot hide the rest.
            if len(current) == 1:
                fid = current[0][0]
                rejected[fid] = (r.stderr.strip().splitlines() or ['compiler failed'])[-1][:300]
                return [], set(), rejected
            half = len(current) // 2
            e1, a1, r1 = compile_exe(compiler, current[:half], flags, workdir, label + 'a')
            e2, a2, r2 = compile_exe(compiler, current[half:], flags, workdir, label + 'b')
            rejected.update(r1)
            rejected.update(r2)
            return e1 + e2, a1 | a2, rejected
        first = {}
        for line in r.stderr.splitlines():
            for fid in bad:
                a, b = spans[fid]
                if re.search(r':(\d+)', line) and a <= int(re.search(r':(\d+)', line).group(1)) <= b:
                    first.setdefault(fid, line.strip()[:300])
        for fid in bad:
            rejected.setdefault(fid, first.get(fid, 'rejected'))
        current = [t for t in current if t[0] not in bad]
    return [], set(), rejected


def host_has(flags):
    try:
        text = Path('/proc/cpuinfo').read_text()
    except OSError:
        return False
    feats = set()
    for line in text.splitlines():
        if line.startswith('flags'):
            feats = set(line.split(':', 1)[1].split())
            break
    return all(HOST_FEATURE.get(f) in feats for f in flags if f in HOST_FEATURE)


def parse_hashes(stdout: str):
    out, cur = {}, None
    for line in stdout.splitlines():
        if line.startswith('BEGIN '):
            cur = line[6:]
            out.setdefault(cur, [])
        elif line.startswith('H ') and cur is not None:
            out[cur].append(line.split(' ')[2])
    return out


def select_names(args, protos):
    names = set()
    if args.names:
        names |= {n.strip() for n in args.names.split(',') if n.strip()}
    if args.names_from_tree:
        for h in (Path(args.names_from_tree) / 'include').glob('*.h'):
            names |= set(re.findall(r'\b(_mm(?:128|256|512)?_\w+)\s*\(', h.read_text(errors='replace')))
    if not names:
        names = set(protos)
    if args.filter:
        rx = re.compile(args.filter)
        names = {n for n in names if rx.search(n)}
    return sorted(n for n in names if n in protos)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--lccc', default=str(REPO / 'target/fastbuild/lccc'))
    ap.add_argument('--gcc', default=default_gcc(), help='GCC 16.2 reference compiler')
    ap.add_argument('--names', default='', help='comma-separated intrinsic names')
    ap.add_argument('--names-from-tree', default='', help='tree whose include/*.h defines the candidates')
    ap.add_argument('--filter', default='', help='regex restricting the selected names')
    ap.add_argument('--workdir', default='')
    ap.add_argument('--report', default='')
    ap.add_argument('--no-run', action='store_true', help='acceptance parity only')
    args = ap.parse_args(argv)

    inc = gcc_include_dir(args.gcc)
    protos = parse_gcc_protos(inc)
    names = select_names(args, protos)
    if not names:
        print('oracle: no intrinsic names selected', file=sys.stderr)
        return 2
    workdir = Path(args.workdir or tempfile.mkdtemp(prefix='lccc-oracle-'))
    workdir.mkdir(parents=True, exist_ok=True)

    unsupported, work = {}, []
    for n in names:
        p = protos[n]
        if any(classify_param(t) is None for t, _ in p.params):
            unsupported[n] = 'parameter outside the oracle grammar'
            continue
        for imm in (IMM_SET if p.has_imm else (0,)):
            work.append((len(work), p, imm))

    groups = {}
    for item in work:
        groups.setdefault(item[1].isa_flags, []).append(item)

    rec = {n: {'name': n, 'header': protos[n].header, 'isa_flags': list(protos[n].isa_flags),
               'variants': 0, 'gcc_accept': 0, 'lccc_accept': 0,
               'lccc_rejects': [], 'runtime': 'not-run', 'mismatches': []}
           for n in names}
    for n, why in unsupported.items():
        rec[n]['runtime'] = f'unsupported: {why}'
    divergence, mismatch_names = [], set()

    batch_no = 0
    for flags_key, items in sorted(groups.items()):
        flags = list(flags_key)
        runnable = host_has(flags)
        for bi in range(0, len(items), BATCH):
            batch = items[bi:bi + BATCH]
            batch_no += 1
            label = f'batch{batch_no:04d}'
            byid = {fid: (fid, p, imm) for fid, p, imm in batch}
            for fid, p, _imm in batch:
                rec[p.name]['variants'] += 1
            g_exes, g_ok, _g_rej = compile_exe(args.gcc, batch, flags, workdir, label + 'g')
            for fid in g_ok:
                rec[byid[fid][1].name]['gcc_accept'] += 1
            l_items = [byid[fid] for fid in g_ok]
            l_exes, l_ok, l_rej = compile_exe(args.lccc, l_items, flags, workdir, label + 'l')
            for fid in l_ok:
                rec[byid[fid][1].name]['lccc_accept'] += 1
            for fid in g_ok - l_ok:
                msg = l_rej.get(fid, 'lccc did not compile this variant')
                rec[byid[fid][1].name]['lccc_rejects'].append({'imm': byid[fid][2], 'error': msg})
                divergence.append((byid[fid][1].name, byid[fid][2], msg))
            if args.no_run or not runnable or not g_ok or not l_ok:
                continue
            both = g_ok & l_ok
            outs = {}
            for who, exes in (('gcc', g_exes), ('lccc', l_exes)):
                text = ''
                for exe in exes:
                    r = subprocess.run([str(exe)], capture_output=True, text=True, timeout=900)
                    text += r.stdout + ('' if r.returncode == 0 else f'\nEXIT {r.returncode}\n')
                outs[who] = text
            gh, lh = parse_hashes(outs['gcc']), parse_hashes(outs['lccc'])
            for fid in both:
                _, p, imm = byid[fid]
                tag = f'{p.name}@{imm}'
                g, l = gh.get(tag), lh.get(tag)
                r = rec[p.name]
                if g is None or l is None:
                    r['runtime'] = 'missing-output'
                    mismatch_names.add(p.name)
                    r['mismatches'].append({'imm': imm, 'detail': 'missing-output'})
                    continue
                if g == l and len(g) == ITERATIONS:
                    if r['runtime'] == 'not-run':
                        r['runtime'] = 'match'
                else:
                    first = next((i for i, (a, b) in enumerate(zip(g, l)) if a != b), min(len(g), len(l)))
                    r['runtime'] = 'MISMATCH'
                    mismatch_names.add(p.name)
                    r['mismatches'].append({'imm': imm, 'first_iteration': first})
    report = {'gcc': args.gcc, 'gcc_include': inc, 'lccc': args.lccc, 'iterations': ITERATIONS,
              'immediates': list(IMM_SET), 'names': [rec[n] for n in names],
              'acceptance_divergence': len({a for a, _, _ in divergence}),
              'runtime_mismatch_names': sorted(mismatch_names)}
    if args.report:
        Path(args.report).write_text(json.dumps(report, indent=2))
    executed = sum(1 for r in rec.values() if r['runtime'] in ('match', 'MISMATCH', 'missing-output'))
    print(f'oracle: {len(names)} names; {executed} executed on this host; '
          f'{len(mismatch_names)} runtime mismatch name(s); '
          f'{len({a for a, _, _ in divergence})} acceptance divergence name(s)')
    for n in sorted(mismatch_names):
        print(f'  MISMATCH {n}')
    for a, b, c in divergence[:50]:
        print(f'  REJECT   {a}@{b}: {c}')
    return 1 if (mismatch_names or divergence) else 0


if __name__ == '__main__':
    sys.exit(main())
