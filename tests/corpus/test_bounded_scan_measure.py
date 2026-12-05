"""The scan timing harness must reject wrong values and dirty compiler runs."""
from pathlib import Path
import sys
import json
import tempfile
import subprocess
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'benchmark'))
import measure_bounded_scan as scan


class BoundedScanMeasureTests(unittest.TestCase):
    def test_linked_guard_is_not_a_standalone_corpus_program(self):
        from tests.regression import run_regression, check_zlib_compare256
        self.assertTrue(scan.GUARD.is_file())
        self.assertEqual(scan.GUARD, check_zlib_compare256.GUARDS)
        standalone = {case.source for case in run_regression.discover([scan.ROOT / 'tests/regression'])}
        self.assertNotIn(scan.GUARD, standalone)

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

    def test_icx_link_supplies_vendor_runtime_without_rebuilding_the_driver(self):
        compilers = {'gcc': '/gcc/bin/gcc-16', 'icx': '/intel/bin/icx'}
        for arm in ('candidate', 'baseline', 'gcc', 'clang', 'icx', 'factor8', 'shared_exit'):
            expected = compilers['icx' if arm == 'icx' else 'gcc']
            with self.subTest(arm=arm), patch.object(scan, 'checked') as checked:
                self.assertEqual(scan.link_executable(arm, compilers, 'kernel.o',
                                                      'shared-gcc-driver.o', 'program', {}), expected)
                checked.assert_called_once_with([expected, '-no-pie', 'kernel.o',
                                                 'shared-gcc-driver.o', '-o', 'program'], {})

    def test_clean_environment_preserves_private_runtime_not_experiments(self):
        source = {'PATH': '/tools', 'LD_LIBRARY_PATH': '/gcc/lib64',
                  'LCCC_SYSROOT': '/reviewed/runtime', 'CCC_DISABLE_PASSES': 'early_exit_unroll',
                  'CCC_EARLY_EXIT_UNROLL_FACTOR': '8', 'LCCC_FORCE_SSE2': '1',
                  'LCCC_PGO_USE': '/stale/profile', 'CCC_VERIFY_IR': 'off'}
        env = scan.measurement_env(source)
        self.assertEqual(env, {'PATH': '/tools', 'LD_LIBRARY_PATH': '/gcc/lib64',
                               'LCCC_SYSROOT': '/reviewed/runtime',
                               'CCC_VERIFY_IR': 'abort', 'CCC_VERIFY_REGALLOC': '1'})
        self.assertIn('CCC_DISABLE_PASSES', source)

    def test_failed_run_keeps_an_incomplete_record_and_reraises(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'nested' / 'failure.json'
            record = {'complete': False, 'active_arm': 'icx', 'objects': {}}
            with self.assertRaisesRegex(RuntimeError, 'bad checksum'):
                with scan.saved_record(path, record):
                    raise RuntimeError('bad checksum')
            saved = json.loads(path.read_text())
            self.assertFalse(saved['complete'])
            self.assertEqual(saved['active_arm'], 'icx')
            self.assertEqual(saved['failure'], 'RuntimeError: bad checksum')

    def test_summary_preserves_samples_and_reports_dispersion(self):
        samples = [1, 2, 3, 4, 5]
        result = scan.summary(samples)
        self.assertEqual(result['median'], 3)
        self.assertEqual(result['samples'], samples)
        self.assertEqual(result['relative_mad'], 1 / 3)


class PointerIvShapeTests(unittest.TestCase):
    def test_each_unrolled_pair_shares_its_index_not_every_iteration(self):
        from tests.regression.lib.ptr_iv_shape import require_indexed_pairs
        body = '\n'.join(f'    movq (%{base}, %{index}), %rax'
                         for index in ('rdx', 'r8', 'r9', 'r10')
                         for base in ('rdi', 'rsi'))
        require_indexed_pairs(body, 4)
        mutants = [body.replace('%rsi, %r8', '%rsi, %r11'),
                   body.replace('%rsi', '%rdi'),
                   body.replace('(%rdi, %r8)', '8(%rdi, %r8)'),
                   body.replace('(%rdi, %r8)', '(%rdi)'),
                   body + '\n    leaq 32(%rdi), %rdi',
                   body + '\n    addl $32, %edi',
                   body.rsplit('\n', 1)[0], '']
        for mutant in mutants:
            with self.subTest(mutant=mutant), self.assertRaises(ValueError):
                require_indexed_pairs(mutant, 4)

    def test_missing_or_truncated_function_is_not_a_shape(self):
        from tests.regression.lib.ptr_iv_shape import function_body
        body = 'compare256_64:\n    ret\n.size compare256_64, .-compare256_64'
        self.assertEqual(function_body(body), body)
        for mutant in ('', body.split('.size')[0], body.replace('compare256_64', 'other')):
            with self.subTest(mutant=mutant), self.assertRaises(ValueError):
                function_body(mutant)


if __name__ == '__main__':
    unittest.main()
