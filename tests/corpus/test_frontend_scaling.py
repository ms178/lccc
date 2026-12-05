#!/usr/bin/env python3
"""Offline controls for the exact-trio frontend measurement gate."""
import contextlib
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tests/regression'))
import check_frontend_scaling as harness


class FrontendScalingTests(unittest.TestCase):
    def test_generated_sizes_and_distinct_shapes(self):
        for kind, token in [('and', '&&'), ('or', '||')]:
            for size in harness.SIZES:
                text = harness.source(kind, size)
                self.assertEqual(text.count(token), size - 1)
                self.assertEqual(text.count('(x>'), size)
                self.assertIn(f'(x>{size - 1})', text)
        for kind, size in [('unknown', 64), ('and', 0), ('or', 1000000)]:
            with self.assertRaises(ValueError):
                harness.source(kind, size)

    def test_statistics_preserve_samples_and_spread(self):
        samples = [1., 2., 3., 4., 10.]
        self.assertEqual(harness.statistics_for(samples),
                         {'seconds': samples, 'median': 3., 'min': 1., 'max': 10., 'mad': 1.})
        for samples in ([], [0.], [-1.], [float('nan')], [float('inf')]):
            with self.assertRaises(ValueError):
                harness.statistics_for(samples)

    def test_preflight_failure_precedes_compilation_and_report_creation(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'report.json'
            with patch.object(sys, 'argv', ['scaling', '--output', str(output)]), \
                    patch.object(harness, 'require_timing_oracles', side_effect=ValueError('wrong exact trio')) as preflight, \
                    patch.object(harness, 'run') as run, contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    harness.main()
            self.assertEqual(error.exception.code, 2)
            preflight.assert_called_once()
            self.assertFalse(preflight.call_args.args[0].skip_performance)
            self.assertFalse(preflight.call_args.args[0].skip_oracles)
            run.assert_not_called()
            self.assertFalse(output.exists())

    def test_process_failures_warnings_and_unexpected_output_are_not_timed_as_passes(self):
        for code, stdout, stderr in [(1, '', ''), (-11, '', ''), (0, 'wrong', ''), (0, '', 'warning')]:
            with patch.object(harness.subprocess, 'run', return_value=subprocess.CompletedProcess(['cc'], code, stdout, stderr)):
                with self.assertRaises(RuntimeError):
                    harness.run(['cc'], {})
        with patch.object(harness.subprocess, 'run', side_effect=subprocess.TimeoutExpired(['cc'], 45)):
            with self.assertRaises(subprocess.TimeoutExpired):
                harness.run(['cc'], {})

    def test_runtime_counterexample_is_independent_of_compiler_diagnostics(self):
        text = harness.runtime_source()
        self.assertIn('{-2, 0, 0, 0}', text)
        self.assertIn('{0, 1, 0, 1}', text)
        self.assertIn('{2147483647, 1, 0, 1}', text)
        self.assertIn('{-2147483648, 0, 0, 0}', text)

    def test_workflow_and_local_use_exact_provisioned_trio(self):
        # The compiler-free gate is discovered by CI; the measurement itself
        # stays in the lane which authenticates/provisions all three oracles.
        for file in (ROOT / '.github/workflows/ipa-lrs.yml', ROOT / 'scripts/ci_local.sh'):
            text = file.read_text()
            self.assertIn('tests/regression/check_frontend_scaling.py', text)
            block = text.split('tests/regression/check_frontend_scaling.py', 1)[1].split('\n', 6)
            self.assertIn('--clang "$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang"', '\n'.join(block))
            self.assertIn('--icx "$LCCC_ICX_BIN"' if file.suffix == '.yml' else '--icx "$icx"', '\n'.join(block))
            self.assertIn('--reps 9', '\n'.join(block))


if __name__ == '__main__':
    unittest.main()
