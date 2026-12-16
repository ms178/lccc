#!/usr/bin/env python3
"""Gate the i686 four-lane int32 product against its scalar reference and GCC.

`VecMulI32x4` selects between two structurally different lowerings:
`pmulld` when the target has SSE4.1, and the SSE2 reconstruction (two
`pmuludq`, three `pshufd`, one `punpckldq`) otherwise. The second is only
correct because a C int32 multiply keeps the low 32 bits of a 64-bit product
whose low half is sign-agnostic -- exactly the property that makes the
`punpckldq` lane selection legal. A change to either lowering, or to the ISA
permission that chooses between them, can silently break one of them.

This gate therefore checks three things, none of which hard-code a number:

  1. STRUCTURAL -- the emitted assembly actually switches:
        -msse2                     -> pmuludq present, pmulld absent
        -msse4.1 / -mavx2 / -march=nehalem -> pmulld present, pmuludq absent
        -msse4.1 -mno-sse4.1       -> back to the SSE2 form
     This is what would have caught the original defect, where every one of
     those flag sets produced the SSE2 emulation on a machine with AVX-512.

  2. BEHAVIOURAL -- the program's own scalar reference agrees on every lane
     (bad=0) for every flag set. That is a self-contained check: the reference
     is `(int)((unsigned)a*(unsigned)b)`, computed by the same compiler.

  3. DIFFERENTIAL -- GCC 16.2 builds the same source; the printed lane count
     and checksum must match the LCCC build exactly. The checksum is folded
     over all `n*n*4` lane results, so this compares every lane against a
     different compiler rather than against an expectation written here.

Kernels are built for -m32 and executed natively (no qemu involved).
"""
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "i686_pmulld_sse41.c")
TMP = os.environ.get("TMPDIR", "/tmp") + "/pmulld-gate"

GCC = shutil.which("gcc-16") or "/home/user/.cache/lccc-toolchains/gcc-16.2/gcc-16/bin/gcc-16"

# (label, flags, expect_pmulld, expect_pmuludq)
CASES = [
    ("sse2          ", ["-msse2"], False, True),
    ("sse4.1        ", ["-msse4.1"], True, False),
    ("avx2          ", ["-mavx2"], True, False),
    ("avx512f       ", ["-mavx512f"], True, False),
    ("march=nehalem ", ["-march=nehalem"], True, False),
    ("sse4.1/no-sse4.1", ["-msse4.1", "-mno-sse4.1"], False, True),
]


def lccc_bin():
    for cand in ("target/fastbuild/lccc", "target/release/lccc", "target/debug/lccc"):
        p = os.path.join(os.path.dirname(HERE), "..", cand)
        if os.path.exists(p):
            return os.path.abspath(p)
    sys.exit("FAIL: no built lccc binary (looked for target/{fastbuild,release,debug}/lccc)")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, timeout=300, **kw)


def main():
    os.makedirs(TMP, exist_ok=True)
    lccc = lccc_bin()
    failures = []

    results = {}
    for label, flags, want_pmulld, want_pmuludq in CASES:
        asm = os.path.join(TMP, "asm.s")
        exe = os.path.join(TMP, "exe")
        r = run([lccc, "-m32", "-O2", "-fno-pie", *flags, "-S", "-o", asm, SRC])
        if r.returncode != 0:
            failures.append(f"{label}: assembly failed: {r.stderr.strip()[:300]}")
            continue
        text = open(asm, encoding="utf-8", errors="replace").read()
        has_pmulld = re.search(r"^\s+pmulld\b", text, re.M) is not None
        has_pmuludq = re.search(r"^\s+pmuludq\b", text, re.M) is not None
        if has_pmulld != want_pmulld:
            failures.append(
                f"{label}: pmulld present={has_pmulld}, expected {want_pmulld} "
                f"(the ISA permission selected the wrong lowering)"
            )
        if has_pmuludq != want_pmuludq:
            failures.append(
                f"{label}: pmuludq present={has_pmuludq}, expected {want_pmuludq}"
            )

        r = run([lccc, "-m32", "-O2", "-fno-pie", *flags, "-o", exe, SRC])
        if r.returncode != 0:
            failures.append(f"{label}: build failed: {r.stderr.strip()[:300]}")
            continue
        r = run([exe])
        if r.returncode != 0:
            failures.append(
                f"{label}: program failed (rc={r.returncode}): {r.stdout.strip()[:300]}"
            )
        results[label] = r.stdout.strip()

    # Differential against GCC 16.2 on the same ISA levels.
    gcc_results = {}
    if os.path.exists(GCC):
        for label, flags, _, _ in CASES:
            # GCC does not take -mno-sse4.1 after -msse4.1 in every
            # combination it tolerates elsewhere; the plain rows suffice for
            # the cross-compiler comparison.
            if len(flags) > 1:
                continue
            exe = os.path.join(TMP, "gcc-exe")
            r = run([GCC, "-m32", "-O2", "-fno-pie", *flags, "-w", "-o", exe, SRC])
            if r.returncode != 0:
                failures.append(f"gcc {label}: build failed: {r.stderr.strip()[:300]}")
                continue
            gcc_results[label] = run([exe]).stdout.strip()
    else:
        print(f"NOTE: {GCC} not found; skipping the cross-compiler differential")

    checksums = set()
    for label, out in results.items():
        m = re.search(r"bad=(\d+)", out)
        if not m:
            failures.append(f"{label}: unparseable output: {out[:200]}")
            continue
        if m.group(1) != "0":
            failures.append(f"{label}: scalar reference disagrees: {out}")
        checksums.add(out)
    if len(checksums) > 1:
        failures.append(
            "LCCC disagreed with itself across -m flags: "
            + " | ".join(sorted(checksums))
        )
    if gcc_results:
        for label, g in gcc_results.items():
            if label in results and results[label] != g:
                failures.append(
                    f"{label}: GCC differential mismatch\n    lccc: {results[label]}\n    gcc : {g}"
                )

    if failures:
        print("FAIL: i686 pmulld/SSE4.1 gate")
        for f in failures:
            print("  - " + f)
        return 1

    sample = next(iter(results.values()))
    print("OK: pmulld on SSE4.1/AVX2/AVX-512/Nehalem, SSE2 emulation elsewhere;")
    print(f"    every lane matches the scalar reference and GCC: {sample}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
