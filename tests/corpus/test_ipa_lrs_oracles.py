"""Offline refusal tests for the IPA/LRS timing toolchain contract.

Mocked version output tests the preflight only; these are not benchmark or
compiler-correctness results. The hosted lane executes the real exact trio.
"""
from contextlib import redirect_stderr
import io
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/regression"))
import check_ipa_pta_live_range as harness


class TimingOracleTests(unittest.TestCase):
    def setUp(self):
        self.args = SimpleNamespace(
            gcc="gcc", clang="clang", icx="icx",
            skip_performance=False, skip_oracles=False,
        )
        self.versions = {
            "gcc": "16.2.0\n",
            "clang": "23.1.7\n",
            "icx": "Intel(R) oneAPI DPC++/C++ Compiler 2026.2.1 (2026.2.1.20261118)\n",
        }
        self.statuses = {}
        self.missing = set()
        self.calls = []
        self.which = patch.object(
            harness.shutil, "which",
            side_effect=lambda name: None if name in self.missing else "/verified/" + name,
        )
        self.run = patch.object(harness, "run", side_effect=self.probe)
        self.which.start()
        self.run.start()
        self.addCleanup(self.which.stop)
        self.addCleanup(self.run.stop)

    def probe(self, command, **kwargs):
        self.calls.append(command)
        return SimpleNamespace(
            returncode=self.statuses.get(command[0], 0),
            stdout=self.versions[command[0]], stderr="",
        )

    def test_exact_triplet_is_required_and_recorded_by_role(self):
        identities = harness.require_timing_oracles(self.args)
        self.assertEqual(set(identities), {"gcc", "clang", "icx"})
        self.assertEqual(identities["clang"]["version"], "23.1.7")
        self.assertEqual(self.calls, [
            ["gcc", "-dumpfullversion"], ["clang", "-dumpversion"], ["icx", "--version"],
        ])

    def test_each_missing_compiler_refuses_the_timing_run(self):
        for role in self.versions:
            with self.subTest(role=role):
                self.missing = {role}
                with self.assertRaisesRegex(ValueError, "compiler missing"):
                    harness.require_timing_oracles(self.args)

    def test_nearby_versions_are_not_substitutes(self):
        for role, alternatives in {
            "gcc": ["16.1.0", "16.2.1", "16.3.0", ""],
            "clang": ["23.1.5", "23.1.6", "23.1.8", "23.1.70", "23.1.7git", ""],
            "icx": [
                "Intel(R) Compiler 2026.1.9", "Intel(R) Compiler 2026.20.1",
                "clang Compiler 2026.2.1", "Intel(R) Compiler 2026.2beta", "",
            ],
        }.items():
            original = self.versions[role]
            for value in alternatives:
                with self.subTest(role=role, value=value):
                    self.versions[role] = value
                    with self.assertRaisesRegex(ValueError, "timing requires " + role):
                        harness.require_timing_oracles(self.args)
            self.versions[role] = original

    def test_failing_version_query_is_not_blessed_by_its_stdout(self):
        for role in self.versions:
            with self.subTest(role=role):
                self.statuses = {role: 1}
                with self.assertRaisesRegex(ValueError, "exit 1"):
                    harness.require_timing_oracles(self.args)

    def test_probe_timeout_and_exec_failure_refuse_the_run(self):
        for error in [OSError("not executable"), subprocess.TimeoutExpired("compiler", 10)]:
            with self.subTest(error=error), patch.object(harness, "run", side_effect=error):
                with self.assertRaisesRegex(ValueError, "cannot verify gcc"):
                    harness.require_timing_oracles(self.args)

    def test_skip_oracles_cannot_turn_a_partial_timing_run_green(self):
        self.args.skip_oracles = True
        with self.assertRaisesRegex(ValueError, "requires all three"):
            harness.require_timing_oracles(self.args)
        self.assertEqual(self.calls, [])

    def test_explicit_correctness_only_does_not_claim_timing_oracle_coverage(self):
        self.args.skip_performance = True
        self.missing = set(self.versions)
        for skip_oracles in [False, True]:
            self.args.skip_oracles = skip_oracles
            self.assertEqual(harness.require_timing_oracles(self.args), {})
        self.assertEqual(self.calls, [])

    def test_preflight_failure_happens_before_compilation_or_report_creation(self):
        self.versions["clang"] = "23.1.6"
        with tempfile.TemporaryDirectory() as td, \
                patch.object(harness, "compile_and_run") as compile_case, \
                redirect_stderr(io.StringIO()) as errors:
            report = Path(td) / "timing.json"
            with self.assertRaises(SystemExit) as failure:
                harness.main([
                    "--lccc", "lccc", "--gcc", "gcc", "--clang", "clang", "--icx", "icx",
                    "--output", str(report),
                ])
            self.assertEqual(failure.exception.code, 2)
            self.assertIn("timing requires clang 23.1.7", errors.getvalue())
            compile_case.assert_not_called()
            self.assertFalse(report.exists())

    def test_ci_and_local_mirror_use_the_exact_comparison_slice(self):
        import yaml
        workflow = yaml.safe_load((ROOT / ".github/workflows/ipa-lrs.yml").read_text())
        steps = workflow["jobs"]["contracts"]["steps"]
        timing = next(step["run"] for step in steps
                      if step["name"] == "Run IPA/LRS correctness and performance harness")
        self.assertIn('--clang "$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang"', timing)
        self.assertIn('--icx "$LCCC_ICX_BIN"', timing)
        self.assertNotIn("--skip-oracles", timing)
        self.assertNotIn("--skip-performance", timing)
        self.assertTrue(any("restore_llvm_oracle_slice.py --prefix" in step.get("run", "")
                            for step in steps))
        local = (ROOT / "scripts/ci_local.sh").read_text()
        block = local.split("ipa_pta_live_range() (", 1)[1].split("\n)", 1)[0]
        self.assertIn("ensure_icx_2026.sh", block)
        self.assertIn("restore_llvm_oracle_slice.py", block)
        self.assertIn('--clang "$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang"', block)
        self.assertIn('--icx "$icx"', block)


if __name__ == "__main__":
    unittest.main()
