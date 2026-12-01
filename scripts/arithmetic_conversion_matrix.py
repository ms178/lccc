#!/usr/bin/env python3
"""Every conversion between the arithmetic types, against GCC.

C converts a value of one arithmetic type to another in one way (C11 6.3.1),
and a compiler does it in many places. A cast of a constant is folded: by
the analyzer's evaluator where the language wants a constant (an enumerator,
a `case` label, a static assertion), by the lowering's evaluator in a static
initializer, by either in an expression, by the optimizer once a value has
been propagated into the cast. Each of those is another implementation of
the conversion the code generator emits and libgcc performs, and nothing
holds them to one answer but a comparison. This is the comparison: every
source type with values at its edges, converted to every target type, alone
and through a second type on the way, in every one of those places.

    row    = (source type, value) -> [middle type ->] target type
    cell   = the row in one context:
               static       `static T s = (T)V;`
               enumerator   `enum { e = digest((T)V) };`
               expression   `(T)V` in a function
               initializer  `static T i = V;`: converted as if by assignment
               const        `const T c = V;` in a function, then read
               propagated   `(T)p` of a local `p` that holds V
               run time     `(T)v` of a `volatile v` that holds V

For each row the generated program prints what the seven cells hold, and
lccc's must be what GCC folds the row to. The first five are folded by the
front end, each by a path of its own: the constants of the language, an
expression, the conversion of an initializer, the value recorded for a const
object. The local variable's value reaches the cast in the optimizer, which
has folders of its own; the volatile one is converted by the code the
compiler emits and by libgcc. The last two are there so that a row which is
folded right and converted wrong, by the optimizer or at run time, is seen
too.

Rows whose conversion is undefined are not generated: a floating value
outside the range of the integer type it converts to (C11 6.3.1.4p1), which
GCC folds to a saturated value and converts at run time to whatever the
instruction leaves. `convert` decides that exactly, on rationals.

    arithmetic_conversion_matrix.py --check --lccc BIN --gcc gcc-16
                    the gate: x86-64 and i686, optimized and not (`PLAN`)
    arithmetic_conversion_matrix.py --check --lccc BIN [--target i686] [--opt=-O0] [--no-chains]
                    one configuration
    arithmetic_conversion_matrix.py --self-test
    arithmetic_conversion_matrix.py --emit DIR [--target i686]
                    write the programs of one configuration, run nothing
"""

from __future__ import annotations

import argparse
import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from fractions import Fraction

# ----------------------------------------------------------------------------
# The types.


@dataclass(frozen=True)
class Ty:
    name: str  # C spelling
    kind: str  # "int", "bool", "float"
    bits: int = 0  # integer width, or the significand's precision
    signed: bool = True
    emax: int = 0  # floating: largest exponent e with 2^e representable
    emin: int = 0  # floating: exponent of the smallest subnormal
    only64: bool = False

    @property
    def ident(self) -> str:
        return self.name.replace(" ", "_").replace("_Bool", "bool")


def int_types(target: str) -> list[Ty]:
    long_bits = 64 if target == "x86_64" else 32
    types = [
        Ty("_Bool", "bool", 1, False),
        Ty("signed char", "int", 8, True),
        Ty("unsigned char", "int", 8, False),
        Ty("short", "int", 16, True),
        Ty("unsigned short", "int", 16, False),
        Ty("int", "int", 32, True),
        Ty("unsigned", "int", 32, False),
        Ty("long", "int", long_bits, True),
        Ty("unsigned long", "int", long_bits, False),
        Ty("long long", "int", 64, True),
        Ty("unsigned long long", "int", 64, False),
    ]
    if target == "x86_64":
        types += [
            Ty("__int128", "int", 128, True, only64=True),
            Ty("unsigned __int128", "int", 128, False, only64=True),
        ]
    return types


FLOAT = Ty("float", "float", 24, emax=127, emin=-149)
DOUBLE = Ty("double", "float", 53, emax=1023, emin=-1074)
LDOUBLE = Ty("long double", "float", 64, emax=16383, emin=-16445)
FLOAT128 = Ty("_Float128", "float", 113, emax=16383, emin=-16494)
FLOAT_TYPES = [FLOAT, DOUBLE, LDOUBLE, FLOAT128]


def all_types(target: str) -> list[Ty]:
    return int_types(target) + FLOAT_TYPES


# ----------------------------------------------------------------------------
# Exact conversion, to know which rows are defined (and for the self-test).


def round_to(value: Fraction, ty: Ty) -> Fraction:
    """`value` rounded to nearest, ties to even, in the format of `ty`.

    Returns the rational the format holds; an overflow returns the rational
    2^(emax+1), which no caller converts further (see `in_range`).
    """
    if value == 0:
        return value
    sign = -1 if value < 0 else 1
    mag = abs(value)
    # e with 2^e <= mag < 2^(e+1)
    e = mag.numerator.bit_length() - mag.denominator.bit_length()
    if Fraction(2) ** e > mag:
        e -= 1
    elif Fraction(2) ** (e + 1) <= mag:
        e += 1
    # the unit in the last place: 2^(e - p + 1), not below the subnormal's
    ulp_exp = max(e - ty.bits + 1, ty.emin)
    ulp = Fraction(2) ** ulp_exp
    quotient = mag / ulp
    lower = quotient.numerator // quotient.denominator
    rest = quotient - lower
    if rest > Fraction(1, 2) or (rest == Fraction(1, 2) and lower % 2 == 1):
        lower += 1
    result = lower * ulp
    if result >= Fraction(2) ** (ty.emax + 1):
        result = Fraction(2) ** (ty.emax + 1)
    return sign * result


def int_range(ty: Ty) -> tuple[int, int]:
    if ty.kind == "bool":
        return 0, 1
    if ty.signed:
        return -(1 << (ty.bits - 1)), (1 << (ty.bits - 1)) - 1
    return 0, (1 << ty.bits) - 1


def convert(value: Fraction, src: Ty, dst: Ty) -> Fraction | None:
    """The value of `(dst)value` for a `value` of type `src`; None if undefined."""
    if dst.kind == "bool":
        return Fraction(int(value != 0))
    if dst.kind == "float":
        out = round_to(value, dst)
        if abs(out) >= Fraction(2) ** (dst.emax + 1):
            return None  # an infinity: left out, its text differs by libc
        return out
    lo, hi = int_range(dst)
    if src.kind == "float":
        whole = int(value)  # toward zero
        if whole < lo or whole > hi:
            return None  # C11 6.3.1.4p1: undefined
        return Fraction(whole)
    whole = int(value)
    span = hi - lo + 1
    return Fraction((whole - lo) % span + lo)


# ----------------------------------------------------------------------------
# The values of each source type, as C text and as rationals.


# Integers a chain of two casts starts from: the edges of each width and the
# first integers each floating format cannot hold.
CHAIN_INTS = {
    -1, 0, 200, -129, 3000000000, (1 << 24) + 1, -((1 << 24) + 1), (1 << 32) + 1,
    -((1 << 32) + 1), (1 << 53) + 1, (1 << 60) + (1 << 36) + 1, (1 << 63) + 1025,
    (1 << 64) + 3, (1 << 100) + 1, (1 << 126) + (1 << 62) + 1,
}
# Final types a chain leaves out: each converts as a neighbour that stays
# (`short` as `signed char`, `long` as `int` or `long long`, ...), and the
# single casts cover all of them.
CHAIN_SKIPPED_TARGETS = {"unsigned char", "short", "long", "unsigned long", "unsigned __int128"}
CHAIN_FLOATS = {
    "-0.5", "0.99", "-1.5", "3.7", "255.5", "-129.0", "65535.9", "16777217.0",
    "2147483648.0", "4294967296.5", "9007199254740993.0", "1e10", "-1e18",
    "18446744073709551615.0", "1e30",
}


def source_values(ty: Ty, chain: bool = False) -> list[tuple[str, Fraction]]:
    """The values of type `ty` the matrix converts: `(C text, value)`.

    `chain` selects the smaller set that the two-cast rows start from.
    """
    if ty.kind == "bool":
        return [("0", Fraction(0)), ("1", Fraction(1))]
    if ty.kind == "int":
        lo, hi = int_range(ty)
        picks = {lo, lo + 1, -1, 0, 1, hi - 1, hi, -7, 200, -129}
        # where the floating formats run out of bits, and the neighbours of
        # the midpoints (rounding to even, from the integer itself)
        for p in (24, 53, 64, 113):
            for delta in (-1, 0, 1, 2, 3):
                picks.add((1 << p) + delta)
                picks.add(-((1 << p) + delta))
        picks |= {
            (1 << 32) + 1,
            -((1 << 32) + 1),
            (1 << 31),
            (1 << 31) + 1,
            3000000000,
            (1 << 60) + (1 << 36) + 1,  # above a float midpoint by one
            (1 << 60) + (1 << 36),  # a float midpoint: to even, down
            (1 << 60) + (3 << 36),  # a float midpoint: to even, up
            (1 << 63) + (1 << 39) + 1,
            (1 << 63) + 1025,  # above a double midpoint by one
            (1 << 100) + 1,
            -((1 << 100) + 1),
            (1 << 127) + (1 << 70),
            # x87 midpoints of a 127- and a 128-bit integer: one above (a
            # rounding to binary128 on the way drops the one and leaves a
            # tie that goes the other way), the tie down, the tie up
            (1 << 126) + (1 << 62) + 1,
            (1 << 126) + (1 << 62),
            (1 << 126) + (3 << 62),
            -((1 << 126) + (1 << 62) + 1),
            (1 << 127) + (1 << 63) + 1,
            # binary128 midpoints
            (1 << 127) + (1 << 14),
            (1 << 127) + (1 << 14) + 1,
            (1 << 127) + (3 << 14),
            (1 << 126) + (1 << 13) + 1,
            -((1 << 126) + (3 << 13)),
        }
        if chain:
            picks = (picks & CHAIN_INTS) | {lo, hi}
        out = []
        for v in sorted(picks):
            if lo <= v <= hi:
                out.append((c_int_literal(v, ty), Fraction(v)))
        return out
    texts = [
        "0.0", "-0.0", "0.5", "-0.5", "0.99", "-0.99", "1.0", "-1.0", "1.5", "-1.5",
        "2.5", "-2.5", "3.7", "-3.7", "127.9", "-128.9", "255.5", "256.0", "-129.0",
        "32767.9", "-32768.9", "65535.9", "65536.0", "16777216.0", "16777217.0",
        "2147483647.0", "2147483648.0", "-2147483648.0", "-2147483649.0",
        "4294967295.0", "4294967296.0", "4294967296.5", "3000000000.0",
        "9007199254740993.0", "9223372036854775807.0", "9223372036854775808.0",
        "-9223372036854775808.0", "18446744073709551615.0", "18446744073709551616.0",
        "1e10", "-1e10", "1e18", "-1e18", "1e19", "1e30", "-1e30", "1e-30", "0.1",
    ]
    suffix = {"float": "f", "double": "", "long double": "L", "_Float128": "f128"}[ty.name]
    out = []
    for text in texts:
        if chain and text not in CHAIN_FLOATS:
            continue
        exact = Fraction(text)
        held = round_to(exact, ty)
        if abs(held) >= Fraction(2) ** (ty.emax + 1):
            continue
        out.append((text + suffix, held))
    return out


def c_int_literal(v: int, ty: Ty) -> str:
    """A constant expression of type `ty` with the value `v`."""
    if ty.bits == 128:
        hi, lo = (v >> 64) & ((1 << 64) - 1), v & ((1 << 64) - 1)
        return f"(({ty.name})(((unsigned __int128){hi:#x}ULL << 64) | {lo:#x}ULL))"
    if ty.signed:
        lo_bound, _ = int_range(ty)
        if v == lo_bound and ty.bits >= 32:
            suffix = "LL" if ty.bits == 64 else ""
            return f"(({ty.name})(-{-(v + 1)}{suffix} - 1))"
        suffix = "LL" if ty.bits == 64 or abs(v) > 0x7FFFFFFF else ""
        return f"(({ty.name}){v}{suffix})"
    suffix = "ULL" if ty.bits == 64 or v > 0xFFFFFFFF else "U"
    return f"(({ty.name}){v}{suffix})"


# ----------------------------------------------------------------------------
# The rows.


@dataclass(frozen=True)
class Row:
    src: Ty
    text: str
    mid: Ty | None
    dst: Ty
    result: Fraction  # the value the conversion has, by the exact model

    @property
    def operand(self) -> str:
        """What is converted to the target type."""
        return f"({self.mid.name}){self.text}" if self.mid else self.text

    @property
    def expr(self) -> str:
        return f"({self.dst.name}){self.operand}"


def rows(target: str, chains: bool) -> list[Row]:
    types = all_types(target)
    out = []
    for src in types:
        for text, value in source_values(src):
            for dst in types:
                result = convert(value, src, dst)
                if result is not None:
                    out.append(Row(src, text, None, dst, result))
    if not chains:
        return out
    for src in types:
        for text, value in source_values(src, chain=True):
            for mid in types:
                held = convert(value, src, mid)
                if held is None or mid is src:
                    continue
                # A chain says something a single cast does not only if the
                # middle type changes the value or the kind.
                if held == value and mid.kind == src.kind:
                    continue
                for dst in types:
                    if dst is mid or dst.name in CHAIN_SKIPPED_TARGETS:
                        continue
                    result = convert(held, mid, dst)
                    if result is not None:
                        out.append(Row(src, text, mid, dst, result))
    return out


# ----------------------------------------------------------------------------
# The program.

PRELUDE = r"""
#include <stdio.h>
#include <string.h>
typedef unsigned char byte;
/* A value's object representation, most significant byte first: no libc
   formats `_Float128` or `__int128`, and the bytes are what a fold stores.
   x87 `long double`: the ten bytes it has (the padding is not the value's). */
static void bytes(const void *p, int n) {
    const byte *b = p;
    for (int i = n - 1; i >= 0; i--) printf("%02x", b[i]);
}
#define SHOW(T, N, v) do { T t_ = (v); bytes(&t_, N); } while (0)
"""


def value_bytes(ty: Ty) -> str:
    if ty is LDOUBLE:
        return "10"
    return f"(int)sizeof({ty.name})"


LLONG = (-(1 << 63), (1 << 63) - 1)
PRIME = 268435399  # below 2^28: four times a residue is an `int`


def enumerator(row: Row, k: int) -> str:
    """An enumerator that depends on the value of the row's conversion.

    An enumerator is an `int`, so it is a digest: the sign, whether the value
    is zero, and the value's integer part modulo a prime (for a floating
    target, where a `long long` holds that part).
    """
    e, dst = row.expr, row.dst
    digest = f"(({e}) > 0) + 2 * (({e}) == 0)"
    if dst.kind == "float":
        whole = f"(unsigned long long)(long long)({e})" if LLONG[0] <= int(row.result) <= LLONG[1] else ""
    elif dst.bits == 128:
        whole = f"((unsigned long long)((unsigned __int128)({e}) >> 64) ^ (unsigned long long)({e}))"
    else:
        whole = f"(unsigned long long)({e})"
    if whole:
        digest += f" + 4 * (int)({whole} % {PRIME}ULL)"
    return f"enum {{ e_{k} = (int)({digest}) }};"


ROWS_PER_FUNCTION = 25  # a compiler's time grows faster than a function does


def program(chunk: list[Row], first: int) -> str:
    lines = [PRELUDE]
    for k, row in enumerate(chunk, first):
        lines.append(f"static {row.dst.name} s_{k} = {row.expr};")
        lines.append(f"static {row.dst.name} i_{k} = {row.operand};")
        lines.append(enumerator(row, k))
    parts = 0
    for k, row in enumerate(chunk, first):
        if (k - first) % ROWS_PER_FUNCTION == 0:
            if parts:
                lines.append("}")
            lines.append(f"static void part{parts}(void) {{")
            parts += 1
        src, dst = row.src.name, row.dst.name
        n = value_bytes(row.dst)
        mid = f"({row.mid.name})" if row.mid else ""
        lines.append(f"  {{ volatile {src} v_{k} = {row.text}; {src} p_{k} = {row.text}; const {dst} c_{k} = {row.operand};")
        lines.append(f'    printf("%d ", {k}); SHOW({dst}, {n}, s_{k}); printf(" %d ", (int)e_{k});')
        lines.append(f'    SHOW({dst}, {n}, {row.expr}); printf(" "); SHOW({dst}, {n}, i_{k});')
        lines.append(f'    printf(" "); SHOW({dst}, {n}, c_{k}); printf(" "); SHOW({dst}, {n}, ({dst}){mid}p_{k});')
        lines.append(f'    printf(" "); SHOW({dst}, {n}, ({dst}){mid}v_{k}); printf("\\n"); }}')
    lines.append("}")
    lines.append("int main(void) {")
    lines.extend(f"  part{part}();" for part in range(parts))
    lines.append("  return 0;\n}")
    return "\n".join(lines) + "\n"


# ----------------------------------------------------------------------------
# Running.


def compile_and_run(cc: list[str], source: str, workdir: str, tag: str) -> tuple[int, str]:
    exe = os.path.join(workdir, f"{tag}.exe")
    proc = subprocess.run(cc + [source, "-o", exe], capture_output=True, text=True)
    if proc.returncode != 0:
        return proc.returncode, proc.stderr
    run = subprocess.run([exe], capture_output=True, text=True, timeout=120)
    if run.returncode != 0:
        return 1000 + run.returncode, run.stdout + run.stderr
    return 0, run.stdout


def target_flags(target: str) -> list[str]:
    return [] if target == "x86_64" else ["-m32", "-fno-pic"]


CELLS = ("static", "enumerator", "expression", "initializer", "const", "propagated", "run time")


def expected_cells(oracle_line: str, target: str) -> tuple[list[str] | None, str]:
    """What lccc's line must be, from the oracle's line for the same row.

    The enumerator is the oracle's. Every other cell is the value the oracle
    folds the row to: a conversion is one correctly rounded operation, so it
    has one result whoever performs it and wherever it is written.

    For the two converted cells that is not what GCC's own say on i686, and
    it is the reason they are not read there. The x87 holds a `float` at
    extended precision until it is stored; C has a cast round to its type all
    the same (C11 6.3.1.8p2, footnote), and lccc does. GCC's GNU dialects do
    not (`(long double)(float)x` of a `long long x` keeps every bit of `x` at
    run time), and `-fexcess-precision=standard` makes the casts round but
    also gives a constant such as `-2147483649.0f` its excess precision, so
    the program the oracle is asked about is no longer the same one. Where
    the oracle's cells must agree with each other and do not, the row is
    reported and has no oracle.
    """
    parts = oracle_line.split()
    if len(parts) != 1 + len(CELLS):
        return None, f"malformed oracle line: {oracle_line!r}"
    row, static, enumerator, expression, initializer, const, propagated, run = parts
    folded = {"expression": expression, "initializer": initializer, "const": const}
    if target == "x86_64":
        folded |= {"propagated": propagated, "run time": run}
    for name, cell in folded.items():
        if cell != static:
            return None, f"the oracle's static cell is {static} and its {name} cell {cell}"
    return [row, static, enumerator] + [static] * 5, ""


def run_chunk(args: argparse.Namespace, flags: list[str], workdir: str, chunk: list[Row], first: int):
    """One program: `("oracle", text)`, `("lccc", text)` or `("lines", (gcc, lccc))`."""
    source = os.path.join(workdir, f"m{first}.c")
    with open(source, "w") as handle:
        handle.write(program(chunk, first))
    grc, gout = compile_and_run([args.gcc] + flags, source, workdir, f"g{first}")
    if grc != 0:
        return "oracle", f"rc={grc}\n{gout[:2000]}"
    lrc, lout = compile_and_run([args.lccc] + flags, source, workdir, f"l{first}")
    if lrc != 0:
        return "lccc", f"rc={lrc}\n" + "\n".join(lout.splitlines()[:12])
    return "lines", (gout.splitlines(), lout.splitlines())


# The gate: what `--check` runs when no single configuration is asked for.
# Optimized, every row; unoptimized, where the folds are the same code and
# the converted cells are the emitted conversions one by one, the single
# casts.
PLAN = (
    ("x86_64", "-O2", True),
    ("x86_64", "-O0", False),
    ("i686", "-O2", True),
    ("i686", "-O0", False),
)


def emit(args: argparse.Namespace, target: str, chains: bool) -> int:
    all_rows = rows(target, chains)[: args.limit or None]
    os.makedirs(args.emit, exist_ok=True)
    for first in range(0, len(all_rows), args.chunk):
        with open(os.path.join(args.emit, f"m{first}.c"), "w") as handle:
            handle.write(program(all_rows[first : first + args.chunk], first))
    print(f"arithmetic_conversion_matrix: {len(all_rows)} rows written to {args.emit}")
    return 0


def check(args: argparse.Namespace, target: str, opt: str, chains: bool) -> int:
    all_rows = rows(target, chains)[: args.limit or None]
    size = args.chunk
    chunks = [(first, all_rows[first : first + size]) for first in range(0, len(all_rows), size)]

    flags = target_flags(target) + [opt, "-w"]
    differ: list[tuple[Row, list[str], list[str]]] = []
    suspect: list[tuple[Row, str]] = []
    failed = 0
    with tempfile.TemporaryDirectory(prefix="conversion-matrix-") as workdir:
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
            results = pool.map(lambda item: run_chunk(args, flags, workdir, item[1], item[0]), chunks)
            for (first, chunk), (kind, payload) in zip(chunks, results):
                if kind == "oracle":
                    print(f"arithmetic_conversion_matrix: GCC failed on rows {first}..: {payload}")
                    return 2
                if kind == "lccc":
                    failed += len(chunk)
                    print(f"arithmetic_conversion_matrix: lccc failed on rows {first}..{first + len(chunk) - 1}: {payload}")
                    continue
                glines, llines = payload
                for k, row in enumerate(chunk):
                    want, why = expected_cells(glines[k] if k < len(glines) else "", target)
                    if want is None:
                        suspect.append((row, why))
                        continue
                    have = llines[k].split() if k < len(llines) else ["<missing>"]
                    if have != want:
                        differ.append((row, want, have))

    by_cell = dict.fromkeys(CELLS, 0)
    for _, want, have in differ:
        for name, a, b in zip(CELLS, want[1:], have[1:] + ["<missing>"] * len(CELLS)):
            by_cell[name] += a != b
    print(
        f"arithmetic_conversion_matrix [{target} {opt}{'' if chains else ', single casts'}]: {len(all_rows)} rows, "
        f"{len(all_rows) - len(differ) - len(suspect) - failed} same, {len(differ)} differ "
        f"({', '.join(f'{k} {v}' for k, v in by_cell.items())}), "
        f"{len(suspect)} without an oracle, {failed} in programs lccc did not compile"
    )
    for row, want, have in differ[: args.show]:
        print(f"  {row.expr}\n      want: {' '.join(want)}\n      lccc: {' '.join(have)}")
    if len(differ) > args.show:
        print(f"  ... {len(differ) - args.show} more")
    for row, why in suspect[: args.show]:
        print(f"  {row.expr}\n      {why}")
    return 0 if not differ and not failed and not suspect else 1


# ----------------------------------------------------------------------------
# Self-test: the exact model, which decides what is generated.


def self_test() -> int:
    f = Fraction
    # round to nearest, ties to even
    assert round_to(f(16777217), FLOAT) == 16777216
    assert round_to(f(16777219), FLOAT) == 16777220
    assert round_to(f(-16777217), FLOAT) == -16777216
    assert round_to(f((1 << 60) + (1 << 36) + 1), FLOAT) == (1 << 60) + (1 << 37)
    assert round_to(f((1 << 60) + (1 << 36)), FLOAT) == 1 << 60
    assert round_to(f(9007199254740993), DOUBLE) == 9007199254740992
    assert round_to(f(9007199254740995), DOUBLE) == 9007199254740996
    assert round_to(f((1 << 64) + 1), LDOUBLE) == 1 << 64
    assert round_to(f((1 << 64) + 3), LDOUBLE) == (1 << 64) + 4
    assert round_to(f(1, 10), FLOAT) == f(13421773, 1 << 27)
    assert round_to(f(1, 3), DOUBLE) == f(6004799503160661, 1 << 54)
    assert round_to(f(5, 10), FLOAT) == f(1, 2)
    # a subnormal has fewer bits
    assert round_to(f(3, 1 << 150), FLOAT) == f(4, 1 << 150)
    # conversions
    i32 = Ty("int", "int", 32, True)
    u32 = Ty("unsigned", "int", 32, False)
    u8 = Ty("unsigned char", "int", 8, False)
    i8 = Ty("signed char", "int", 8, True)
    boolean = Ty("_Bool", "bool", 1, False)
    assert convert(f(-1), i32, u32) == 4294967295
    assert convert(f(200), i32, i8) == -56
    assert convert(f(-129), i32, i8) == 127
    assert convert(f(256), i32, u8) == 0
    assert convert(f(256), i32, boolean) == 1
    assert convert(f(1, 2), DOUBLE, boolean) == 1
    assert convert(f(-37, 10), DOUBLE, i32) == -3
    assert convert(f(-1, 2), DOUBLE, u32) == 0  # truncates to 0: defined
    assert convert(f(-1), DOUBLE, u32) is None
    assert convert(f(2147483648), DOUBLE, i32) is None
    assert convert(f(2147483647) + f(9, 10), DOUBLE, i32) == 2147483647
    assert convert(f(4294967296), DOUBLE, u32) is None
    assert convert(f(-1), i32, FLOAT) == -1
    assert convert(f(10) ** 39, DOUBLE, FLOAT) is None
    # literals have the value they are written for
    for ty in int_types("x86_64"):
        for text, value in source_values(ty):
            lo, hi = int_range(ty)
            assert lo <= value <= hi, (ty.name, text)
    # the rows: no undefined conversion among them, both targets non-empty
    for target in ("x86_64", "i686"):
        generated = rows(target, True)
        assert len(generated) > 5000, len(generated)
        assert all(r.dst.only64 is False or target == "x86_64" for r in generated)
    text = program(rows("x86_64", False)[:3], 0)
    assert all(part in text for part in ("static", "enum { e_0", "volatile", " p_0 = ", " i_0 = ", " c_0 = "))
    # `i386` is a macro on i686: a generated name is never a letter and a number
    wide = program(rows("i686", False)[:400], 0)
    assert not re.search(r"\b[sievpc]\d+\b", wide) and "i_386" in wide
    assert program(rows("x86_64", False)[:60], 0).count("static void part") == 3
    # the reference: the folded value, in the run-time cell too
    same = ["7", "aa", "3", "aa", "aa", "aa", "aa", "aa"]
    assert expected_cells("7 aa 3 aa aa aa aa aa", "x86_64") == (same, "")
    assert expected_cells("7 aa 3 aa aa aa bb cc", "i686") == (same, "")
    assert expected_cells("7 aa 3 aa aa aa aa bb", "x86_64")[0] is None
    assert expected_cells("7 aa 3 aa aa aa bb aa", "x86_64")[0] is None
    assert expected_cells("7 aa 3 cc aa aa aa aa", "i686")[0] is None
    assert expected_cells("7 aa 3 aa cc aa aa aa", "i686")[0] is None
    assert expected_cells("7 aa 3 aa aa cc aa aa", "i686")[0] is None
    assert expected_cells("7 aa 3 aa aa aa", "i686")[0] is None
    assert expected_cells("", "i686")[0] is None
    # the gate covers both targets, optimized with every row
    assert {(t, o) for t, o, _ in PLAN} == {(t, o) for t in ("x86_64", "i686") for o in ("-O2", "-O0")}
    assert all(chains for _, o, chains in PLAN if o == "-O2")
    print("arithmetic_conversion_matrix: self-test OK")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--lccc")
    parser.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    parser.add_argument("--check", action="store_true", help="the gate: every configuration of PLAN")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--emit", metavar="DIR", help="write the programs of one configuration")
    parser.add_argument("--target", choices=("x86_64", "i686"), help="one configuration: its target")
    parser.add_argument("--opt", help="one configuration: its level, as `--opt=-O0`")
    parser.add_argument("--no-chains", action="store_true", help="one configuration: single casts")
    parser.add_argument("--chunk", type=int, default=400, help="rows per program")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1, help="programs in flight")
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--show", type=int, default=40)
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    one = args.target is not None or args.opt is not None or args.no_chains or args.limit
    plan = ((args.target or "x86_64", args.opt or "-O2", not args.no_chains),) if one else PLAN
    if args.emit:
        return emit(args, plan[0][0], plan[0][2])
    if not args.check or not args.lccc:
        parser.error("--check needs --lccc")
    status = 0
    for target, opt, chains in plan:
        status = max(status, check(args, target, opt, chains))
    if one:
        print("arithmetic_conversion_matrix: one configuration; the gate is `--check` alone")
    print("arithmetic_conversion_matrix: " + ("PASS" if status == 0 else "FAIL"))
    return status


if __name__ == "__main__":
    sys.exit(main())
