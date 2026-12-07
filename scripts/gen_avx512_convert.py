#!/usr/bin/env python3
"""Generate the AVX-512 / AVX-512VL integer narrowing and float<->int64 conversion intrinsics.

The generated block lives between the BEGIN/END markers in include/avx512fintrin.h.
This script is the source of truth for that block; do not edit the block by hand.

    scripts/gen_avx512_convert.py --write   rewrite the block (and remove stale definitions)
    scripts/gen_avx512_convert.py --check   exit 1 if the header does not match the generator

Families (each at 128, 256 and 512 bits, with _mask_ and _maskz_ forms where GCC provides them):

  * Integer narrowing (VPMOVQB/QW/QD, DB/DW, WB and their signed/unsigned saturating forms).
    Truncation keeps the low bits.  Signed saturation clamps a signed source to the signed
    destination range.  Unsigned saturation reads the source as UNSIGNED and clamps to the
    unsigned destination range, so a negative 32-bit input saturates to the maximum.

  * Float to int32/int64 (VCVT[T]PD2UDQ, VCVT[T]PD2QQ, VCVT[T]PD2UQQ, VCVT[T]PS2UDQ,
    VCVT[T]PS2QQ, VCVT[T]PS2UQQ).  The non-truncating forms round with the default
    round-to-nearest-even mode (MXCSR is not consulted).  Out-of-range and NaN inputs
    produce the integer indefinite value: 0x80000000 / 0x8000000000000000 for signed and
    0xFFFFFFFF / 0xFFFFFFFFFFFFFFFF for unsigned.

  * int64 to float (VCVTQQ2PD/PS, VCVTUQQ2PD/PS).

Vector widths follow the instructions: a 256-bit narrowing result of 4 x 16-bit elements
occupies a 128-bit register, and the ps->qq source is the half-width float vector.
"""

import argparse
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
HEADER = ROOT / "include" / "avx512fintrin.h"
BEGIN = "/* BEGIN GENERATED: scripts/gen_avx512_convert.py (do not edit) */"
END = "/* END GENERATED: scripts/gen_avx512_convert.py */"
INCLUDE_DIRS = [ROOT / "include"]

PREFIX = {128: "_mm", 256: "_mm256", 512: "_mm512"}
MASK_OF_COUNT = {2: "__mmask8", 4: "__mmask8", 8: "__mmask8", 16: "__mmask16", 32: "__mmask32"}


def ivec(bits):
    return {128: "__m128i", 256: "__m256i", 512: "__m512i"}[bits]


def fvec(bits, kind):
    base = {"ps": "", "pd": "d"}[kind]
    return {128: f"__m128{base}", 256: f"__m256{base}", 512: f"__m512{base}"}[bits]


def result_bits(n, elem_bits):
    """Result register width: at least 128 bits, otherwise exactly the packed payload."""
    return max(128, n * elem_bits)


class Gen:
    def __init__(self):
        self.funcs = []  # (name, text)

    def add(self, name, text):
        self.funcs.append((name, text))

    # ---- integer narrowing -------------------------------------------------
    def narrowing(self):
        pairs = [(32, 8), (32, 16), (64, 8), (64, 16), (64, 32), (16, 8)]
        modes = [("", "trunc"), ("s", "ssat"), ("us", "usat")]
        ctype = {
            16: ("short", "unsigned short"),
            32: ("int", "unsigned int"),
            64: ("long long", "unsigned long long"),
        }
        dtype = {8: "unsigned char", 16: "unsigned short", 32: "unsigned int", 64: "unsigned long long"}
        for W in (128, 256, 512):
            for S, D in pairs:
                n = W // S
                ret_bits = result_bits(n, D)
                if ret_bits not in (128, 256, 512):
                    continue
                for mtag, kind in modes:
                    name = f"cvt{mtag}epi{S}_epi{D}"
                    ret, src = ivec(ret_bits), ivec(W)
                    sT, uT = ctype[S]
                    if kind == "ssat":
                        rd = sT
                        hi, lo = (1 << (D - 1)) - 1, -(1 << (D - 1))
                        body_elem = (
                            f"        long long __v = (long long)__s[__i];\n"
                            f"        if (__v > {hi}LL) __v = {hi}LL;\n"
                            f"        if (__v < {lo}LL) __v = {lo}LL;\n"
                            f"        __d[__i] = ({dtype[D]})__v;\n"
                        )
                    elif kind == "usat":
                        rd = uT
                        hi = (1 << D) - 1
                        body_elem = (
                            f"        unsigned long long __v = (unsigned long long)__s[__i];\n"
                            f"        if (__v > {hi}ULL) __v = {hi}ULL;\n"
                            f"        __d[__i] = ({dtype[D]})__v;\n"
                        )
                    else:
                        rd = uT
                        body_elem = f"        __d[__i] = ({dtype[D]})__s[__i];\n"
                    fn = self._narrow_fn(PREFIX[W], name, ret, src, rd, dtype[D], n, D, body_elem)
                    self.add(f"{PREFIX[W]}_{name}", fn)
                    self._masked(PREFIX[W], name, ret, src, n, D)

    def _narrow_fn(self, prefix, name, ret, src, rd, dT, n, D, body_elem):
        return (
            f"static __inline__ {ret} __attribute__((__always_inline__))\n"
            f"{prefix}_{name}({src} __a)\n"
            f"{{\n"
            f"    {ret} __r = {{0}};\n"
            f"    const {rd} *__s = (const {rd} *)&__a;\n"
            f"    {dT} *__d = ({dT} *)&__r;\n"
            f"    for (int __i = 0; __i < {n}; __i++) {{\n"
            f"{body_elem}"
            f"    }}\n"
            f"    return __r;\n"
            f"}}\n"
        )

    def _masked(self, prefix, name, ret, src, n, D):
        """Merge-masking (_mask_) and zero-masking (_maskz_) forms of an element-wise op."""
        mk = MASK_OF_COUNT[n]
        DB = D // 8
        merge = (
            f"static __inline__ {ret} __attribute__((__always_inline__))\n"
            f"{prefix}_mask_{name}({ret} __src, {mk} __k, {src} __a)\n"
            f"{{\n"
            f"    {ret} __r = {prefix}_{name}(__a);\n"
            f"    const unsigned char *__q = (const unsigned char *)&__src;\n"
            f"    unsigned char *__p = (unsigned char *)&__r;\n"
            f"    for (int __i = 0; __i < {n}; __i++)\n"
            f"        if (!((__k >> __i) & 1))\n"
            f"            for (int __b = 0; __b < {DB}; __b++)\n"
            f"                __p[__i * {DB} + __b] = __q[__i * {DB} + __b];\n"
            f"    return __r;\n"
            f"}}\n"
        )
        zero = (
            f"static __inline__ {ret} __attribute__((__always_inline__))\n"
            f"{prefix}_maskz_{name}({mk} __k, {src} __a)\n"
            f"{{\n"
            f"    {ret} __r = {prefix}_{name}(__a);\n"
            f"    unsigned char *__p = (unsigned char *)&__r;\n"
            f"    for (int __i = 0; __i < {n}; __i++)\n"
            f"        if (!((__k >> __i) & 1))\n"
            f"            for (int __b = 0; __b < {DB}; __b++)\n"
            f"                __p[__i * {DB} + __b] = 0;\n"
            f"    return __r;\n"
            f"}}\n"
        )
        self.add(f"{prefix}_mask_{name}", merge)
        self.add(f"{prefix}_maskz_{name}", zero)

    # ---- float -> int32 / int64 -------------------------------------------
    def float_to_int(self):
        # (src kind, dst name, dst bits, dst unsigned, truncate)
        combos = []
        for trunc in (False, True):
            t = "t" if trunc else ""
            combos += [
                ("pd", f"cvt{t}pd_epu32", 32, True, trunc),
                ("pd", f"cvt{t}pd_epi64", 64, False, trunc),
                ("pd", f"cvt{t}pd_epu64", 64, True, trunc),
                ("ps", f"cvt{t}ps_epu32", 32, True, trunc),
                ("ps", f"cvt{t}ps_epi64", 64, False, trunc),
                ("ps", f"cvt{t}ps_epu64", 64, True, trunc),
            ]
        helper = {
            (32, False): ("__ccc_cvt_to_i32", "int", "unsigned int"),
            (32, True): ("__ccc_cvt_to_u32", "unsigned int", "unsigned int"),
            (64, False): ("__ccc_cvt_to_i64", "long long", "unsigned long long"),
            (64, True): ("__ccc_cvt_to_u64", "unsigned long long", "unsigned long long"),
        }
        for W in (128, 256, 512):
            for kind, base, dbits, uns, trunc in combos:
                elem_src = 64 if kind == "pd" else 32
                if kind == "pd":
                    n = W // 64
                    src_bits = W
                else:
                    if dbits == 32:
                        n = W // 32
                        src_bits = W
                    else:
                        # ps -> 64-bit: the source is the half-width float vector (low elements).
                        n = W // 64
                        src_bits = max(128, W // 2)
                ret_bits = result_bits(n, dbits)
                if ret_bits not in (128, 256, 512):
                    continue
                name = base
                ret, src = ivec(ret_bits), fvec(src_bits, kind)
                hname, hret, hstore = helper[(dbits, uns)]
                t_flag = "1" if trunc else "0"
                fp_T = "double" if kind == "pd" else "float"
                body = (
                    f"    for (int __i = 0; __i < {n}; __i++) {{\n"
                    f"        double __x = (double)__s[__i];\n"
                    f"        __d[__i] = ({hstore})({hname}(__x, {t_flag}));\n"
                    f"    }}\n"
                )
                fn = (
                    f"static __inline__ {ret} __attribute__((__always_inline__))\n"
                    f"{PREFIX[W]}_{name}({src} __a)\n"
                    f"{{\n"
                    f"    {ret} __r = {{0}};\n"
                    f"    const {fp_T} *__s = (const {fp_T} *)&__a;\n"
                    f"    {hstore} *__d = ({hstore} *)&__r;\n"
                    f"{body}"
                    f"    return __r;\n"
                    f"}}\n"
                )
                self.add(f"{PREFIX[W]}_{name}", fn)
                self._masked(PREFIX[W], name, ret, src, n, dbits)

    # ---- int64 -> float ----------------------------------------------------
    def int_to_float(self):
        for W in (128, 256, 512):
            for sgn in ("epi", "epu"):
                for dst in ("pd", "ps"):
                    name = f"cvt{sgn}64_{dst}"
                    n = W // 64
                    if dst == "pd":
                        ret_bits = W
                    else:
                        ret_bits = result_bits(n, 32)
                    ret, src = fvec(ret_bits, dst), ivec(W)
                    if dst == "pd":
                        fp_T = "double"
                    else:
                        fp_T = "float"
                    ct = "long long" if sgn == "epi" else "unsigned long long"
                    fn = (
                        f"static __inline__ {ret} __attribute__((__always_inline__))\n"
                        f"{PREFIX[W]}_{name}({src} __a)\n"
                        f"{{\n"
                        f"    {ret} __r = {{0}};\n"
                        f"    const {ct} *__s = (const {ct} *)&__a;\n"
                        f"    {fp_T} *__d = ({fp_T} *)&__r;\n"
                        f"    for (int __i = 0; __i < {n}; __i++)\n"
                        f"        __d[__i] = ({fp_T})__s[__i];\n"
                        f"    return __r;\n"
                        f"}}\n"
                    )
                    self.add(f"{PREFIX[W]}_{name}", fn)
                    self._masked_fp(PREFIX[W], name, ret, src, n, fp_T)

    def _masked_fp(self, prefix, name, ret, src, n, fp_T):
        mk = MASK_OF_COUNT[n]
        EB = 8 if fp_T == "double" else 4
        merge = (
            f"static __inline__ {ret} __attribute__((__always_inline__))\n"
            f"{prefix}_mask_{name}({ret} __src, {mk} __k, {src} __a)\n"
            f"{{\n"
            f"    {ret} __r = {prefix}_{name}(__a);\n"
            f"    const unsigned char *__q = (const unsigned char *)&__src;\n"
            f"    unsigned char *__p = (unsigned char *)&__r;\n"
            f"    for (int __i = 0; __i < {n}; __i++)\n"
            f"        if (!((__k >> __i) & 1))\n"
            f"            for (int __b = 0; __b < {EB}; __b++)\n"
            f"                __p[__i * {EB} + __b] = __q[__i * {EB} + __b];\n"
            f"    return __r;\n"
            f"}}\n"
        )
        zero = (
            f"static __inline__ {ret} __attribute__((__always_inline__))\n"
            f"{prefix}_maskz_{name}({mk} __k, {src} __a)\n"
            f"{{\n"
            f"    {ret} __r = {prefix}_{name}(__a);\n"
            f"    unsigned char *__p = (unsigned char *)&__r;\n"
            f"    for (int __i = 0; __i < {n}; __i++)\n"
            f"        if (!((__k >> __i) & 1))\n"
            f"            for (int __b = 0; __b < {EB}; __b++)\n"
            f"                __p[__i * {EB} + __b] = 0;\n"
            f"    return __r;\n"
            f"}}\n"
        )
        self.add(f"{prefix}_mask_{name}", merge)
        self.add(f"{prefix}_maskz_{name}", zero)


HELPERS = """\
/* Scalar helpers for the float -> int conversions.  Non-truncating forms round to
 * nearest-even (the default MXCSR mode).  An input that is NaN or outside the
 * destination range yields the integer indefinite value. */
static __inline__ double __attribute__((__always_inline__))
__ccc_cvt_round(double __x, int __t)
{
    double __ax = __x < 0.0 ? -__x : __x;
    double __r;
    if (!(__ax < 4503599627370496.0))
        return __x; /* >= 2^52, infinite or NaN: already integral or invalid */
    __r = (__ax + 4503599627370496.0) - 4503599627370496.0;
    if (__t && __r > __ax)
        __r -= 1.0;
    return __x < 0.0 ? -__r : __r;
}

static __inline__ int __attribute__((__always_inline__))
__ccc_cvt_to_i32(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= -2147483648.0 && __r <= 2147483647.0)
        return (int)__r;
    return -2147483647 - 1;
}

static __inline__ unsigned int __attribute__((__always_inline__))
__ccc_cvt_to_u32(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= 0.0 && __r <= 4294967295.0)
        return (unsigned int)__r;
    return 0xffffffffu;
}

static __inline__ long long __attribute__((__always_inline__))
__ccc_cvt_to_i64(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= -9223372036854775808.0 && __r < 9223372036854775808.0)
        return (long long)__r;
    return -9223372036854775807LL - 1;
}

static __inline__ unsigned long long __attribute__((__always_inline__))
__ccc_cvt_to_u64(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= 0.0 && __r < 18446744073709551616.0)
        return (unsigned long long)__r;
    return ~0ULL;
}
"""


def build_block():
    g = Gen()
    g.narrowing()
    g.float_to_int()
    g.int_to_float()
    names = [n for n, _ in g.funcs]
    dups = {n for n in names if names.count(n) > 1}
    if dups:
        sys.exit(f"generator produced duplicate names: {sorted(dups)}")
    body = "\n".join(text for _, text in g.funcs)
    return names, f"{BEGIN}\n{HELPERS}\n{body}{END}\n"


def remove_definitions(text, names):
    """Remove standalone definitions (static functions or #define macros) of `names`
    from `text`.  A function definition runs from its optional `static` line through
    the closing `}` at column 0."""
    lines = text.split("\n")
    out = []
    i = 0
    wanted = set(names)
    removed = 0
    while i < len(lines):
        line = lines[i]
        m = re.match(r"^(_mm\w*)\(", line)
        m2 = re.match(r"^#define\s+(_mm\w+)\(", line)
        nm = m.group(1) if m else (m2.group(1) if m2 else None)
        if nm in wanted:
            # drop a preceding `static ...` declaration line that was already emitted
            if out and out[-1].startswith("static __inline__"):
                out.pop()
            if m2:
                while lines[i].rstrip().endswith("\\"):
                    i += 1
                i += 1
            else:
                while i < len(lines) and lines[i] != "}":
                    i += 1
                i += 1
            # drop one blank line that separated the definition from the next
            if i < len(lines) and lines[i] == "" and out and out[-1] == "":
                i += 1
            removed += 1
            continue
        out.append(line)
        i += 1
    return "\n".join(out), removed


def splice(header_text, block):
    if BEGIN in header_text:
        a = header_text.index(BEGIN)
        b = header_text.index(END) + len(END) + 1
        return header_text[:a] + block + header_text[b:]
    i = header_text.rindex("#endif")
    return header_text[:i] + block + "\n" + header_text[i:]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--write", action="store_true")
    mode.add_argument("--check", action="store_true")
    args = ap.parse_args()

    names, block = build_block()
    current = HEADER.read_text()

    if args.check:
        ok = False
        if BEGIN in current:
            a = current.index(BEGIN)
            b = current.index(END) + len(END) + 1
            ok = current[a:b] == block
        if not ok:
            print("gen_avx512_convert: header block is stale; run with --write", file=sys.stderr)
            return 1
        return 0

    # Strip hand-written definitions of the generated names from every bundled header.
    for hdr in sorted(INCLUDE_DIRS[0].glob("*.h")):
        text = hdr.read_text()
        if hdr == HEADER and BEGIN in text:
            a = text.index(BEGIN)
            b = text.index(END) + len(END) + 1
            head = remove_definitions(text[:a], names)[0]
            tail = remove_definitions(text[b:], names)[0]
            new = head + block + tail
        else:
            stripped, removed = remove_definitions(text, names)
            if hdr == HEADER:
                new = splice(stripped, block)
            else:
                new = stripped
                if removed:
                    print(f"removed {removed} stale definition(s) from {hdr.name}")
        if new != text:
            hdr.write_text(new)
    print(f"generated {len(names)} definitions into {HEADER.name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
