"""Fail-closed timing and mechanism contracts for the small-memory rules."""

import copy
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "benchmark"))
import measure_bounded_memory as memory


class BoundedMemoryMeasureTests(unittest.TestCase):
    def test_independent_checksums_include_distribution_and_unsigned_wrap(self):
        # Sum of row indices is 2016; add the independently known answer.
        expected = {
            (0, 0): 2080,
            (0, 1): 2016,
            (0, 2): 2016,
            (0, 3): 2032,
            (1, 2): 2016,
            (2, 0): 2016,
            (2, 2): 2080,
            (3, 2): 2080,
            (4, 0): 2016,
            (4, 1): 3104,
            (4, 2): 3104,
            (5, 0): 2016,
            (5, 1): 2400,
            (5, 2): 2400,
            (6, 0): 2080,
            (6, 1): 2336,
            (6, 2): 2016,
            (7, 2): 2080,
            (8, 2): 2080,
            (9, 2): 2080,
            (10, 0): 2080,
            (10, 1): 2016,
            (10, 2): 2016,
            (10, 3): 2032,
        }
        for (case, mode), total in expected.items():
            for passes in (1, 3, 1 << 63):
                with self.subTest(case=case, mode=mode, passes=passes):
                    self.assertEqual(
                        memory.checksum_for(case, mode, passes),
                        (total * passes) & ((1 << 64) - 1),
                    )

    def test_sample_rejects_every_wrong_checksum_count_or_time(self):
        for case in range(11):
            for mode in range(4):
                total = memory.checksum_for(case, mode, 2)
                with self.subTest(case=case, mode=mode):
                    self.assertEqual(
                        memory.parse_sample(f"640 128 {total}", case, mode, 2), 5
                    )
                    for text in (
                        f"640 128 {total + 1}",
                        f"640 64 {total}",
                        f"0 128 {total}",
                        f"-1 128 {total}",
                        "640 128",
                    ):
                        with self.assertRaises(ValueError):
                            memory.parse_sample(text, case, mode, 2)
        for case, mode, passes in ((-1, 0, 1), (11, 0, 1), (0, 4, 1), (0, 0, 0)):
            with self.assertRaises(ValueError):
                memory.checksum_for(case, mode, passes)

    def test_timing_arms_must_prove_the_expected_call_or_expansion(self):
        for m32 in (False, True):
            for case in range(11):
                callee = (
                    "strnlen"
                    if case == 4
                    else "memchr"
                    if case in (0, 5, 6, 10)
                    else "memcmp"
                )
                for arm in ("candidate", "o3", "disabled", "size", "scalar"):
                    keep = arm == "disabled" or case in (0, 9)
                    keep |= arm == "size" and case in (1, 2, 3, 6, 7, 8)
                    keep |= m32 and case in (1, 2, 7, 8)
                    keep |= arm == "scalar" and case == 7
                    called = f"query:\n    jmp {callee}@PLT\n"
                    if case == 0 and arm not in ("disabled", "size"):
                        called += "    testq %rdi,%rdi\n    je .cold\n    movzbl (%rdi),%eax\n"
                    inline = "query:\n    ret\n"
                    with self.subTest(m32=m32, case=case, arm=arm):
                        memory.require_mechanism(
                            called if keep else inline, case, arm, m32
                        )
                        with self.assertRaises(ValueError):
                            memory.require_mechanism(
                                inline if keep else called, case, arm, m32
                            )

    def test_unchanged_controls_fail_when_their_bytes_change(self):
        same = {
            "candidate": {"text_sha256": "same"},
            "baseline": {"text_sha256": "same"},
        }
        different = {
            "candidate": {"text_sha256": "new"},
            "baseline": {"text_sha256": "old"},
        }
        for case, m32 in (
            (9, False),
            (9, True),
            (3, True),
            (1, True),
            (2, True),
            (7, True),
            (8, True),
        ):
            self.assertTrue(memory.unchanged_control(case, m32, same))
            with self.assertRaises(ValueError):
                memory.unchanged_control(case, m32, different)
        for case, m32 in ((3, False), (7, False), (0, True)):
            self.assertIsNone(memory.unchanged_control(case, m32, different))

    def test_warnings_and_crashes_never_become_timing_samples(self):
        for code, stderr in ((0, b"warning"), (1, b""), (-11, b"")):
            result = subprocess.CompletedProcess([], code, b"", stderr)
            with patch.object(memory.subprocess, "run", return_value=result):
                with self.assertRaises(RuntimeError):
                    memory.checked(["compiler"], {})

    def test_summary_reports_raw_data_dispersion_and_sampling_uncertainty(self):
        values = [1, 2, 3, 4, 5]
        result = memory.summary(values)
        self.assertEqual(result["samples"], values)
        self.assertEqual((result["min"], result["median"], result["max"]), (1, 3, 5))
        self.assertEqual(result["relative_mad"], 1 / 3)
        self.assertLessEqual(result["median_ci95"][0], 3)
        self.assertGreaterEqual(result["median_ci95"][1], 3)
        self.assertEqual(memory.summary([2] * 11)["median_ci95"], [2, 2])

    def test_ci_notices_keep_both_profiles_and_all_vendor_gaps_within_budget(self):
        vendors = ["baseline", "gcc", "clang", "icx"]
        extra = [
            "packed-wide",
            "xor-test",
            "xor-test-before",
            *[
                f"{kind}-{cc}"
                for cc in vendors[1:]
                for kind in ("packed-wide", "xor-test")
            ],
        ]
        data = {
            "complete": True,
            "cpu_model": "Synthetic unit-test CPU",
            "rounds": 11,
            "passes": 65536,
            "compilers": dict.fromkeys(["candidate", *vendors]),
            "cases": {},
        }
        for case in memory.CASES:
            arms = vendors + (
                extra if case in ("equality32", "equality64", "equality128") else []
            )
            data["cases"][case] = {
                "objects": {arm: {"symbol_bytes": 30} for arm in ["candidate", *arms]},
                "paired_candidate_ratios": {
                    str(mode): {
                        arm: {
                            "median": 1 + mode / 10,
                            "median_ci95": [0.9 + mode / 10, 1.1 + mode / 10],
                        }
                        for arm in arms
                    }
                    for mode in range(4)
                },
                "unchanged_text": case == "equality128",
            }
        for profile in ("portable", "native"):
            notices = memory.ci_summaries(data, profile)
            self.assertEqual(len(notices), 4)
            compact = notices[0][1]
            self.assertEqual(compact["profile"], profile)
            self.assertEqual(compact["arms"], vendors)
            self.assertEqual(set(compact["cases"]), set(memory.CASES))
            for case, row in compact["cases"].items():
                self.assertEqual(row["ratios"], [[1, 1.3, 0.9, 1.4]] * 4)
                self.assertEqual(row["unchanged_text"], case == "equality128")
            for title, row in notices:
                self.assertIn("Bounded memory", title)
                self.assertLessEqual(
                    len(json.dumps(row, separators=(",", ":")).encode()), 3900
                )
            for _, row in notices[1:]:
                self.assertEqual(set(row["candidate_ratios"]), {"0", "1", "2", "3"})
                self.assertEqual(set(row["candidate_ratios"]["0"]), set(extra))
        with self.assertRaises(ValueError):
            memory.ci_summaries(data | {"complete": False}, "native")
        partial = copy.deepcopy(data)
        del partial["cases"]["equality32"]["paired_candidate_ratios"]["3"]
        with self.assertRaises(ValueError):
            memory.ci_summaries(partial, "native")

    def test_linked_guard_is_not_a_standalone_regression(self):
        from tests.regression import run_regression

        root = Path(__file__).resolve().parents[2]
        guards = root / "tests/regression/fixtures/library_fold/bounded_memory_guard.c"
        self.assertTrue(guards.is_file())
        sources = {
            case.source for case in run_regression.discover([root / "tests/regression"])
        }
        self.assertNotIn(guards, sources)
        self.assertNotIn(guards.with_name("bounded_memory_zero.c"), sources)


if __name__ == "__main__":
    unittest.main()
