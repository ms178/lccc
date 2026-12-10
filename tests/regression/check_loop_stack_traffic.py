#!/usr/bin/env python3
"""Loop stack-traffic gate: no memory/stack round-trips in hot loop bodies.

User mandate: "drive down loop address traffic, no memory or stack roundtrips
on all legal shapes and forms."  This gate compiles a matrix of legal loop
shapes -- aggregate-copy loops at every stride class (1/2/4/8/16/20/32/48/
64/208/512 bytes), explicit `memcpy` loops, field-wise loops, and the same
loops inside callers that make real calls -- and asserts that the hot loop
body of each carries NO `%rsp`/`%rbp` memory operand: every pointer, index
and accumulator stays in a register for the whole loop (GCC's fixed-base
shape).

Each fixture also carries a correctness check (the loop is run over distinct
data and the copy is verified) so a stationary-pointer regression fails the
gate even if the traffic assertion is somehow evaded.

Usage:
    python3 tests/regression/check_loop_stack_traffic.py [--lccc PATH] [-v]
"""

import argparse
import os
import re
import subprocess
import sys
import tempfile

REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DEFAULT_LCCC = os.path.join(REPO, "target", "fastbuild", "lccc")

# (name, struct_byte_size) -- one struct of this size copied per iteration.
STRIDES = [1, 2, 4, 8, 16, 20, 32, 48, 64, 208, 512]

BODY_TPL = """
#include <string.h>
typedef struct {{ unsigned char b[{size}]; }} S;
S gs[4], gd[4];
__attribute__((noinline)) void copy_loop(S *d, const S *s, int n) {{
    for (int i = 0; i < n; i++)
        d[i] = s[i];
}}
__attribute__((noinline)) void copy_loop_memcpy(S *d, const S *s, int n) {{
    for (int i = 0; i < n; i++)
        memcpy(&d[i], &s[i], sizeof(S));
}}
{extra}
int main(void) {{
    for (int i = 0; i < 4; i++) memset(gs[i].b, i + 1, sizeof gs[i].b);
    memset(gd, 0, sizeof gd);
    copy_loop(gd, gs, 4);
    for (int i = 0; i < 4; i++)
        for (int k = 0; k < {size}; k++)
            if (gd[i].b[k] != (unsigned char)(i + 1)) return 1;
    memset(gd, 0, sizeof gd);
    copy_loop_memcpy(gd, gs, 4);
    for (int i = 0; i < 4; i++)
        for (int k = 0; k < {size}; k++)
            if (gd[i].b[k] != (unsigned char)(i + 1)) return 2;
{extra_check}    return 0;
}}
"""

# A caller that makes a REAL call between runs: the copy loop's pointers are
# then call-context values and must still stay in registers (callee-saved).
EXTRA_CALLER = """
extern double sin(double);
volatile double sink;
__attribute__((noinline)) void copy_loop_callctx(S *d, const S *s, int n) {
    sink += sin(1.0);
    for (int i = 0; i < n; i++)
        d[i] = s[i];
}
"""
EXTRA_CALLER_CHECK = """    memset(gd, 0, sizeof gd);
    copy_loop_callctx(gd, gs, 4);
    for (int i = 0; i < 4; i++)
        for (int k = 0; k < {size}; k++)
            if (gd[i].b[k] != (unsigned char)(i + 1)) return 3;
"""

# Field-wise loop over a fixed-stride struct (index * sizeof == non-SIB stride
# classes exercised through arithmetic rather than pointer bumping).
FIELDS_TPL = """
#include <string.h>
typedef struct { double x, y, z; int id; char name[20]; } P;   /* 48 B */
typedef struct { P ps[4]; int n; double mass; } G;             /* 208 B */
G fg[4], fd[4];
__attribute__((noinline)) void field_loop(G *d, const G *s, int n) {
    for (int i = 0; i < n; i++) {
        for (int j = 0; j < 4; j++) {
            d[i].ps[j].x = s[i].ps[j].x;
            d[i].ps[j].y = s[i].ps[j].y;
            d[i].ps[j].z = s[i].ps[j].z;
            d[i].ps[j].id = s[i].ps[j].id;
        }
        d[i].n = s[i].n;
        d[i].mass = s[i].mass;
    }
}
int main(void) {
    for (int i = 0; i < 4; i++) { fg[i].ps[2].x = i * 1.5; fg[i].n = i * 7 + 1; fg[i].mass = i * 0.25; }
    memset(fd, 0, sizeof fd);
    field_loop(fd, fg, 4);
    for (int i = 0; i < 4; i++)
        if (fd[i].ps[2].x != i * 1.5 || fd[i].n != i * 7 + 1 || fd[i].mass != i * 0.25) return 1;
    return 0;
}
"""

MEM_OPERAND = re.compile(r"\(%r(?:sp|bp)\)|,\s*%r(?:sp|bp)\b")
BACKWARD_JUMP = re.compile(r"\tj[a-z]+\s+([0-9a-f]+) <([^>]+)>")


def loop_body_lines(asm: str, func: str):
    """Return instruction text of the hot loop of `func` (backward-jump
    target .. backward jump), or None when the function has no loop."""
    lines = asm.splitlines()
    in_func = False
    start = end = None
    base = None
    for ln in lines:
        m = re.match(r"[0-9a-f]+ <%s>:" % re.escape(func), ln)
        if m:
            in_func = True
            continue
        if in_func and re.match(r"[0-9a-f]+ <", ln):
            break
        if in_func:
            m = re.match(r"\s*([0-9a-f]+):", ln)
            if not m:
                continue
            addr = m.group(1)
            try:
                cur = int(addr, 16)
            except ValueError:
                continue
            if base is None:
                base = cur
            j = BACKWARD_JUMP.search(ln)
            if j:
                try:
                    target = int(j.group(1), 16)
                except ValueError:
                    continue
                if target >= base and target < cur:
                    end = cur
                    start = target
    if start is None:
        return None
    body = []
    for ln in lines:
        m = re.match(r"\s*([0-9a-f]+):", ln)
        if not m:
            continue
        a = int(m.group(1), 16)
        if start <= a <= end:
            body.append(ln)
    return body


def run(cmd):
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.returncode, p.stdout + p.stderr


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", default=DEFAULT_LCCC)
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args()
    lccc = os.path.abspath(args.lccc)
    if not os.path.exists(lccc):
        print(f"SKIP: {lccc} not built", file=sys.stderr)
        return 0

    variants = [["-O2"], ["-O2", "-march=native"]]
    failures = []
    checks = 0
    with tempfile.TemporaryDirectory(prefix="loopstack-") as td:
        cases = []
        for size in STRIDES:
            extra = EXTRA_CALLER if size in (32, 208, 512) else ""
            echeck = (
                EXTRA_CALLER_CHECK.format(size=size) if extra else ""
            )
            cases.append(
                (
                    f"stride{size}",
                    BODY_TPL.format(size=size, extra=extra, extra_check=echeck),
                    ["copy_loop", "copy_loop_memcpy"]
                    + (["copy_loop_callctx"] if extra else []),
                )
            )
        cases.append(("fieldwise208", FIELDS_TPL, ["field_loop"]))

        for name, src, funcs in cases:
            cpath = os.path.join(td, f"{name}.c")
            with open(cpath, "w") as f:
                f.write(src)
            for var in variants:
                exe = os.path.join(td, f"{name}.bin")
                rc, out = run([lccc, *var, cpath, "-o", exe, "-lm"])
                if rc != 0:
                    failures.append(f"{name} {' '.join(var)}: compile/run failed: {out[:400]}")
                    continue
                rc, out = run([exe])
                if rc != 0:
                    failures.append(f"{name} {' '.join(var)}: semantics rc={rc}")
                    continue
                rc, asm = run(["objdump", "-d", exe])
                if rc != 0:
                    failures.append(f"{name} {' '.join(var)}: objdump failed")
                    continue
                for func in funcs:
                    body = loop_body_lines(asm, func)
                    checks += 1
                    if body is None:
                        failures.append(
                            f"{name} {' '.join(var)} {func}: no loop found (unrolled entirely?)"
                        )
                        continue
                    bad = [ln for ln in body if MEM_OPERAND.search(ln)]
                    if bad:
                        failures.append(
                            f"{name} {' '.join(var)} {func}: stack traffic in loop:\n"
                            + "\n".join(bad[:8])
                        )
                    elif args.verbose:
                        print(f"ok  {name} {' '.join(var)} {func} ({len(body)} insns)")

    if failures:
        print(f"LOOP STACK-TRAFFIC GATE: FAIL ({len(failures)} of {checks} checks)")
        for f in failures:
            print("  " + f)
        return 1
    print(f"loop stack-traffic gate: PASS={checks} FAIL=0")
    return 0


if __name__ == "__main__":
    sys.exit(main())
