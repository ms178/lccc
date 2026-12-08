#!/usr/bin/env python3
"""Pin the equality-disjunction lattice fold: the code it emits and its meaning.

A disjunction of equality tests over one operand collapses to a single
bit-level test when the tested constants are exactly the subsets of some
bit-mask `M`, possibly shifted by a base:

    (x == 0) | (x == 4) | (x == 8) | (x == 12)   ->   (x & ~12) == 0
    (x == 1) | (x == 3)                          ->   (x & ~2) == 1
    (x == 3) | (x == 5)                          ->   (x - 3) & ~2 == 0

The rewrite is a *bitwise* test, so it does not depend on how the operand's
bits are signed: a signed `int` folds exactly like an `unsigned` one. GCC 16.2
and Clang 23.1.7 emit the same `and`/`test` for both, and they use the very
same two spellings this fold does:

* the base's bits lie OUTSIDE the mask, so the set is `base | subsets(M)`
  and the test is `(x & ~M) == base` -- one AND, one comparison, no
  subtraction, and therefore no overflow (GCC: `andl $-3; cmpl $1; sete`);
* otherwise the set is `base + subsets(M)` and the test is
  `(x - base) & ~M == 0` -- one subtraction more, and unsigned-only, because
  `x - base` wraps for `x < base` (GCC: `subl $3; andl $-3; sete`).

The De Morgan dual `(x != c0) & (x != c1) & ...` folds to `(x & ~M) != 0`.

A leaf that is itself a masked test -- `(x & C) == K` -- is read back as
the set of points it stands for, `{K | s : s is a subset of ~C}`, so a
greedy inner fold cannot hide a larger lattice behind it.  A leaf whose
pinned bits fall OUTSIDE the kept mask is IMPOSSIBLE: it stands for the
empty set, and it must not be read as the point `{K}`.

Five things are pinned here:

1. **The meaning.** LCCC's result must agree with the oracle compilers over
   a domain that covers every arm of every shape, signed and unsigned, at
   the narrow and the wide width, for both polarities and for both
   spellings. A disagreement is a miscompile, whatever the speed.
2. **The shape.** The folded function must not be a chain of comparisons
   and ORs: the mask test is one AND and one comparison, and the
   subtracting form adds one subtraction.
3. **The refusal.** The shifted form needs `x - base`, which overflows for
   `x < base` on a signed operand, so a signed carrier must be left alone.
   A masked leaf whose set is too wide to enumerate stays a predicate over
   the masked value, and the fold must refuse to mix that reading with the
   point leaves that test the operand itself.
4. **The oracle parity.** LCCC must not spend more instructions on the
   folded function than GCC 16.2 does.
5. **The known gaps.** Two shapes are behind the oracle today.  They are
   pinned with BOUNDS, so a regression fails the gate while closing the
   gap does not: the always-TRUE `!=` form is not dropped by the
   known-bits simplification, and the dual of an unreadable masked leaf
   has no fold at all.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
LCCC = Path(os.environ.get("LCCC", REPO / "target/fastbuild/lccc"))
GCC = os.environ.get("GCC16") or shutil.which("gcc-16") or shutil.which("gcc")
CLANG = os.environ.get("CLANG") or shutil.which("clang-23") or shutil.which("clang")

# The probe. Every shape the fold claims is exercised, at both widths and
# both polarities, over a window around zero and over the extremes of the
# 32-bit domains, where a mask test and a range test disagree if either of
# them is wrong. The result is folded into one hash so the comparison is a
# single line of output.
PROBE = r"""
#include <stdio.h>

/* `noinline` keeps every shape in the assembly: without it the functions
 * are inlined into `main` and their bodies are gone, which would leave the
 * shape checks with nothing to look at. */
#define NOINLINE __attribute__((noinline))

static NOINLINE int lattice_signed(int x) { return (x == 0) | (x == 4) | (x == 8) | (x == 12); }
static NOINLINE int lattice_unsigned(unsigned x) { return (x == 0) | (x == 4) | (x == 8) | (x == 12); }
static NOINLINE int dual_signed(int x) { return (x != 0) & (x != 4) & (x != 8) & (x != 12); }
static NOINLINE int dual_unsigned(unsigned x) { return (x != 0) & (x != 4) & (x != 8) & (x != 12); }
static NOINLINE int disjoint_unsigned(unsigned x) { return (x == 1u) | (x == 3u); }
static NOINLINE int overlap_unsigned(unsigned x) { return (x == 3u) | (x == 5u); }
static NOINLINE int shifted_unsigned(unsigned x) { return (x == 5u) | (x == 6u) | (x == 9u) | (x == 10u); }
static NOINLINE int shifted_signed(int x) { return (x == 5) | (x == 6) | (x == 9) | (x == 10); }
static NOINLINE int narrow_signed(signed char x) { return (x == 0) | (x == 4) | (x == 8) | (x == 12); }
static NOINLINE int narrow_unsigned(unsigned char x) { return (x == 0) | (x == 4) | (x == 8) | (x == 12); }

/* A leaf that is itself a masked test.
 *
 * `masked_leaf_satisfiable`: the masked leaf is satisfiable, but the set it
 * stands for is {x : x & 0xF0 == 0x30} -- 2^24 points, far too many to
 * enumerate.  The fold therefore keeps it as the predicate it is, a test of
 * the masked value, while the three point leaves test `x` itself.  The two
 * readings must not be mixed, so the fold has to DECLINE.  This is the
 * refusal control: the answer is still right, but it costs two comparisons
 * and the oracle costs two as well.
 *
 * `masked_leaf_impossible`: the masked leaf is IMPOSSIBLE -- `x & 0xF0` has
 * no bit below bit 4, so it can never be 0x03 -- and the fold must not read
 * it as the point {3}.  LCCC's known-bits simplification drops the
 * always-FALSE `==` form, so what is left is the range test `x <= 2`. */
static NOINLINE int masked_leaf_satisfiable(unsigned x) { return (x == 0) | (x == 1) | (x == 2) | ((x & 0xF0) == 0x30); }
static NOINLINE int masked_leaf_impossible(unsigned x) { return (x == 0) | (x == 1) | (x == 2) | ((x & 0xF0) == 0x03); }
/* Two masked leaves over the SAME masked value.  The lattice therefore
 * lives in the masked domain: {0x30, 0x40} is {0x30} plus the subsets of
 * the mask 0x10, so the test is `((x & 0xF0) - 0x30) & ~0x10 == 0`. */
static NOINLINE int two_masked_leaves(unsigned x) { return ((x & 0xF0) == 0x30) | ((x & 0xF0) == 0x40); }
/* Two masked leaves whose lattice is disjoint from its base, so the test
 * needs no subtraction at all: {0x00, 0x04} is the complete subset lattice
 * of the mask 4, and the test is `(x & 0xF3) & ~4 == 0`.  The second leaf is
 * IMPOSSIBLE in the full domain -- 0xF3 keeps no bit below bit 4, so
 * `x & 0xF3` can never be 0x04 -- and the mask test ends up being
 * `x & 0xF3 == 0`, which is the same set the source denotes. */
static NOINLINE int masked_leaf_expands(unsigned x) { return ((x & 0xF3) == 0x00) | ((x & 0xF3) == 0x04); }
/* The expansion in its full form.  A 16-bit carrier with the keep-mask
 * 0xFF00 leaves eight free bits, so the leaf stands for 256 points --
 * few enough to enumerate, so the fold really does read it back as a set
 * rather than keeping it as a predicate over the masked value.  The two
 * leaves together are the 512 points {0..511}, which is the complete subset
 * lattice of the mask 0x1FF, so the whole disjunction is one mask test:
 * `(x & 0xFE00) == 0`.  The oracle keeps two comparisons here. */
static NOINLINE int masked_leaf_expands16(unsigned short x) { return ((x & 0xFF00u) == 0u) | ((x & 0xFF00u) == 0x100u); }
/* The De Morgan dual of a masked leaf.  The masked leaf is kept as a
 * predicate over the masked value, so the dual fold declines here too. */
static NOINLINE int dual_masked_leaf(unsigned x) { return (x != 0) & (x != 1) & (x != 2) & ((x & 0xF0) != 0x30); }
/* The dual of the impossible leaf: `x & 0xF0 != 0x03` is always TRUE, so the
 * conjunction is the plain "x is not one of the three points", which the
 * oracle emits as the single threshold test `x > 2`.  LCCC's known-bits
 * simplification DOES drop the always-TRUE masked leaf -- it is gone from
 * the body -- but it does not collapse the three consecutive `!=` point
 * comparisons into that one threshold, so two comparisons survive.  The
 * semantics are right.  See KNOWN_SHAPE_GAPS below. */
static NOINLINE int dual_masked_leaf_impossible(unsigned x) { return (x != 0) & (x != 1) & (x != 2) & ((x & 0xF0) != 0x03); }
/* The De Morgan dual of the expanding masked leaf: `(x & 0xFE00) != 0`. */
static NOINLINE int dual_masked_leaf_expands16(unsigned short x) { return ((x & 0xFF00u) != 0u) & ((x & 0xFF00u) != 0x100u); }

int main(void) {
    unsigned long long h = 1469598103934665603ULL;
    for (long long i = -300; i <= 300; i++) {
        h = (h ^ (unsigned char)lattice_signed((int)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)lattice_unsigned((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_signed((int)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_unsigned((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)disjoint_unsigned((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)overlap_unsigned((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)shifted_unsigned((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)shifted_signed((int)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)narrow_signed((signed char)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)narrow_unsigned((unsigned char)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_satisfiable((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_impossible((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)two_masked_leaves((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_expands((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_expands16((unsigned short)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf_impossible((unsigned)i)) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf_expands16((unsigned short)i)) * 1099511628211ULL;
    }
    unsigned extremes[] = {0u, 1u, 2u, 3u, 4u, 5u, 6u, 8u, 9u, 10u, 12u, 13u,
                           0x30u, 0x40u, 0xf0u, 0xfcu,
                           0x7fffffffu, 0x80000000u, 0xfffffffeu, 0xffffffffu};
    for (unsigned i = 0; i < sizeof extremes / sizeof extremes[0]; i++) {
        h = (h ^ (unsigned char)lattice_unsigned(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_unsigned(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)disjoint_unsigned(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)overlap_unsigned(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)shifted_unsigned(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)lattice_signed((int)extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_signed((int)extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)shifted_signed((int)extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_satisfiable(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_impossible(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)two_masked_leaves(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_expands(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)masked_leaf_expands16((unsigned short)extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf_impossible(extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf_expands16((unsigned short)extremes[i])) * 1099511628211ULL;
    }
    /* The 16-bit masked leaf stands for 256 points on each side of 0x100, so
     * the boundary points are where a wrong expansion would show. */
    unsigned short narrow_extremes[] = {0u, 1u, 255u, 256u, 257u, 511u, 512u,
                                         0x8000u, 0xff00u, 0xffffu};
    for (unsigned i = 0; i < sizeof narrow_extremes / sizeof narrow_extremes[0]; i++) {
        h = (h ^ (unsigned char)masked_leaf_expands16(narrow_extremes[i])) * 1099511628211ULL;
        h = (h ^ (unsigned char)dual_masked_leaf_expands16(narrow_extremes[i])) * 1099511628211ULL;
    }
    printf("%llu\n", h);
    return 0;
}
"""

# The functions whose shape is pinned, with the shape each must have: the
# number of comparisons (setcc) it may still contain, and whether it must
# contain a mask (an AND or a TEST).
FOLDED = {
    "lattice_signed": (1, True),
    "lattice_unsigned": (1, True),
    "dual_signed": (1, True),
    "dual_unsigned": (1, True),
    "narrow_signed": (1, True),
    "narrow_unsigned": (1, True),
    "disjoint_unsigned": (1, True),
    "overlap_unsigned": (1, True),
    "shifted_unsigned": (1, True),
}

# The masked-leaf shapes.  A leaf that is itself a masked test must be read
# back as the set of points it stands for; the fold's own shape is a mask
# test, so these are masks too.
MASKED_LEAF = {
    "masked_leaf_expands": (1, True),
    "two_masked_leaves": (1, True),
    "masked_leaf_expands16": (1, True),
    "dual_masked_leaf_expands16": (1, True),
}

# The masked-leaf functions whose shape LCCC must not make WORSE than the
# oracle's.  They are not in FOLDED because they are not plain equality
# disjunctions, but the oracle parity applies to them just the same.
AT_LEAST_AS_GOOD_AS_GCC = {
    "masked_leaf_satisfiable",
    "masked_leaf_impossible",
    "two_masked_leaves",
    "masked_leaf_expands",
    "masked_leaf_expands16",
    "dual_masked_leaf_expands16",
}

# The functions that must NOT fold, with the reason.
REFUSED = {
    "shifted_signed": "the subtracting form would overflow for x < 5",
    "masked_leaf_satisfiable": (
        "the masked leaf stands for 2^24 points, so it stays a predicate "
        "over the masked value while the point leaves test x itself, and "
        "the two readings must not be mixed"
    ),
}

# The shapes LCCC is known to be BEHIND, each with the bound that holds
# today.  A bound, not an equality: closing a gap makes the body shorter
# and the bound still holds, while a REGRESSION makes it longer and the
# bound fails.  The counts are the oracle's, for the record.
#
# `dual_masked_leaf_impossible` is the consecutive-`!=` gap: the always-TRUE
# masked leaf `(x & 0xF0) != 0x03` IS dropped by LCCC's known-bits
# simplification -- it does not appear in the body -- so what is left is the
# conjunction of three consecutive `!=` point comparisons, `(x != 0) &
# (x != 1) & (x != 2)`, which is the threshold `x > 2`.  LCCC combines the
# first two into `x > 1` and keeps `x != 2` beside it, so the body carries
# two comparisons where the oracle emits one.
# LCCC: 9 instructions, GCC 16.2: 4.  The SEMANTICS are
# right -- the differential above is what proves it.
#
# `dual_masked_leaf` is the dual of the satisfiable masked leaf: the same
# unreadable leaf, the same refusal to mix the readings, and additionally
# no dual fold for three `!=` leaves over consecutive points.
# LCCC: 14 instructions, GCC 16.2: 9.
#
# When the gap is closed, tighten the bound to the oracle's count; the
# engineering note that describes the gap names it.
KNOWN_SHAPE_GAPS = {
    "dual_masked_leaf_impossible": 9,
    "dual_masked_leaf": 14,
}

SETCC = re.compile(r"\bset(?:e|ne|b|be|a|ae|l|le|g|ge)\b")
# The x86 mnemonics carry a size suffix (`andl`, `testb`, `subl`), so the
# suffix has to be part of the token: a bare `\band\b` never matches `andl`,
# and the assertion would pass on a body with no mask in it at all.
MASK = re.compile(r"\b(?:and|test)[bwlq]?\b")
SUBTRACT = re.compile(r"\bsub[lq]?\b")
COMPARE = re.compile(r"^(?:cmp|test)")


def function_body(asm: str, name: str) -> str:
    """The lines of one function's body from a compiler's assembly."""
    lines = asm.splitlines()
    start = None
    for index, line in enumerate(lines):
        if re.match(rf"^\s*{re.escape(name)}:", line):
            start = index
            break
    if start is None:
        raise AssertionError(f"{name} is not in the generated assembly")
    body = []
    for line in lines[start + 1:]:
        if re.match(r"^\s*\.size\s", line) or re.match(r"^\s*\.cfi_endproc", line):
            break
        body.append(line)
    return "\n".join(body)


def instruction_count(body: str) -> int:
    """The number of instructions in a body, ignoring directives and labels.

    LCCC annotates its assembly with `# ...` debug comments (the return
    register annotations). They are not instructions, so they must not be
    counted: the oracle compilers emit no comments at all, and counting them
    would make every LCCC body look longer than the oracle's.
    """
    count = 0
    for line in body.splitlines():
        stripped = line.strip()
        if (not stripped or stripped.startswith(".") or stripped.startswith("#")
                or stripped.endswith(":")):
            continue
        count += 1
    return count


def compare_count(body: str) -> int:
    """The number of comparisons in a body."""
    count = 0
    for line in body.splitlines():
        stripped = line.strip()
        if (not stripped or stripped.startswith(".") or stripped.startswith("#")
                or stripped.endswith(":")):
            continue
        if COMPARE.match(stripped):
            count += 1
    return count


@unittest.skipUnless(LCCC.is_file(), "built LCCC required")
class EqOrMaskCodegen(unittest.TestCase):
    def compile_and_run(self, compiler: list[str], work: Path) -> str:
        source = work / "probe.c"
        source.write_text(PROBE)
        exe = work / "probe"
        proc = subprocess.run(
            [*compiler, "-O2", str(source), "-o", str(exe)],
            capture_output=True, text=True, timeout=300)
        self.assertEqual(proc.returncode, 0, f"{compiler} failed: {proc.stderr}")
        run = subprocess.run([str(exe)], capture_output=True, text=True, timeout=300)
        self.assertEqual(run.returncode, 0, f"{compiler} probe failed: {run.stderr}")
        return run.stdout.strip()

    def test_lccc_agrees_with_every_available_oracle(self):
        """The fold must mean the same thing as the oracles, everywhere."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            reference = self.compile_and_run([str(LCCC)], work)
            self.assertTrue(reference, "the probe must print a hash")
            for name, compiler in (("gcc", GCC), ("clang", CLANG)):
                if not compiler:
                    continue
                oracle = self.compile_and_run([compiler], work)
                self.assertEqual(
                    reference, oracle,
                    f"LCCC and {name} disagree on the folded predicates")

    def lccc_assembly(self, work: Path) -> str:
        source = work / "probe.c"
        source.write_text(PROBE)
        asm = work / "probe.s"
        proc = subprocess.run(
            [str(LCCC), "-O2", "-S", "-o", str(asm), str(source)],
            capture_output=True, text=True, timeout=300)
        self.assertEqual(proc.returncode, 0, f"lccc -S failed: {proc.stderr}")
        return asm.read_text()

    def test_the_folded_functions_are_mask_tests(self):
        """A folded function is one mask test, not a chain of comparisons."""
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name, (max_setcc, needs_mask) in FOLDED.items():
                body = function_body(asm, name)
                setccs = SETCC.findall(body)
                self.assertLessEqual(
                    len(setccs), max_setcc,
                    f"{name} still compares {len(setccs)} times: {body}")
                if needs_mask:
                    self.assertTrue(
                        MASK.search(body),
                        f"{name} does not mask: {body}")

    def test_a_masked_leaf_is_read_back_as_its_points(self):
        """A leaf that is a masked test must not hide the lattice."""
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name, (max_setcc, needs_mask) in MASKED_LEAF.items():
                body = function_body(asm, name)
                self.assertLessEqual(
                    len(SETCC.findall(body)), max_setcc,
                    f"{name} still compares {len(SETCC.findall(body))} times: {body}")
                if needs_mask:
                    self.assertTrue(MASK.search(body), f"{name} does not mask: {body}")

    def test_an_impossible_masked_leaf_is_not_read_as_a_point(self):
        """`x & 0xF0 == 0x03` is always false; the point {3} must not appear.

        The shape that proves it is the *comparison count*: the impossible
        leaf costs nothing, so the function is one threshold test and not a
        four-way disjunction.  A fold that read the leaf as the point {3}
        would answer a different question.
        """
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            body = function_body(asm, "masked_leaf_impossible")
            self.assertLessEqual(
                len(SETCC.findall(body)), 1,
                f"the impossible leaf was not dropped: {body}")
            self.assertNotIn(
                "$3", body,
                f"the impossible leaf was read as the point 3: {body}")

    def test_the_refused_shapes_keep_their_comparisons(self):
        """A shape the fold must not take keeps its comparisons."""
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name, reason in REFUSED.items():
                body = function_body(asm, name)
                self.assertGreaterEqual(
                    compare_count(body), 2,
                    f"{name} folded although {reason}: {body}")

    def test_the_known_shape_gaps_do_not_regress(self):
        """The shapes LCCC is behind must not get worse.

        These are bounds, not equalities: closing a gap makes the body
        shorter and the bound still holds, so the gate reports the gap
        without forbidding its repair.  A regression -- a body that grew --
        fails here.
        """
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name, bound in KNOWN_SHAPE_GAPS.items():
                body = function_body(asm, name)
                count = instruction_count(body)
                self.assertLessEqual(
                    count, bound,
                    f"{name} regressed to {count} instructions (bound {bound}): {body}")

    def test_the_masked_leaves_are_not_worse_than_gcc(self):
        """A masked leaf must not cost more than the oracle's own version."""
        if not GCC:
            self.skipTest("no GCC oracle available")
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            source = work / "probe.c"
            source.write_text(PROBE)
            lccc_asm = work / "lccc.s"
            gcc_asm = work / "gcc.s"
            for compiler, out in (([str(LCCC)], lccc_asm), ([GCC], gcc_asm)):
                proc = subprocess.run(
                    [*compiler, "-O2", "-S", "-o", str(out), str(source)],
                    capture_output=True, text=True, timeout=300)
                self.assertEqual(proc.returncode, 0, f"{compiler} -S failed: {proc.stderr}")
            lccc_text = lccc_asm.read_text()
            gcc_text = gcc_asm.read_text()
            for name in AT_LEAST_AS_GOOD_AS_GCC:
                mine = instruction_count(function_body(lccc_text, name))
                theirs = instruction_count(function_body(gcc_text, name))
                self.assertLessEqual(
                    mine, theirs,
                    f"{name}: lccc spends {mine} instructions, gcc spends {theirs}")

    def test_the_subtracting_form_spends_one_subtraction(self):
        """The subtracting spelling is the mask test plus the base."""
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name in ("overlap_unsigned", "shifted_unsigned"):
                body = function_body(asm, name)
                self.assertTrue(SUBTRACT.search(body), f"{name}: no base subtraction: {body}")
                self.assertLessEqual(len(SETCC.findall(body)), 1, body)
            # The base outside the mask needs no subtraction at all.
            body = function_body(asm, "disjoint_unsigned")
            self.assertFalse(SUBTRACT.search(body), f"disjoint base needs no subtraction: {body}")

    def test_lccc_is_not_worse_than_gcc_on_the_folded_functions(self):
        """The fold must not cost more than the oracle's own version."""
        if not GCC:
            self.skipTest("no GCC oracle available")
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            source = work / "probe.c"
            source.write_text(PROBE)
            lccc_asm = work / "lccc.s"
            gcc_asm = work / "gcc.s"
            for compiler, out in (([str(LCCC)], lccc_asm), ([GCC], gcc_asm)):
                proc = subprocess.run(
                    [*compiler, "-O2", "-S", "-o", str(out), str(source)],
                    capture_output=True, text=True, timeout=300)
                self.assertEqual(proc.returncode, 0, f"{compiler} -S failed: {proc.stderr}")
            lccc_text = lccc_asm.read_text()
            gcc_text = gcc_asm.read_text()
            for name in FOLDED:
                mine = instruction_count(function_body(lccc_text, name))
                theirs = instruction_count(function_body(gcc_text, name))
                self.assertLessEqual(
                    mine, theirs,
                    f"{name}: lccc spends {mine} instructions, gcc spends {theirs}")


if __name__ == "__main__":
    unittest.main()
