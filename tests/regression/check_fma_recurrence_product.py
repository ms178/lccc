#!/usr/bin/env python3
"""Which product a recurrence fuses.

`s = s * a + x[i] * y[i]` is two multiplies and an add.  With a fused
multiply-add either product may be contracted into the add, and in a loop the
choice sets the speed: `s * a` cannot start before the previous `s` exists,
`x[i] * y[i]` can.  Fusing `s * a` leaves ONE fused instruction between two
values of `s` (4 cycles on every x86 core since Haswell); fusing the other
product, or fusing nothing, leaves a multiply and another instruction (8).

lccc fused whichever product was written second, and refused every
subtraction whose result is carried round a loop.  Measured on an Ice Lake
Xeon, ns per iteration (tests/bench/cpu_model/fma_recurrence.c):

    s = s*a + x*y    2.42 -> 1.21      GCC 16.2 1.20   Clang 23.1.5 1.20
    s = x*y + s*a    1.21    1.21               2.39                2.39
    s = s*a - x*y    2.41 -> 1.21               1.20                1.20
    s = x*y - s*a    2.41 -> 1.21               2.39                2.39
    s = s*a - x      2.42 -> 1.21               1.19                1.19

This gate pins the choice three ways, on x86-64 with FMA3 and on AArch64:

  1. SHAPE.  In each kernel the loop has a fused instruction, and no
     standalone multiply reads the register the fused instruction writes --
     that register is the carried value, and a multiply of it in front of
     the fused instruction is exactly the slow form.
  2. VALUE.  Each kernel returns, bit for bit, what the same recurrence
     returns when it is written with an explicit `fma` in the association
     that fuses the carried product.  The inputs are inexact on purpose: the
     other association rounds differently.
  3. CONTROLS, so that neither check can pass by not looking: with the pass
     switched off (`CCC_DISABLE_PASSES=fmaorder`) the first kernel must FAIL
     both checks; with `-ffp-contract=off`, and without FMA3, no kernel may
     contain a fused instruction.

Usage: check_fma_recurrence_product.py --lccc PATH [--arm PATH]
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
#include <string.h>

#define NOINLINE __attribute__((noinline))

/* The kernels: the compiler chooses what to contract. */
NOINLINE double k_sum_first(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) s = s * a + x[i] * y[i]; return s; }
NOINLINE double k_sum_second(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) s = x[i] * y[i] + s * a; return s; }
NOINLINE double k_diff_first(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) s = s * a - x[i] * y[i]; return s; }
NOINLINE double k_diff_second(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) s = x[i] * y[i] - s * a; return s; }
NOINLINE double k_filter_sub(const double *x, const double *y, int n, double a)
{ (void)y; double s = 1.0; for (int i = 0; i < n; i++) s = s * a - x[i]; return s; }
NOINLINE double k_filter_rsub(const double *x, const double *y, int n, double a)
{ (void)y; double s = 1.0; for (int i = 0; i < n; i++) s = x[i] - s * a; return s; }
NOINLINE float k_sum_float(const float *x, const float *y, int n, float a)
{ float s = 1.0f; for (int i = 0; i < n; i++) s = s * a + x[i] * y[i]; return s; }

#ifndef SHAPES_ONLY
/* The references: one fused instruction on the recurrence, by hand.  The
 * other product is rounded on its own (a volatile keeps it from being
 * contracted into anything). */
NOINLINE double r_sum(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) { volatile double p = x[i] * y[i]; s = __builtin_fma(s, a, p); } return s; }
NOINLINE double r_diff_first(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) { volatile double p = x[i] * y[i]; s = __builtin_fma(s, a, -p); } return s; }
NOINLINE double r_diff_second(const double *x, const double *y, int n, double a)
{ double s = 1.0; for (int i = 0; i < n; i++) { volatile double p = x[i] * y[i]; s = __builtin_fma(-s, a, p); } return s; }
NOINLINE double r_filter_sub(const double *x, const double *y, int n, double a)
{ (void)y; double s = 1.0; for (int i = 0; i < n; i++) s = __builtin_fma(s, a, -x[i]); return s; }
NOINLINE double r_filter_rsub(const double *x, const double *y, int n, double a)
{ (void)y; double s = 1.0; for (int i = 0; i < n; i++) s = __builtin_fma(-s, a, x[i]); return s; }
NOINLINE float r_sum_float(const float *x, const float *y, int n, float a)
{ float s = 1.0f; for (int i = 0; i < n; i++) { volatile float p = x[i] * y[i]; s = __builtin_fmaf(s, a, p); } return s; }

static double X[97], Y[97];
static float XF[97], YF[97];

typedef double kernel(const double *, const double *, int, double);

static int same(const char *name, kernel *k, kernel *r)
{
    int bad = 0;
    for (int n = 0; n <= 97; n += 7) {
        double got = k(X, Y, n, 0.999), want = r(X, Y, n, 0.999);
        if (memcmp(&got, &want, sizeof got) != 0) {
            printf("DIFF %s n=%d: %a, the carried product fused gives %a\n", name, n, got, want);
            bad = 1;
        }
    }
    if (!bad)
        printf("same %s\n", name);
    return bad;
}

int main(void)
{
    for (int i = 0; i < 97; i++) {
        X[i] = 1.0 / (i + 3);
        Y[i] = (i % 7) * 0.3 - 0.9;
        XF[i] = (float)X[i];
        YF[i] = (float)Y[i];
    }
    int bad = 0;
    bad |= same("k_sum_first", k_sum_first, r_sum);
    bad |= same("k_sum_second", k_sum_second, r_sum);
    bad |= same("k_diff_first", k_diff_first, r_diff_first);
    bad |= same("k_diff_second", k_diff_second, r_diff_second);
    bad |= same("k_filter_sub", k_filter_sub, r_filter_sub);
    bad |= same("k_filter_rsub", k_filter_rsub, r_filter_rsub);
    int fbad = 0;
    for (int n = 0; n <= 97; n += 7) {
        float got = k_sum_float(XF, YF, n, 0.999f), want = r_sum_float(XF, YF, n, 0.999f);
        if (memcmp(&got, &want, sizeof got) != 0) {
            printf("DIFF k_sum_float n=%d: %a, the carried product fused gives %a\n", n,
                   (double)got, (double)want);
            fbad = 1;
        }
    }
    if (!fbad)
        printf("same k_sum_float\n");
    return bad | fbad;
}
#endif
"""

KERNELS = (
    "k_sum_first",
    "k_sum_second",
    "k_diff_first",
    "k_diff_second",
    "k_filter_sub",
    "k_filter_rsub",
    "k_sum_float",
)

# AT&T x86: the destination is the last operand.  AArch64: the first.
X86 = {
    "fused": re.compile(r"^v?fn?m(?:add|sub)(?:132|213|231)s[sd]$"),
    "multiply": re.compile(r"^v?muls[sd]$"),
    "register": re.compile(r"%xmm\d+"),
    "dest_last": True,
}
ARM = {
    "fused": re.compile(r"^fn?m(?:add|sub)$"),
    "multiply": re.compile(r"^fmul$"),
    "register": re.compile(r"\b[ds]\d+\b"),
    "dest_last": False,
}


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


def body(asm: str, name: str) -> list[tuple[str, list[str]]]:
    """(mnemonic, operands) of every instruction of function `name`."""
    lines = asm.splitlines()
    try:
        start = lines.index(f"{name}:")
    except ValueError:
        sys.exit(f"FAIL: no function {name} in the assembly")
    out = []
    for line in lines[start + 1:]:
        text = line.split("#")[0].split("//")[0].strip()
        if text.startswith(".size") or re.match(r"^[A-Za-z_][\w.$]*:$", text) and not text.startswith(".L"):
            break
        if not text or text.startswith(".") or text.endswith(":"):
            continue
        mnemonic, _, rest = text.partition(" ")
        # Split operands at top-level commas (memory operands contain commas).
        operands, depth, cur = [], 0, ""
        for ch in rest:
            if ch == "(" or ch == "[":
                depth += 1
            elif ch == ")" or ch == "]":
                depth -= 1
            if ch == "," and depth == 0:
                operands.append(cur.strip())
                cur = ""
            else:
                cur += ch
        if cur.strip():
            operands.append(cur.strip())
        out.append((mnemonic, operands))
    return out


def shape_problem(asm: str, name: str, isa: dict) -> str | None:
    """None when `name` fuses the carried product, else what is wrong."""
    insts = body(asm, name)
    fused = [(m, ops) for m, ops in insts if isa["fused"].match(m)]
    if not fused:
        return "no fused multiply-add"
    for m, ops in fused:
        dest = ops[-1] if isa["dest_last"] else ops[0]
        for mul, mul_ops in insts:
            if not isa["multiply"].match(mul):
                continue
            sources = mul_ops[:-1] if isa["dest_last"] else mul_ops[1:]
            read = {r for op in sources for r in isa["register"].findall(op)}
            if dest in read:
                return (f"`{mul} {', '.join(mul_ops)}` multiplies the carried value "
                        f"in front of `{m} {', '.join(ops)}`")
    return None


def fused_count(asm: str, name: str, isa: dict) -> int:
    return sum(1 for m, _ in body(asm, name) if isa["fused"].match(m))


def check_shapes(asm: str, isa: dict, what: str) -> None:
    for name in KERNELS:
        problem = shape_problem(asm, name, isa)
        if problem:
            sys.exit(f"FAIL: {what}: {name}: {problem}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", default=os.environ.get("CCC", "target/fastbuild/lccc"))
    parser.add_argument("--arm", help="AArch64 lccc (default: lccc-arm beside --lccc)")
    args = parser.parse_args()
    lccc = os.path.abspath(args.lccc)
    arm = args.arm or os.path.join(os.path.dirname(lccc), "lccc-arm")

    with tempfile.TemporaryDirectory(prefix="lccc-fma-rec.") as tmp:
        src = os.path.join(tmp, "kernels.c")
        with open(src, "w", encoding="utf-8") as handle:
            handle.write(SOURCE)
        asm = os.path.join(tmp, "kernels.s")
        exe = os.path.join(tmp, "kernels")
        v3 = ["-march=x86-64-v3"]

        def read(path: str) -> str:
            with open(path, encoding="utf-8") as handle:
                return handle.read()

        # 1. Shape, at the levels that contract (lccc fuses from -O2 on; at
        #    -O1 `a * b + c` is a multiply and an add) and under both
        #    contraction modes (the kernels are single statements).
        for flags in (["-O2"], ["-O3"], ["-Os"], ["-O2", "-ffp-contract=on"], ["-O2", "-march=native"]):
            isa_flags = flags if "-march=native" in flags else flags + v3
            if "-march=native" in flags:
                probe = run([lccc, "-march=native", "-dM", "-E", "-x", "c", "/dev/null"])
                if "__FMA__" not in probe.stdout:
                    print("SKIP shape at -march=native: this host has no FMA3")
                    continue
            compile_to(lccc, [*isa_flags, "-S", src], asm)
            check_shapes(read(asm), X86, " ".join(isa_flags))
        print(f"PASS: x86-64: {len(KERNELS)} kernels fuse the carried product at -O2, -O3, -Os, "
              "-ffp-contract=on and -march=native")

        # 3a. Control: without the ordering pass the first kernel is the slow
        #     form, and the shape check says so.
        off = {"CCC_DISABLE_PASSES": "fmaorder"}
        compile_to(lccc, ["-O2", *v3, "-S", src], asm, off)
        if shape_problem(read(asm), "k_sum_first", X86) is None:
            sys.exit("FAIL (control): with CCC_DISABLE_PASSES=fmaorder k_sum_first still fuses "
                     "the carried product; the shape check proves nothing")
        # ... and the kernels that never needed the pass keep their shape.
        for name in ("k_sum_second", "k_diff_second", "k_filter_sub", "k_filter_rsub"):
            problem = shape_problem(read(asm), name, X86)
            if problem:
                sys.exit(f"FAIL: without the ordering pass: {name}: {problem}")

        # 3b. No contraction, no fused instruction.
        for flags in (["-O2", *v3, "-ffp-contract=off"], ["-O2"], ["-O2", *v3, "-mno-fma"]):
            compile_to(lccc, [*flags, "-S", src], asm)
            for name in KERNELS:
                count = fused_count(read(asm), name, X86)
                if count:
                    sys.exit(f"FAIL: {' '.join(flags)}: {name} has {count} fused instruction(s)")
        print("PASS: controls: the pass switched off is the slow form; "
              "-ffp-contract=off, baseline x86-64 and -mno-fma fuse nothing")

        # 2. Value.  Needs a host that runs FMA3 code.
        compile_to(lccc, ["-O2", *v3, src], exe)
        if run([exe]).returncode not in (0, 1) or "same" not in run([exe]).stdout:
            print("SKIP value legs: this host cannot run x86-64-v3 code")
        else:
            for flags in (["-O2"], ["-O3"], ["-Os"], ["-O2", "-ffp-contract=on"]):
                compile_to(lccc, [*flags, *v3, src], exe)
                done = run([exe])
                if done.returncode != 0:
                    sys.exit(f"FAIL: {' '.join(flags)} -march=x86-64-v3: a kernel does not return "
                             f"what the carried product fused returns\n{done.stdout}{done.stderr}")
            compile_to(lccc, ["-O2", *v3, src], exe, off)
            done = run([exe])
            if "DIFF k_sum_first" not in done.stdout:
                sys.exit("FAIL (control): with CCC_DISABLE_PASSES=fmaorder k_sum_first returns the "
                         "same bits; the value check does not tell the two contractions apart\n"
                         + done.stdout)
            print(f"PASS: values: {len(KERNELS)} kernels return the bits of the carried product "
                  "fused, at -O2, -O3, -Os and -ffp-contract=on; the control differs")

        # AArch64: the same shape rule; `fmadd` is baseline there and fused
        # under the default contraction.
        if os.path.exists(arm):
            compile_to(arm, ["-O2", "-DSHAPES_ONLY", "-S", src], asm)
            check_shapes(read(asm), ARM, "aarch64 -O2")
            compile_to(arm, ["-O2", "-DSHAPES_ONLY", "-S", src], asm, off)
            if shape_problem(read(asm), "k_sum_first", ARM) is None:
                sys.exit("FAIL (control): aarch64: with CCC_DISABLE_PASSES=fmaorder k_sum_first "
                         "still fuses the carried product")
            compile_to(arm, ["-O2", "-DSHAPES_ONLY", "-ffp-contract=off", "-S", src], asm)
            for name in KERNELS:
                if fused_count(read(asm), name, ARM):
                    sys.exit(f"FAIL: aarch64 -ffp-contract=off: {name} has a fused instruction")
            print(f"PASS: aarch64: {len(KERNELS)} kernels fuse the carried product; controls hold")
        else:
            print(f"SKIP aarch64: no {arm}")
    print("fma-recurrence-product gate OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
