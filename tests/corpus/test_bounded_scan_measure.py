"""The scan timing harness must reject wrong values and dirty compiler runs."""
from pathlib import Path
import sys
import subprocess
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'benchmark'))
import measure_bounded_scan as scan


class BoundedScanMeasureTests(unittest.TestCase):
    def test_sample_checks_every_distribution_checksum_and_call_count(self):
        sums = [sum(c + c % 8 for c in range(64)),
                sum(c + 248 + c % 8 for c in range(64)),
                sum(c + 256 for c in range(64)),
                sum(c + ((c * 73) % 256 if c != 63 else 256) for c in range(64))]
        for mode, total in enumerate(sums):
            with self.subTest(mode=mode):
                self.assertEqual(scan.parse_sample(f'640 128 {2 * total}', mode, 2), 5)
                for text in [f'640 128 {2 * total + 1}', f'640 64 {2 * total}',
                             f'0 128 {2 * total}', f'-1 128 {2 * total}', '640 128']:
                    with self.assertRaises(ValueError):
                        scan.parse_sample(text, mode, 2)

    def test_success_with_warning_is_not_accepted(self):
        for code, stderr in [(0, b'warning'), (1, b''), (-11, b'')]:
            with patch.object(scan.subprocess, 'run', return_value=subprocess.CompletedProcess([], code, b'', stderr)):
                with self.assertRaises(RuntimeError):
                    scan.checked(['compiler'], {})

    def test_summary_preserves_samples_and_reports_dispersion(self):
        samples = [1, 2, 3, 4, 5]
        result = scan.summary(samples)
        self.assertEqual(result['median'], 3)
        self.assertEqual(result['samples'], samples)
        self.assertEqual(result['relative_mad'], 1 / 3)


if __name__ == '__main__':
    unittest.main()
