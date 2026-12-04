"""Clippy's informational exit must never be reported as strict validation."""
import contextlib
import importlib.util
import io
from pathlib import Path
import subprocess
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("clippy_policy_verdict", ROOT / "scripts/check_clippy_policy.py")
POLICY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(POLICY)


class ClippyPolicyVerdict(unittest.TestCase):
    def invoke(self, args, status=0):
        output = io.StringIO()
        with mock.patch.object(POLICY.shutil, "which", return_value="cargo"), \
                mock.patch.object(POLICY.subprocess, "run", return_value=subprocess.CompletedProcess(
                    ["cargo", "clippy"], status, "tool output\n")) as run, \
                mock.patch.object(POLICY, "load_allowed", return_value={}), \
                mock.patch.object(POLICY, "crate_policy_lints", return_value=["test_lint"]), \
                mock.patch.object(POLICY, "unknown_on_this_toolchain", return_value=[]) as probe, \
                contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            result = POLICY.main(args)
        run.assert_called_once()
        self.assertEqual(run.call_args.args[0], ["cargo", *POLICY.CLIPPY_ARGS, *args])
        return result, output.getvalue(), probe.call_count

    def test_informational_options_cannot_claim_strict_pass(self):
        for args in (["--help"], ["-h"], ["--version"], ["-V"],
                     ["--explain", "clippy::needless_return"],
                     ["--explain=clippy::needless_return"]):
            with self.subTest(args=args):
                status, text, probes = self.invoke(args)
                self.assertEqual(status, 0)
                self.assertIn("strict checks NOT run", text)
                self.assertNotIn("PASS", text)
                self.assertEqual(probes, 0)

    def test_informational_failure_status_is_preserved(self):
        status, text, probes = self.invoke(["--explain", "not-a-lint"], 7)
        self.assertEqual(status, 7)
        self.assertNotIn("PASS", text)
        self.assertEqual(probes, 0)

    def test_normal_success_still_requires_policy_probe(self):
        status, text, probes = self.invoke([])
        self.assertEqual(status, 0)
        self.assertIn("PASS (clippy strict clean", text)
        self.assertEqual(probes, 1)

    def test_lint_failure_cannot_reach_policy_pass(self):
        status, text, probes = self.invoke([], 7)
        self.assertEqual(status, 7)
        self.assertIn("FAIL: cargo clippy exited 7", text)
        self.assertNotIn("PASS", text)
        self.assertEqual(probes, 0)


if __name__ == "__main__":
    unittest.main()
