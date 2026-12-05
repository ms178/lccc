#!/usr/bin/env python3
"""Negative controls for the library-fold native measurement harness itself."""
import contextlib
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'regression'))
import measure_library_fold as m
import check_library_fold as correctness


class LibraryMeasureTests(unittest.TestCase):
    def test_correctness_command_requires_exact_stdout_and_no_diagnostics(self):
        from subprocess import CompletedProcess
        for status, stdout, stderr, expected, passes in [
            (0, '', '', '', True),
            (0, 'OK 0\n', '', 'OK 0\n', True),
            (0, 'FAIL\n', '', 'OK 0\n', False),
            (0, '', '', 'OK 0\n', False),
            (0, 'OK 0\nextra\n', '', 'OK 0\n', False),
            (0, 'OK 0\n', 'warning\n', 'OK 0\n', False),
            (1, 'OK 0\n', '', 'OK 0\n', False),
            (0, 'unexpected output\n', '', '', False),
        ]:
            with self.subTest(status=status, stdout=stdout, stderr=stderr, expected=expected), \
                 patch.object(correctness.subprocess, 'run', return_value=CompletedProcess([], status, stdout, stderr)):
                if passes:
                    self.assertEqual(correctness.checked(['unused'], expected_stdout=expected).stdout, expected)
                else:
                    with self.assertRaises(RuntimeError):
                        correctness.checked(['unused'], expected_stdout=expected)

    def test_every_oracle_runs_the_host_interactions_with_exact_output(self):
        arms = [(role, 'compiler-' + role, {'ARM': role})
                for role in ['candidate', 'disabled', 'gcc', 'clang', 'icx']]
        commands = []
        def fake_run(command, env, output=False):
            commands.append((command, env))
            if output:
                name = str(command[0])
                return ('OK long double image\n' if 'long_double' in name else 'OK 0\n'), 1
            return '', 1
        with patch.object(m, 'run', side_effect=fake_run), patch.object(m, 'sha', return_value='digest'):
            rows = m.validate_interactions(Path('/unused'), arms, {})
        self.assertEqual(len(rows), 80)
        self.assertEqual({row['role'] for row in rows}, {arm[0] for arm in arms})
        self.assertEqual(len(commands), 160)
        self.assertTrue(all(row['passed'] and '-Werror' in row['flags'] for row in rows))
        self.assertTrue(all(row['environment'] == {'ARM': row['role']} for row in rows))

    def test_interaction_wrong_success_output_and_process_failure_are_refused(self):
        for response in ['FAIL long double image\n', '', 'OK long double image\nextra\n']:
            with self.subTest(response=response), \
                 patch.object(m, 'run', return_value=(response, 1)), \
                 patch.object(m, 'sha', return_value='digest'), self.assertRaises(ValueError):
                m.validate_interactions(Path('/unused'), [('candidate', 'unused', {})], {})
        with patch.object(m, 'run', side_effect=RuntimeError('compiler warning')), self.assertRaises(RuntimeError):
            m.validate_interactions(Path('/unused'), [('candidate', 'unused', {})], {})

    def test_effect_representatives_are_unique_and_cover_all_rules(self):
        representatives = m.representatives()
        self.assertEqual(len(representatives), len({c.effect for c in m.CASES}))
        self.assertEqual({c.effect for c in representatives}, {c.effect for c in m.CASES})
        self.assertNotIn('zero_string_copy', {c.name for c in representatives})
        self.assertIn('zero_string_endcopy', {c.name for c in representatives})

    def test_warning_free_bound_variant_keeps_the_exact_buffer_contract(self):
        cases = [c for c in m.representatives() if c.name == 'bounded_string_format']
        self.assertEqual(len(cases), 1)
        self.assertIn('snprintf(p,6,', cases[0].body)
        self.assertEqual(cases[0].writes, ('104', '101', '108', '108', '111', '0'))
        self.assertIn('unsigned char bytes[32]', m.driver_source(cases))

    def test_kernel_source_uses_real_stdio_types_and_equivalent_pointer_syntax(self):
        source = m.kernel_source(m.representatives())
        self.assertIn('#include <stdio.h>', source)
        self.assertNotIn('extern size_t fread(', source)
        self.assertNotIn('"abcdef"+2', source)
        self.assertIn('&"abcdef"[2]', source)

    def test_character_expression_is_not_textually_corrupted(self):
        source = m.driver_source(m.representatives())
        self.assertNotIn('255har', source)
        self.assertIn('lf_character_format,1,{255,0,', source)

    def test_invalid_or_empty_timings_are_refused(self):
        for values in [[], [0], [-1], [float('nan')], [float('inf')]]:
            with self.subTest(values=values), self.assertRaises(ValueError):
                m.summary(values)

    def test_summary_keeps_every_sample_and_dispersion(self):
        result = m.summary([1, 2, 3, 4, 100])
        self.assertEqual(result['samples'], [1, 2, 3, 4, 100])
        self.assertEqual((result['median'], result['mad'], result['minimum'], result['maximum']), (3, 1, 1, 100))

    def test_sign_test_is_paired_and_does_not_call_ties_significant(self):
        self.assertEqual(m.sign_test([1] * 9, [2] * 9), 1 / 256)
        self.assertEqual(m.sign_test([1] * 9, [1] * 9), 1)
        for a, b in [([], []), ([1], [2, 3])]:
            with self.assertRaises(ValueError):
                m.sign_test(a, b)

    def test_bad_checksum_duration_and_malformed_output_fail(self):
        case = next(c for c in m.CASES if c.expected == 1)
        for text in ['0 10 5\n', '20 11 5\n', '20 10 5', 'NaN 10 5\n', 'noise\n20 10 5\n']:
            with self.subTest(text=text), patch.object(m, 'run', return_value=(text, 1)), self.assertRaises(ValueError):
                m.sample('unused', 0, 10, {}, case)
        with patch.object(m, 'run', return_value=('200 10 5\n', 1)):
            self.assertEqual(m.sample('unused', 0, 10, {}, case), (20, 10, 5))

    def test_process_failure_is_not_a_timing_sample(self):
        class Failed:
            returncode = 7
            stdout = '20 10 5\n'
            stderr = ''
        with patch.object(m.subprocess, 'run', return_value=Failed()), self.assertRaises(RuntimeError):
            m.run(['unused'], {})

    def test_missing_exact_oracle_writes_incomplete_failure_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'receipt.json'
            with patch.object(sys, 'argv', ['measure', '--json', str(path)]), \
                 patch.object(m, 'require_timing_oracles', side_effect=ValueError('missing exact ICX')), \
                 contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(m.main(), 1)
            result = json.loads(path.read_text())
            self.assertFalse(result['complete'])
            self.assertEqual(result['mode'], 'exact-trio')
            self.assertEqual(result['effects'], [])
            self.assertEqual(result['failures'], ['missing exact ICX'])


if __name__ == '__main__':
    unittest.main()
