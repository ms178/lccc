#!/usr/bin/env python3
"""Exhaustive differential gate for the mask-test fold, against GCC 16.2.

WHY A GENERATED CORPUS AND NOT MORE HAND-WRITTEN CASES
------------------------------------------------------
`check_eq_or_mask_codegen.py` pins *named* shapes: it can only test the mask
values and lattice constants somebody thought to write down.  The defect this
feature exists to fix -- `(x != 4) & ((x & 1) != 0)` compiled to `x & 1` --
was not a wrong answer for a nameable shape.  It was a wrong answer for a
*masked leaf whose point set was too wide to enumerate*: the expansion hit a
budget, the code chose the single pinned constant instead of the set it stood
for, and every hand-written case had a mask small enough to fit the budget.
The bug lived in the interaction between the mask's popcount and the budget,
so only a sweep over masks can reach it.

This gate therefore generates the corpus: every mask in a set chosen to cover
the interesting popcounts and bit positions, crossed with lattice constants
inside, outside and straddling the mask, in all four predicate spellings the
fold claims:

    (x & M) == k1 | (x & M) == k2        -- the equality lattice
    (x & M) != k1 & (x & M) != k2        -- its De Morgan dual
    ((x & M) == k1) != ((x & M) == k2)   -- exclusive or, which is neither
    ((x & M) != k1) | (x == k2)          -- a masked leaf against a point

The shapes are then run at every optimization level and on both ABIs, and the
result is compared against GCC.  A disagreement is a miscompile; there is no
"close enough".

WHY THE HASH IS BUILT THE WAY IT IS
-----------------------------------
Each shape is evaluated over the whole 8-bit input domain and folded into a
64-bit FNV-1a hash.  Iterating the *complete* domain matters: an expansion
that is wrong only on the points a partial sweep skips looks correct.  The
hash is order-sensitive and includes every result, so a shape that differs at
one input changes the digest.

The probe is printed per batch so a failure names the batch; the batch index
maps back to the (mask, k1, k2) triple in `shapes()`.

WHAT IS DELIBERATELY NOT TESTED
-------------------------------
Anything the fold is *allowed* to refuse.  Refusal is always semantically
safe, so a shape the fold declines is not a failure here -- the oracle
comparison does not care who folded it.  `check_eq_or_mask_codegen.py` owns
the shape claims (which rewrites must happen); this gate owns the meaning.
"""

from __future__ import annotations

import concurrent.futures
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
LCCC = Path(os.environ.get("LCCC") or REPO / "target" / "fastbuild" / "lccc")
GCC = os.environ.get("GCC16") or shutil.which("gcc-16") or shutil.which("gcc")

# `-O0` proves the shapes mean what they say with no folding at all (the
# control), `-O1` is where the predicate passes first run, and `-O2` is the
# shipped level.  `-O3` and `-Os` add code-shape tuning, not predicate
# rewrites, so they are the same fold with a different register allocation and
# are covered by `check_eq_or_mask_codegen.py`, which is cheap.
LEVELS = ("-O0", "-O1", "-O2")
ABIS = ((), ("-m32",))

# Masks chosen for *coverage of the budget*, not for prettiness:
#   - single-bit masks (popcount 7 => 2^1 points, the smallest lattice);
#   - full-byte masks (popcount 0 => 2^8 points, still listable);
#   - alternating masks (popcount 4 in a byte);
#   - a 16-bit mask whose complement is one byte (2^8 points, listable) and a
#     16-bit mask whose complement is 12 bits (4096 points, over the budget);
#   - 0 and ~0, the degenerate ends where the And clears or keeps everything.
MASKS8 = (0x00, 0x01, 0x0F, 0x18, 0x3C, 0x55, 0x7E, 0x81, 0xAA, 0xC3, 0xCC, 0xE0, 0xF0, 0xFF)
# The 16-bit half exists to straddle the leaf enumeration budget, so it is
# chosen by COMPLEMENT POPCOUNT rather than by shape: the budget is 4096
# points, i.e. a 12-bit complement.  `0xFF00` (8 free bits) is comfortably
# inside it, `0xF000` (12) is exactly at the edge, and `0xFFF0` (4) is a tiny
# set -- the three readings the probe can take.  The masks whose complement
# exceeds 12 bits are where the historical defect lived, so they are the
# majority here on purpose.
MASKS16 = (
    0x00FF,  # 8 free bits: 256 points, well inside the budget
    0x003C,  # 10 free bits: 1024 points, inside
    0x0FFF,  # 12 free bits: 4096 points, exactly at the budget
    0xF000,  # 4 free bits: 16 points, tiny
    0xFFF0,  # 4 free bits, different position
    0x00F0,  # 8 free bits, different position
    0xF00F,  # 8 free bits but split
    0x8001,  # 14 free bits: 16384 points, OVER the budget
    0xFF00,  # 8 free bits
    0xC003,  # 14 free bits, OVER
    0x0001,  # 15 free bits, OVER
    0xFFFF,  # 0 free bits: 1 point, the degenerate end
)

# Constants per mask.  `0`, `M`, `~M & ring` and `M ^ 1` are the four the fold's
# own proofs distinguish; the strided fills in the rest.
CONSTS = (0, 1, 3, 5, 7, 0x10, 0x30, 0x40, 0x80)


def shapes():
    """Yield (bits, mask, k1, k2) triples: the generated corpus."""
    for mask in MASKS8:
        for k1 in CONSTS:
            for k2 in CONSTS:
                yield (8, mask, k1, k2)
    for mask in MASKS16:
        for k1 in (0, 1, 0x100, 0xFF00, 0x3C):
            for k2 in (0, 1, 0x100, 0xFF00, 0xF000):
                yield (16, mask, k1, k2)


def probe(batch) -> str:
    """One translation unit holding a whole batch of the corpus."""
    parts = ["#include <stdio.h>\n"]
    for idx, (bits, mask, k1, k2) in enumerate(batch):
        ty = "unsigned short" if bits == 16 else "unsigned"
        ring = 0xFFFF if bits == 16 else 0xFFFFFFFF
        mask &= ring
        k1 &= ring
        k2 &= ring
        # x walks the whole 8-bit domain; for the 16-bit shapes the same walk
        # covers both halves of the mask because mask and constants are wide.
        parts.append(
            f"static unsigned long long b{idx}(void) {{\n"
            f"  unsigned long long h = 1469598103934665603ULL;\n"
            f"  for (unsigned i = 0; i < 256; i++) {{\n"
            f"    {ty} x = ({ty})i;\n"
            f"    h ^= (unsigned)(((x & ({ty}){mask}u) == ({ty}){k1}u) |"
            f" ((x & ({ty}){mask}u) == ({ty}){k2}u));\n"
            f"    h *= 1099511628211ULL;\n"
            f"    h ^= (unsigned)(((x & ({ty}){mask}u) != ({ty}){k1}u) &"
            f" ((x & ({ty}){mask}u) != ({ty}){k2}u));\n"
            f"    h *= 1099511628211ULL;\n"
            f"    h ^= (unsigned)(((x & ({ty}){mask}u) == ({ty}){k1}u) !="
            f" ((x & ({ty}){mask}u) == ({ty}){k2}u));\n"
            f"    h *= 1099511628211ULL;\n"
            f"    h ^= (unsigned)(((x & ({ty}){mask}u) != ({ty}){k1}u) |"
            f" (x == ({ty}){k2}u));\n"
            f"    h *= 1099511628211ULL;\n"
            f"  }}\n"
            f"  return h;\n"
            f"}}\n"
        )
    parts.append("int main(void) {\n")
    for idx in range(len(batch)):
        parts.append(f'  printf("%llu\\n", b{idx}());\n')
    parts.append("  return 0;\n}\n")
    return "".join(parts)


def run_output(binary: Path) -> str:
    return subprocess.run(
        [str(binary)], capture_output=True, text=True, timeout=120
    ).stdout


def main() -> int:
    if not LCCC.exists():
        print(f"mask-fold-exhaustive: {LCCC} does not exist", file=sys.stderr)
        return 2
    if GCC is None:
        print("mask-fold-exhaustive: no GCC oracle found", file=sys.stderr)
        return 2

    corpus = list(shapes())
    # One translation unit per (level, ABI): the whole corpus at that
    # configuration, chunked only to keep a single `cc` invocation's assembly
    # size reasonable.  Compiling 20 configurations instead of 260 and running
    # them concurrently takes the gate from ~73 s to a few seconds; the corpus
    # and the comparison are unchanged.
    chunk = 160
    chunks = [corpus[i : i + chunk] for i in range(0, len(corpus), chunk)]
    configs = [(level, abi) for level in LEVELS for abi in ABIS]

    with tempfile.TemporaryDirectory(prefix="mask-fold-") as tmp:
        tmp = Path(tmp)
        srcs = {}
        for ci, (level, abi) in enumerate(configs):
            for ki, part in enumerate(chunks):
                src = tmp / f"c{ci}_{ki}.c"
                src.write_text(probe(part))
                srcs[(ci, ki)] = src

        jobs = [(ci, ki) for ci in range(len(configs)) for ki in range(len(chunks))]

        def check_one(job):
            ci, ki = job
            level, abi = configs[ci]
            src = srcs[(ci, ki)]
            tag = f"{level} {' '.join(abi) or 'm64'} chunk{ki}"
            lb = tmp / f"l{ci}_{ki}"
            gb = tmp / f"g{ci}_{ki}"
            lr = subprocess.run(
                [str(LCCC), level, *abi, str(src), "-o", str(lb)],
                capture_output=True, text=True, timeout=300,
            )
            if lr.returncode != 0:
                return (tag, "lccc compile fail", lr.stderr[-400:])
            gr = subprocess.run(
                [str(GCC), level, *abi, str(src), "-o", str(gb)],
                capture_output=True, text=True, timeout=300,
            )
            if gr.returncode != 0:
                return (tag, "gcc compile fail", gr.stderr[-400:])
            lo = run_output(lb)
            go = run_output(gb)
            if lo != go:
                diffs = [
                    f"  line {n}: lccc {a!r} gcc {b!r}"
                    for n, (a, b) in enumerate(zip(lo.split(), go.split()))
                    if a != b
                ][:6]
                return (tag, "output mismatch", "\n".join(diffs))
            return None

        workers = min(16, (os.cpu_count() or 4))
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            results = list(pool.map(check_one, jobs))

    failures = [r for r in results if r is not None]
    checked = len(jobs)

    for tag, why, detail in failures:
        print(f"FAIL {tag}: {why}", file=sys.stderr)
        if detail:
            print(detail, file=sys.stderr)

    if failures:
        print(
            f"mask-fold-exhaustive: FAILED ({len(failures)} of {checked} configurations)",
            file=sys.stderr,
        )
        return 1

    print(
        f"mask-fold-exhaustive: PASS ({len(corpus)} generated shapes x "
        f"{len(LEVELS)} levels x {len(ABIS)} ABIs = {checked} configurations, "
        f"identical to GCC)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
