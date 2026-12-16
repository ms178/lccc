#!/usr/bin/env python3
"""Gate the i686 XMM vector register pool.

`%xmm3..%xmm7` are homes for 128-bit vector values on i686 -m32
(`RegAllocConfig::xmm_vector_only`; `%xmm0`/`%xmm1` are the staging pair and
`%xmm2` is scratch for the i32-multiply reconstruction). Homing is not a
local change: it makes the SSE emitters the only writers of a value, and it
turns Copy into and out of a home into real code. Three defects got past a
small hand-written probe and only showed up in the corpus differential, so
this gate checks all three layers:

  1. STRUCTURAL -- the pool is actually used and the spill round-trips are
     actually gone. In `dot_i32`'s vector loop the accumulator and both
     loaded operands must live in XMM homes, and the loop must contain no
     16-byte `movups` to or from the stack. (Before the pool the same loop
     had 8 such round-trips; the register names themselves are not pinned,
     so the check follows any future pool change.)

  2. BEHAVIOURAL -- each kernel agrees with its own scalar reference for
     every trip count swept, including the trip counts that run the vector
     body zero times and the ones that end exactly on a vector boundary.
     `failures=0` is the program saying so about itself.

  3. DIFFERENTIAL -- GCC 16.2 builds the same source and the printed
     checksum must be identical. The checksum folds every output byte of
     every kernel, so it compares the vector paths against another compiler
     rather than against a number written here.

The wrong answers these catch, all observed on this target: `fold_lower`
computing `c + 0x20 + 0xa0` because the intermediate `paddb` was emitted
into the register the live source occupied; `w_union` computing
`mask1 | mask1` because the destination home held the second operand and the
first was loaded into it first; `dot_i32` summing an uninitialized register
because a Copy into a home emitted nothing, and nondeterministically because
a Copy out of a home emitted nothing either.
"""
import argparse
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "i686_xmm_pool.c")
TMP = os.environ.get("TMPDIR", "/tmp") + "/xmm-pool-gate"

GCC = shutil.which("gcc-16") or "/home/user/.cache/lccc-toolchains/gcc-16.2/gcc-16/bin/gcc-16"
FLAGS = ["-m32", "-O2", "-fno-pie", "-w"]


def lccc_bin(explicit=None):
    if explicit:
        if not os.path.exists(explicit):
            sys.exit(f"FAIL: --lccc {explicit} does not exist")
        return os.path.abspath(explicit)
    for cand in ("target/fastbuild/lccc", "target/release/lccc", "target/debug/lccc"):
        p = os.path.join(os.path.dirname(HERE), "..", cand)
        if os.path.exists(p):
            return os.path.abspath(p)
    sys.exit("FAIL: no built lccc binary (looked for target/{fastbuild,release,debug}/lccc)")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, timeout=300, **kw)


def function_body(asm_text, name):
    """The instruction lines of one function, up to its `.size` directive."""
    start = asm_text.find("\n" + name + ":\n")
    if start < 0:
        return ""
    end = asm_text.find(".size " + name, start)
    return asm_text[start : end if end > 0 else len(asm_text)]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", default=None, help="path to the lccc binary")
    args = ap.parse_args()
    os.makedirs(TMP, exist_ok=True)
    lccc = lccc_bin(args.lccc)
    failures = []

    asm = os.path.join(TMP, "asm.s")
    r = run([lccc, *FLAGS, "-S", "-o", asm, SRC])
    if r.returncode != 0:
        sys.exit(f"FAIL: assembly failed: {r.stderr.strip()[:400]}")
    text = open(asm, encoding="utf-8", errors="replace").read()

    # 1. STRUCTURAL: the pool is live and the spill round-trips are gone.
    body = function_body(text, "dot_i32")
    if not body:
        failures.append("dot_i32 not found in the emitted assembly")
    else:
        xmm_regs = set(re.findall(r"%(xmm\d+)\b", body))
        homes = sorted(xmm_regs - {"xmm0", "xmm1", "xmm2"})
        if not homes:
            failures.append(
                "dot_i32 uses no XMM home (only %xmm0/%xmm1/%xmm2 were named): "
                "the vector register pool did not home the accumulator"
            )
        # A spill round-trip is a 16-byte move to/from an %esp slot.
        spills = re.findall(r"^\s+movups\b[^\n]*%esp", body, re.M)
        if spills:
            failures.append(
                f"dot_i32 has {len(spills)} movups spill round-trip(s); the "
                f"vector loop should be register-resident: {spills[:3]}"
            )
        if not re.search(r"^\s+paddd\b", body, re.M):
            failures.append("dot_i32 lost its packed reduction (no paddd)")

    # 2. BEHAVIOURAL + 3. DIFFERENTIAL.
    exe = os.path.join(TMP, "exe")
    r = run([lccc, *FLAGS, "-o", exe, SRC])
    if r.returncode != 0:
        failures.append(f"lccc build failed: {r.stderr.strip()[:400]}")
    else:
        r = run([exe])
        out = r.stdout.strip()
        if r.returncode != 0:
            failures.append(f"lccc program failed (rc={r.returncode}): {out[:400]}")
        m = re.search(r"failures=(\d+)", out)
        if not m:
            failures.append(f"unparseable output: {out[:200]}")
        elif m.group(1) != "0":
            failures.append(f"lccc disagrees with its scalar reference: {out[:400]}")
        if os.path.exists(GCC):
            gexe = os.path.join(TMP, "gcc-exe")
            r = run([GCC, *FLAGS, "-o", gexe, SRC])
            if r.returncode != 0:
                failures.append(f"gcc build failed: {r.stderr.strip()[:400]}")
            else:
                gout = run([gexe]).stdout.strip()
                if gout != out:
                    failures.append(
                        f"GCC differential mismatch\n    lccc: {out}\n    gcc : {gout}"
                    )
        else:
            print(f"NOTE: {GCC} not found; skipping the cross-compiler differential")

    if failures:
        print("FAIL: i686 XMM vector pool")
        for f in failures:
            print("  - " + f)
        sys.exit(1)
    print("OK: i686 XMM homes used, 0 spill round-trips, scalar reference and GCC agree;")
    print(f"    {out}")


if __name__ == "__main__":
    main()
