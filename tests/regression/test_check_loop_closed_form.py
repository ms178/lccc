#!/usr/bin/env python3
"""Rejection controls for the closed-form loop gate, run by the gate itself."""
import unittest

from check_loop_closed_form import check_fold, instructions, modes


def assembly(code, comment=""):
    return f".text\ncf_test: {comment}\n{code}\n.size cf_test, .-cf_test\n"


class LoopGateTests(unittest.TestCase):
    def test_all_target_branch_spellings_are_rejected(self):
        branches = {
            "x86_64": ("jne .L1", "jmp .L1", "loop .L1", "call helper"),
            "i686": ("jne .L1", "jecxz .L1", "calll helper"),
            "aarch64": ("b .L1", "b.ne .L1", "cbnz w0, .L1", "cbz x0, .L1",
                        "tbnz w0, #3, .L1", "tbz w0, #3, .L1", "bl helper", "blr x1"),
            "riscv64": ("bne a0, a1, .L1", "bnez a0, .L1", "j .L1", "jr a1",
                        "jal ra, helper", "jalr ra, a1, 0", "call helper", "tail helper"),
        }
        for arch, cases in branches.items():
            for branch in cases:
                with self.subTest(arch=arch, branch=branch), self.assertRaises(ValueError):
                    check_fold(assembly(branch + "\nret"), "cf_test", arch, True)

    def test_ablation_is_required_on_every_architecture(self):
        for arch in ("x86_64", "i686", "aarch64", "riscv64"):
            with self.subTest(arch=arch), self.assertRaises(ValueError):
                check_fold(assembly("ret"), "cf_test", arch, False)
        for arch, branch in (("x86_64", "jne .L1"), ("i686", "jne .L1"),
                             ("aarch64", "b.ne .L1"), ("riscv64", "bne a0, a1, .L1")):
            self.assertEqual(check_fold(assembly(branch + "\nret"), "cf_test", arch, False), 2)

    def test_real_instructions_and_label_comments(self):
        for arch, code, comment in (("x86_64", "leal 35(%rdi), %eax\nret", "# @cf_test"),
                                    ("i686", "movl 4(%esp), %eax\nret", "# @cf_test"),
                                    ("aarch64", "add w0, w0, #35\nret", "// @cf_test"),
                                    ("riscv64", "addiw a0, a0, 35\nret", "# @cf_test")):
            with self.subTest(arch=arch):
                self.assertEqual(instructions(assembly(code, comment), "cf_test", arch), code.splitlines())
                self.assertEqual(check_fold(assembly(code, comment), "cf_test", arch, True), 2)

    def test_missing_duplicate_or_empty_functions_fail_closed(self):
        cases = ("", assembly("ret") * 2, "cf_test:\nret", assembly(""))
        for text in cases:
            with self.subTest(text=text), self.assertRaises(ValueError):
                check_fold(text, "cf_test", "x86_64", True)

    def test_a_loop_in_a_different_function_cannot_satisfy_ablation(self):
        text = assembly("ret") + "other:\njne other\nret\n.size other, .-other\n"
        with self.assertRaises(ValueError):
            check_fold(text, "cf_test", "x86_64", False)

    def test_huge_loops_never_run_disabled_or_unoptimized(self):
        env, off = {"on": "1"}, {"off": "1"}
        self.assertEqual(modes(True, env, off), [(opt, env) for opt in ("-O2", "-O3", "-Os")])
        self.assertEqual(len(modes(False, env, off)), 6)
        self.assertIs(modes(False, env, off)[-1][1], off)


def self_test():
    result = unittest.TextTestRunner(verbosity=1).run(unittest.defaultTestLoader.loadTestsFromTestCase(LoopGateTests))
    if not result.wasSuccessful():
        raise RuntimeError("closed-form gate rejection controls failed")


if __name__ == "__main__":
    self_test()
