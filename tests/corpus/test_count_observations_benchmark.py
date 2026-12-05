"""Offline controls for the exact-version, correctness-gated timing harness.

The fake compiler below tests harness behavior, not compiler correctness or
performance. No simulated measurement is retained outside the temporary dir.
"""
import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts import benchmark_count_observations as bench


class CountBenchmarkTests(unittest.TestCase):
    def argv(self, output, *extra):
        return ["benchmark_count_observations.py", "--compiler", "candidate",
                "--baseline-disable-passes", "bit_idioms", "--gcc", "gcc",
                "--clang", "clang", "--icx", "icx", "--pairs", "2", "--rounds", "4",
                "--output", str(output), *extra]

    def fake(self, compiles, *, clang="23.1.7", icx="2026.2.1", bad_checksum=False):
        versions = {"candidate": "lccc test fixture", "gcc": "gcc (GCC) 16.2.0",
                    "clang": f"clang version {clang}", "icx": f"Intel(R) Compiler {icx}"}

        def command(argv, env=None):
            if len(argv) == 2 and argv[1] == "--version":
                return versions[argv[0]].encode()
            if len(argv) == 2 and argv[1] == "-dumpversion":
                return clang.encode()
            if "-o" in argv:
                compiles.append((argv, env.copy()))
                return b""
            return b"wrong\n" if bad_checksum and Path(argv[0]).name.startswith("icx-") else b"checksum\n"
        return command

    def test_versions_ablation_and_all_samples_are_recorded(self):
        compiles = []
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            with patch("sys.argv", self.argv(output)), \
                 patch.dict("os.environ", {"CCC_DISABLE_PASSES": "inherited-must-not-leak", "GITHUB_ACTIONS": "false"}), \
                 patch.object(bench, "command", side_effect=self.fake(compiles)), \
                 contextlib.redirect_stdout(io.StringIO()):
                bench.main()
            report = json.loads(output.read_text())
        self.assertEqual(len(compiles), 15)
        for argv, env in compiles:
            is_baseline = Path(argv[-1]).name.startswith("baseline-")
            self.assertEqual(env.get("CCC_DISABLE_PASSES"), "bit_idioms" if is_baseline else None)
        self.assertEqual(report["baseline"], {"kind": "same-binary ablation", "disabled_passes": "bit_idioms"})
        self.assertEqual(set(report["versions"]), {"candidate", "baseline", "gcc", "clang", "icx"})
        self.assertEqual(len(report["cases"]), 3)
        for result in report["cases"].values():
            self.assertEqual(set(result["samples_s"]), set(report["versions"]))
            self.assertTrue(all(len(samples) == 2 for samples in result["samples_s"].values()))

    def test_stale_oracle_versions_are_refused_before_compilation(self):
        for versions in ({"clang": "23.1.5"}, {"clang": "23.1.6"}, {"clang": "23.1.70"}, {"icx": "2026.1.2"}):
            with self.subTest(versions=versions), tempfile.TemporaryDirectory() as directory:
                compiles = []
                output = Path(directory) / "report.json"
                with patch("sys.argv", self.argv(output)), \
                     patch.object(bench, "command", side_effect=self.fake(compiles, **versions)), \
                     self.assertRaises(ValueError):
                    bench.main()
                self.assertFalse(compiles)
                self.assertFalse(output.exists())

    def test_vendor_mismatch_cannot_become_a_timing_result(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "report.json"
            with patch("sys.argv", self.argv(output)), \
                 patch.object(bench, "command", side_effect=self.fake([], bad_checksum=True)), \
                 self.assertRaisesRegex(ValueError, "checksum mismatch"):
                bench.main()
            self.assertFalse(output.exists())

    def test_missing_vendor_and_invalid_budgets_fail(self):
        argv = self.argv("unused.json")
        no_icx = argv.copy()
        i = no_icx.index("--icx")
        del no_icx[i:i + 2]
        for args in (no_icx, argv + ["--pairs", "0"], argv + ["--rounds", "0"],
                     argv + ["--baseline", "other"]):
            with self.subTest(args=args), patch("sys.argv", args), \
                 patch.object(bench, "command") as command, \
                 contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                bench.main()
            self.assertEqual(error.exception.code, 2)
            command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
