#!/usr/bin/env python3
"""Which operand of a commutative operation the result overwrites.

x86 computes `d = a op b` as `d = a; d op= b`.  When the operand the result
is tied to is not read again, the copy disappears and the instruction works
in place.  The backend ties the result to the LEFT operand, and the lowering
keeps source order, so `x[i] * y[i] + s * a` cost two register copies a trip
that `s * a + x[i] * y[i]` did not -- one of them on the recurrence:

    movaps %xmm3, %xmm6        mulsd  %xmm2, %xmm3
    mulsd  %xmm2, %xmm6        addsd  %xmm4, %xmm3
    movaps %xmm4, %xmm3
    addsd  %xmm6, %xmm3

`src/passes/tie_order.rs` puts the operand that dies on the left (and, of
two that die, the one on the loop's recurrence).  This gate pins that:

  1. LOOPS.  In each recurrence kernel -- every one written with the carried
     operand on the RIGHT -- the loop body has no register-to-register copy
     (`movaps`, `movapd`, `movq`, `movl` between two registers).
  2. STRAIGHT-LINE code.  `(a + b * c) * a` and its integer counterpart are
     no longer than a pinned count (the copy the tie saves is gone).
  3. CONTROLS.  With the pass off (`CCC_DISABLE_PASSES=tieorder`) the first
     kernel of each kind HAS the copies, so the check can fail; with AVX
     the floating-point functions are byte for byte what they are with the
     pass off (three-operand forms: nothing is tied, nothing may move); and
     a function of x86-64 integer additions alone is unchanged (`lea` adds
     into a third register and folds the left operand's displacement).
  4. IA-32, where integer addition is tied as well: no function is longer
     with the pass, the straight-line integer one is shorter.
  5. VALUES.  Every kernel returns what it returns with the pass off.

Usage: check_two_address_tie_order.py --lccc PATH
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile

SOURCE = r"""
#include <stdio.h>
#define NOINLINE __attribute__((noinline))

/* Recurrences, each with the carried operand written on the right. */
NOINLINE double f_ema(const double *x, const double *y, int n, double a)
{ double s = 1; for (int i = 0; i < n; i++) s = x[i] * y[i] + s * a; return s; }
NOINLINE double f_ema_both(const double *x, const double *y, int n, double a)
{ double s = 1; for (int i = 0; i < n; i++) s = x[i] * y[i] + a * s; return s; }
NOINLINE double f_affine(const double *x, int n, double a)
{ double s = 2; for (int i = 0; i < n; i++) s = a * s + x[i]; return s; }
NOINLINE float f_affine_float(const float *x, int n, float a)
{ float s = 2; for (int i = 0; i < n; i++) s = a * s + x[i]; return s; }
NOINLINE double f_sum(const double *x, int n)
{ double s = 0; for (int i = 0; i < n; i++) s = x[i] + s; return s; }
NOINLINE double f_product(const double *x, int n)
{ double p = 1; for (int i = 0; i < n; i++) p = x[i] * p; return p; }
NOINLINE unsigned i_and(const unsigned *x, int n)
{ unsigned h = ~0u; for (int i = 0; i < n; i++) h = (x[i] | 1) & (h * 3); return h; }
NOINLINE unsigned i_or(const unsigned *x, int n)
{ unsigned h = 0; for (int i = 0; i < n; i++) h = (x[i] >> 1) | (h + h); return h; }
NOINLINE unsigned i_xor(const unsigned *x, int n)
{ unsigned h = 0; for (int i = 0; i < n; i++) h = x[i] ^ (h << 5); return h; }
NOINLINE unsigned i_mul(const unsigned *x, int n)
{ unsigned h = 1; for (int i = 0; i < n; i++) h = (x[i] | 1) * h; return h; }

/* Straight-line code: the left operand is read again, the right one dies. */
NOINLINE double g_float(double a, double b, double c) { return (a + b * c) * a; }
NOINLINE unsigned long g_int(unsigned long a, unsigned long b, unsigned long c)
{ return (a | (b >> 3)) + (a ^ c); }
/* Additions only: on x86-64 `lea` adds into a third register, nothing is tied. */
NOINLINE long g_add(long a, long b, long c) { long t = b + c; return (a + t) + (a + 1) + t; }

int main(void)
{
    static double X[64], Y[64];
    static float XF[64];
    static unsigned U[64];
    for (int i = 0; i < 64; i++) {
        X[i] = 1.0 / (i + 3);
        Y[i] = (i % 7) * 0.3 - 0.9;
        XF[i] = (float)X[i];
        U[i] = (unsigned)i * 2654435761u + 12345u;
    }
    for (int n = 0; n <= 64; n += 9) {
        printf("%d %a %a %a %a %a %a\n", n, f_ema(X, Y, n, 0.999), f_ema_both(X, Y, n, 0.999),
               f_affine(X, n, 0.7), (double)f_affine_float(XF, n, 0.7f), f_sum(X, n),
               f_product(X, n));
        printf("%d %x %x %x %x\n", n, i_and(U, n), i_or(U, n), i_xor(U, n), i_mul(U, n));
    }
    printf("%a %lx %ld\n", g_float(1.5, -2.25, 3.0), g_int(0xf0f0f0f0UL, 0x12345678UL, 0xffUL),
           g_add(7, 9, 12));
    return 0;
}
"""

FLOAT_LOOPS = ("f_ema", "f_ema_both", "f_affine", "f_affine_float", "f_sum", "f_product")
INT_LOOPS = ("i_and", "i_or", "i_xor", "i_mul")
FLOAT_FUNCTIONS = FLOAT_LOOPS + ("g_float",)

REG = r"%[a-z0-9]+"
COPY = re.compile(rf"^(?:v?movap[sd]|v?movdq[au]|movq|movl)\s+{REG},\s*{REG}$")


def run(cmd: list[str], env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    full = dict(os.environ)
    full.pop("CCC_DISABLE_PASSES", None)
    if env:
        full.update(env)
    return subprocess.run(cmd, text=True, capture_output=True, env=full)


def compile_to(lccc: str, flags: list[str], out: str, env: dict[str, str] | None = None) -> None:
    done = run([lccc, *flags, "-o", out], env)
    if done.returncode != 0:
        sys.exit(f"FAIL: {lccc} {' '.join(flags)}\n{done.stdout}{done.stderr}")


def functions(asm: str) -> dict[str, list[str]]:
    """Instructions and local labels of every function, comments stripped."""
    out: dict[str, list[str]] = {}
    cur = None
    for raw in asm.splitlines():
        text = raw.split("#")[0].strip()
        if not text:
            continue
        head = re.match(r"^([A-Za-z_][\w$]*):$", text)
        if head:
            cur = head.group(1)
            out[cur] = []
            continue
        if cur is None:
            continue
        if text.startswith(".size"):
            cur = None
            continue
        if text.startswith(".") and not text.endswith(":"):
            continue
        out[cur].append(text)
    return out


def loop_body(body: list[str], name: str) -> list[str]:
    """The innermost loop: the shortest span from a label to a jump back to it."""
    labels = {t[:-1]: i for i, t in enumerate(body) if t.endswith(":")}
    best = None
    for i, text in enumerate(body):
        jump = re.match(r"^j\w+\s+(\S+)$", text)
        if jump and jump.group(1) in labels and labels[jump.group(1)] < i:
            span = (labels[jump.group(1)], i)
            if best is None or span[1] - span[0] < best[1] - best[0]:
                best = span
    if best is None:
        sys.exit(f"FAIL: {name}: no loop in\n" + "\n".join(body))
    return [t for t in body[best[0]:best[1] + 1] if not t.endswith(":")]


def copies(insts: list[str]) -> list[str]:
    return [t for t in insts if COPY.match(t)]


def instructions(body: list[str]) -> list[str]:
    return [t for t in body if not t.endswith(":")]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", default=os.environ.get("CCC", "target/fastbuild/lccc"))
    args = parser.parse_args()
    lccc = os.path.abspath(args.lccc)
    off = {"CCC_DISABLE_PASSES": "tieorder"}

    with tempfile.TemporaryDirectory(prefix="lccc-tie-order.") as tmp:
        src = os.path.join(tmp, "kernels.c")
        with open(src, "w", encoding="utf-8") as handle:
            handle.write(SOURCE)
        asm = os.path.join(tmp, "kernels.s")

        def text_of(flags: list[str], env: dict[str, str] | None = None) -> dict[str, list[str]]:
            compile_to(lccc, [*flags, "-S", src], asm, env)
            with open(asm, encoding="utf-8") as handle:
                return functions(handle.read())

        # 1. Loops, x86-64 baseline (SSE2: scalar floating point is tied).
        for flags in (["-O2"], ["-O3"], ["-Os"]):
            fns = text_of(flags)
            for name in FLOAT_LOOPS + INT_LOOPS:
                moved = copies(loop_body(fns[name], name))
                if moved:
                    sys.exit(f"FAIL: {' '.join(flags)}: {name}: register copies in the loop: "
                             f"{moved}\n" + "\n".join(loop_body(fns[name], name)))
        print(f"PASS: x86-64: {len(FLOAT_LOOPS) + len(INT_LOOPS)} recurrences written with the "
              "carried operand on the right have no register copy in the loop (-O2, -O3, -Os)")

        # 2. Straight-line code.
        fns = text_of(["-O2"])
        limits = {"g_float": 6, "g_int": 5}
        for name, limit in limits.items():
            count = len(instructions(fns[name]))
            if count > limit:
                sys.exit(f"FAIL: -O2: {name} is {count} instructions, pinned at {limit}:\n"
                         + "\n".join(fns[name]))
        print("PASS: x86-64: straight-line ties within their pins")

        # 3. Controls.
        without = text_of(["-O2"], off)
        for name in ("f_ema", "i_and"):
            if not copies(loop_body(without[name], name)):
                sys.exit(f"FAIL (control): with CCC_DISABLE_PASSES=tieorder {name} has no "
                         "register copy in its loop either; the loop check proves nothing")
        if len(instructions(without["g_float"])) <= limits["g_float"]:
            sys.exit("FAIL (control): with the pass off g_float is within its pin")
        with_avx = text_of(["-O2", "-mavx"])
        without_avx = text_of(["-O2", "-mavx"], off)
        for name in FLOAT_FUNCTIONS:
            if with_avx[name] != without_avx[name]:
                sys.exit(f"FAIL: -mavx: {name} differs with the pass on and off; floating "
                         "point has three-operand forms there and must be left alone")
        # x86-64 integer addition is not this pass's: `lea` adds two
        # registers into a third and folds a displacement of the left
        # operand, so a function of additions alone must not change.
        if fns["g_add"] != without["g_add"]:
            sys.exit("FAIL: -O2: g_add (integer additions only) differs with the pass on and "
                     "off:\n" + "\n".join(fns["g_add"]) + "\n--\n" + "\n".join(without["g_add"]))
        print("PASS: controls: the pass off has the copies; with AVX no floating-point "
              "function changes; x86-64 integer additions are left alone")

        # 4. IA-32.  A different backend (values mostly in slots, operations
        #    through %eax): the loops above come out the same, straight-line
        #    integer code is where the tie shows.  No function may be longer
        #    with the pass, and `g_int` must be shorter.
        probe = run([lccc, "-m32", "-O2", "-msse2", "-fno-pic", "-S", src, "-o", asm])
        if probe.returncode != 0:
            print("SKIP IA-32: this lccc build cannot compile -m32 here")
        else:
            ia32 = text_of(["-m32", "-O2", "-msse2", "-fno-pic"])
            ia32_off = text_of(["-m32", "-O2", "-msse2", "-fno-pic"], off)
            names = FLOAT_FUNCTIONS + INT_LOOPS + ("g_int", "g_add")
            longer = [n for n in names
                      if len(instructions(ia32[n])) > len(instructions(ia32_off[n]))]
            if longer:
                sys.exit(f"FAIL: IA-32: longer with the pass than without: {longer}")
            if len(instructions(ia32["g_int"])) >= len(instructions(ia32_off["g_int"])):
                sys.exit("FAIL: IA-32: g_int is not shorter with the pass; nothing is tied "
                         "there any more?\n" + "\n".join(ia32["g_int"]))
            print(f"PASS: IA-32: {len(names)} functions, none longer with the pass, "
                  "g_int shorter")

        # 5. Values: the pass on and off print the same.
        exe = os.path.join(tmp, "kernels")
        outputs = []
        for env in (None, off):
            compile_to(lccc, ["-O2", src], exe, env)
            done = run([exe])
            if done.returncode != 0:
                sys.exit(f"FAIL: the kernels exit {done.returncode}\n{done.stdout}{done.stderr}")
            outputs.append(done.stdout)
        if outputs[0] != outputs[1]:
            sys.exit("FAIL: the kernels print different values with the pass on and off")
        print("PASS: values: on and off print the same")
    print("two-address-tie-order gate OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
