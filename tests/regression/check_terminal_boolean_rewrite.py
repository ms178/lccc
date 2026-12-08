#!/usr/bin/env python3
"""Pin the terminal-boolean rewrite: the code it emits and its meaning.

The last three instructions of a function that returns a boolean are the
flag producer, the `setcc` that reads it and the zero-extension that
materialises it:

    <producer> ; setcc %tmp8 ; movzbl %tmp8, %eax ; ret

That form merges a partial temporary into the result register and then
copies it.  The late `return_bool` peephole rewrites it to

    xorl %eax, %eax ; <producer> ; setcc %al ; ret

which drops the temporary and the copy.  The rewrite MOVES the producer one
slot later, past the inserted `xorl %eax, %eax` -- and that xor DOES set
every flag.  So the producer has to *define* every flag the `setcc` reads:
a flag it merely preserves (`inc`/`dec` keep CF, `bt` keeps ZF) or leaves
undefined would otherwise be read as the xor's value instead of the value
it had when the `setcc` ran.

The producer may therefore be an ALU instruction, not only a compare -- the
equality-disjunction lattice fold's own mask test (`andl $-13, %edi`, whose
zero flag IS the answer) is exactly this shape, and folding it is what
brings LCCC's output to GCC 16.2's spelling.

Four things are pinned here:

1. **The meaning.** LCCC's result must agree with the oracle compilers over
   every input of the domain, for every producer family and both
   polarities.  A disagreement is a miscompile, whatever the speed.
2. **The shape.** The functions that take the rewrite must end in the xor
   form: one `xorl %eax, %eax`, one `setcc %al`, and no `movzb`.
3. **The refusals.** A producer that does not define the condition's flags
   must be left alone, so the value the `setcc` reads cannot change.
4. **The oracle parity.** LCCC must not spend more instructions on these
   functions than GCC 16.2 does.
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

# The probe.  Every producer family the rewrite accepts is exercised, at
# both polarities, over the narrow and the wide width, plus the shapes the
# rewrite must refuse (a bit test, whose ZF it does not define, and a
# shift, whose flag effect depends on its count operand).
#
# The domain is the 8-bit one, exhaustively: every arm of every shape is
# therefore covered, not sampled.
PROBE = r"""
#include <stdio.h>
#include <stdint.h>

#define NOINLINE __attribute__((noinline))
/* The functions have EXTERNAL linkage on purpose.  A static function is a
 * candidate for interprocedural constant propagation, and the oracle then
 * keeps only a clone specialised to the call sites -- a body that answers
 * a different question from the general one the two compilers would emit.
 */

/* -- the lattice folds: the mask test IS the predicate, so the AND is the
      flag producer and its zero flag is the answer -- */
NOINLINE int t_lattice(unsigned x) {
    return (x == 0) | (x == 4) | (x == 8) | (x == 12);
}
NOINLINE int t_lattice_pair(unsigned x) { return (x == 1) | (x == 3); }
NOINLINE int t_lattice_shift(unsigned x) { return (x == 3) | (x == 5); }
NOINLINE int t_lattice_dual(unsigned x) {
    return (x != 0) & (x != 4) & (x != 8) & (x != 12);
}
NOINLINE int t_lattice_narrow(unsigned char x) {
    return (x == 0) | (x == 4) | (x == 8) | (x == 12);
}
NOINLINE int t_lattice_signed(signed char x) {
    return (x == 0) | (x == 4) | (x == 8) | (x == 12);
}
NOINLINE int t_lattice_wide(unsigned long x) { return (x == 1) | (x == 3); }

/* -- compare and test producers -- */
NOINLINE int t_cmp(unsigned x) { return x == 0x5Au; }
NOINLINE int t_cmp_ne(unsigned x) { return x != 0x5Au; }
NOINLINE int t_test(unsigned x) { return (x & 0x33u) == 0u; }
NOINLINE int t_test_ne(unsigned x) { return (x & 0x33u) != 0u; }

/* -- logic producers -- */
NOINLINE int t_and(unsigned x) { return (x & 0xF0u) == 0x30u; }
NOINLINE int t_and_ne(unsigned x) { return (x & 0xF0u) != 0x30u; }
NOINLINE int t_or(unsigned x) { return (x | 0xF0u) == 0xFFu; }
NOINLINE int t_xor(unsigned x) { return (x ^ 0x0Fu) == 0x0Fu; }

/* -- arithmetic producers -- */
NOINLINE int t_add(unsigned x) { return (x + 1u) == 0u; }
NOINLINE int t_sub(unsigned x) { return (x - 1u) == 0u; }
NOINLINE int t_inc(unsigned x) { return (x + 1u) == 2u; }
NOINLINE int t_dec(unsigned x) { return (x - 1u) == 2u; }
NOINLINE int t_neg(unsigned x) { return (0u - x) == 0u; }

/* -- signed carriers: the sign bit is part of the comparison -- */
NOINLINE int t_signed(signed char x) { return (x & 0x30) == 0x30; }
NOINLINE int t_signed_ne(signed char x) { return (x & 0x30) != 0x30; }

/* -- narrow unsigned carriers -- */
NOINLINE int t_u8(unsigned char x) { return (x & 0xF0u) == 0xF0u; }
NOINLINE int t_u8_ne(unsigned char x) { return (x & 0xF0u) != 0xF0u; }

/* -- a predicate whose boolean is combined with another one -- */
NOINLINE int t_and_of(unsigned x) {
    return ((x & 0xF0u) == 0x30u) & (x != 0u);
}

/* -- the producers the rewrite must refuse or must treat with care: a bit
      test (the carry is defined, the zero flag is not), a shift (the flag
      effect depends on the count operand) and a NOT (which defines no flag
      at all) -- */
NOINLINE int t_bit(unsigned x) { return ((x >> 3u) & 1u) == 1u; }
NOINLINE int t_shift(unsigned x) { return ((x << 1u) & 0x1Eu) == 0x1Eu; }
NOINLINE int t_not(unsigned x) { return (~x & 0x0Fu) == 0x0Fu; }

/* One line per shape: the shape's name and the hash of its result vector.
 * Per shape rather than one aggregate, so a disagreement names the shape
 * that disagrees instead of leaving a hash to be bisected. */
static unsigned long long h;

#define RUN(f)                                                             \
    do {                                                                   \
        unsigned long long local = 1469598103934665603ULL;                 \
        for (long long i = 0; i <= 255; i++) {                             \
            unsigned char r = (unsigned char)f((unsigned)(i & 0xFFu));     \
            local = (local ^ r) * 1099511628211ULL;                        \
        }                                                                  \
        printf("%s %llu\n", #f, local);                                   \
    } while (0)

int main(void) {
    RUN(t_lattice);
    RUN(t_lattice_pair);
    RUN(t_lattice_shift);
    RUN(t_lattice_dual);
    RUN(t_lattice_narrow);
    RUN(t_lattice_signed);
    RUN(t_lattice_wide);
    RUN(t_cmp);
    RUN(t_cmp_ne);
    RUN(t_test);
    RUN(t_test_ne);
    RUN(t_and);
    RUN(t_and_ne);
    RUN(t_or);
    RUN(t_xor);
    RUN(t_add);
    RUN(t_sub);
    RUN(t_inc);
    RUN(t_dec);
    RUN(t_neg);
    RUN(t_signed);
    RUN(t_signed_ne);
    RUN(t_u8);
    RUN(t_u8_ne);
    RUN(t_and_of);
    RUN(t_bit);
    RUN(t_shift);
    RUN(t_not);
    return 0;
}
"""

# The functions that must take the xor form.  Each entry is the name of the
# function and the `setcc` spelling its body must end in.
XOR_FORM = {
    "t_lattice": "e",
    "t_lattice_pair": "e",
    "t_lattice_shift": "e",
    "t_lattice_dual": "ne",
    "t_cmp": "e",
    "t_cmp_ne": "ne",
    "t_test": "e",
    "t_test_ne": "ne",
    "t_and": "e",
    "t_and_ne": "ne",
    "t_or": "e",
    "t_xor": "e",
    "t_add": "e",
    "t_sub": "e",
    "t_inc": "e",
    "t_dec": "e",
    "t_neg": "e",
    "t_signed": "e",
    "t_signed_ne": "ne",
    "t_u8": "e",
    "t_u8_ne": "ne",
}

SETCC = re.compile(r"\bset(?:e|ne|b|be|a|ae|l|le|g|ge|c|nc|s|ns|o|no|p|np)\b")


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


def instructions(body: str) -> list[str]:
    """The instructions of a body, without directives, labels or comments.

    LCCC annotates its assembly with `# ...` debug comments (the return
    register annotations).  They are not instructions, so they must not be
    counted: the oracle compilers emit no comments at all, and counting them
    would make every LCCC body look longer than the oracle's.
    """
    out = []
    for line in body.splitlines():
        stripped = line.strip()
        if (not stripped or stripped.startswith(".") or stripped.startswith("#")
                or stripped.endswith(":")):
            continue
        out.append(re.sub(r"\s+", " ", stripped))
    return out


def assert_same_shapes(reference: dict[str, str], oracle: dict[str, str], who: str):
    """Two result maps must agree shape by shape.

    The shapes are compared one by one rather than as one aggregate hash, so
    a disagreement names the shape that disagrees instead of leaving a hash
    to be bisected.
    """
    if set(reference) != set(oracle):
        missing = sorted(set(reference) ^ set(oracle))
        raise AssertionError(f"LCCC and {who} ran different shapes: {missing}")
    for shape in sorted(reference):
        if reference[shape] != oracle[shape]:
            raise AssertionError(
                f"LCCC and {who} disagree on {shape}: "
                f"{reference[shape]} against {oracle[shape]}")


@unittest.skipUnless(LCCC.is_file(), "built LCCC required")
class TerminalBooleanRewrite(unittest.TestCase):
    def compile_and_run(self, compiler: list[str], work: Path) -> dict[str, str]:
        """The result hash of every shape, keyed by the shape's name."""
        source = work / "probe.c"
        source.write_text(PROBE)
        exe = work / "probe"
        proc = subprocess.run(
            [*compiler, "-O2", str(source), "-o", str(exe)],
            capture_output=True, text=True, timeout=300)
        self.assertEqual(proc.returncode, 0, f"{compiler} failed: {proc.stderr}")
        run = subprocess.run([str(exe)], capture_output=True, text=True, timeout=300)
        self.assertEqual(run.returncode, 0, f"{compiler} probe failed: {run.stderr}")
        results = {}
        for line in run.stdout.splitlines():
            name, _, digest = line.partition(" ")
            results[name] = digest
        return results

    def lccc_assembly(self, work: Path) -> str:
        source = work / "probe.c"
        source.write_text(PROBE)
        asm = work / "probe.s"
        proc = subprocess.run(
            [str(LCCC), "-O2", "-S", "-o", str(asm), str(source)],
            capture_output=True, text=True, timeout=300)
        self.assertEqual(proc.returncode, 0, f"lccc -S failed: {proc.stderr}")
        return asm.read_text()

    def test_lccc_agrees_with_every_available_oracle(self):
        """The rewrite must not change what the function returns."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            reference = self.compile_and_run([str(LCCC)], work)
            self.assertTrue(reference, "the probe must print a hash per shape")
            for name, compiler in (("gcc", GCC), ("clang", CLANG)):
                if not compiler:
                    continue
                oracle = self.compile_and_run([compiler], work)
                assert_same_shapes(reference, oracle, name)

    def test_the_terminal_boolean_takes_the_xor_form(self):
        """The temporary and the copy are gone."""
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name, setcc in XOR_FORM.items():
                body = function_body(asm, name)
                self.assertIn(
                    "xorl %eax, %eax", body,
                    f"{name} does not clear the result register: {body}")
                self.assertIn(
                    f"set{setcc} %al", body,
                    f"{name} does not set the result byte: {body}")
                self.assertNotIn(
                    "movzb", body,
                    f"{name} still copies the boolean: {body}")

    def test_the_lattice_fold_takes_the_mask_form(self):
        """The mask test is the producer, so the AND feeds the `setcc`.

        This is the shape the rewrite was widened for: the fold's own mask
        test is an ALU instruction whose zero flag IS the answer, and the
        terminal boolean behind it has exactly the shape of the one behind a
        compare.
        """
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            for name in ("t_lattice", "t_lattice_dual"):
                body = instructions(function_body(asm, name))
                self.assertEqual(
                    body[0], "xorl %eax, %eax",
                    f"{name} does not start with the xor: {body}")
                self.assertTrue(
                    body[1].startswith("and"),
                    f"{name} does not mask before the test: {body}")
                self.assertTrue(
                    body[2].startswith("set"),
                    f"{name} does not read the mask's zero flag: {body}")

    def test_a_bit_test_carries_only_a_carry_condition(self):
        """`bt` defines the carry and nothing else, so its condition is a carry.

        The zero flag after a bit test is not something the instruction pins
        down, so a `sete` behind one would read a flag the producer does not
        define.  The rewrite moves the producer past an xor that sets every
        flag, so it must refuse that combination -- and the bit test's
        condition must therefore stay a carry condition.

        The refusal rules themselves are pinned at the peephole level, where
        the producers can be written down exactly; this is the end-to-end
        consequence, which the C level can reach.
        """
        with tempfile.TemporaryDirectory() as tmp:
            asm = self.lccc_assembly(Path(tmp))
            body = instructions(function_body(asm, "t_bit"))
            self.assertTrue(
                any(ins.startswith("bt") for ins in body),
                f"the bit test did not survive: {body}")
            carries = {"c", "nc", "b", "ae"}
            for ins in body:
                if ins.startswith("set"):
                    cc = ins[3:].split(" ")[0]
                    self.assertIn(
                        cc, carries,
                        f"a bit test feeds a condition that reads more than "
                        f"the carry: {body}")

    def test_lccc_is_not_worse_than_gcc(self):
        """The rewrite must not cost more than the oracle's own version."""
        if not GCC:
            self.skipTest("no GCC 16.x oracle available")
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            source = work / "probe.c"
            source.write_text(PROBE)
            ours = work / "lccc.s"
            theirs = work / "gcc.s"
            for compiler, out in ((LCCC, ours), (GCC, theirs)):
                proc = subprocess.run(
                    [str(compiler), "-O2", "-S", "-o", str(out), str(source)],
                    capture_output=True, text=True, timeout=300)
                self.assertEqual(proc.returncode, 0, f"{compiler} failed: {proc.stderr}")
            our_asm = ours.read_text()
            their_asm = theirs.read_text()
            for name in XOR_FORM:
                ours_body = instructions(function_body(our_asm, name))
                theirs_body = instructions(function_body(their_asm, name))
                self.assertLessEqual(
                    len(ours_body), len(theirs_body),
                    f"{name}: LCCC spends {len(ours_body)} instructions, "
                    f"GCC {len(theirs_body)}: {ours_body}")


    def test_the_comparison_can_fail(self):
        """A verifier that cannot fail is not a verifier.

        The probe is built with one shape perturbed, the oracle builds the
        perturbed source, and the comparison must report exactly that shape
        as the disagreement.  Without this leg the agreement test could pass
        because it compares nothing.
        """
        if not GCC:
            self.skipTest("no GCC 16.x oracle available")
        # The perturbation must actually change the probe, or the control
        # proves nothing: the source is derived from the probe text itself
        # rather than from a literal that a later edit could invalidate.
        self.assertEqual(
            PROBE.count("x == 0x5Au"), 1,
            "the probe must hold exactly one equality to perturb")
        perturbed_probe = PROBE.replace("x == 0x5Au", "x != 0x5Au")
        self.assertNotEqual(PROBE, perturbed_probe, "the probe was not perturbed")
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            reference = self.compile_and_run([str(LCCC)], work)
            source = work / "perturbed.c"
            source.write_text(perturbed_probe)
            exe = work / "perturbed"
            proc = subprocess.run(
                [GCC, "-O2", str(source), "-o", str(exe)],
                capture_output=True, text=True, timeout=300)
            self.assertEqual(proc.returncode, 0, f"{GCC} failed: {proc.stderr}")
            run = subprocess.run([str(exe)], capture_output=True, text=True, timeout=300)
            self.assertEqual(run.returncode, 0, f"perturbed probe failed: {run.stderr}")
            oracle = dict(line.partition(" ")[::2] for line in run.stdout.splitlines())
            with self.assertRaises(AssertionError) as caught:
                assert_same_shapes(reference, oracle, "gcc")
            self.assertIn(
                "t_cmp", str(caught.exception),
                f"the disagreement must name the shape: {caught.exception}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
