#!/usr/bin/env python3
import base64
import contextlib
import hashlib
import io
import importlib.util
import json
from pathlib import Path
import random
import tempfile
import unittest
import zlib

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('ci_publish_evidence', ROOT / 'scripts/ci_publish_evidence.py')
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)


class EvidenceTransportTests(unittest.TestCase):
    def test_lossless_shuffled_round_trip_preserves_all_samples(self):
        rng = random.Random(12)
        report = {'samples': [rng.random() for _ in range(3500)], 'text': 'percent% and newline\n'}
        lines = m.encode(report, 'TEST', 0, 2) + m.encode(report, 'TEST', 1, 2)
        rng.shuffle(lines)
        rows = [json.loads(line.removeprefix('::notice::EVIDENCE ')) for line in lines]
        self.assertEqual({x['chunk'] for x in rows}, set(range(rows[0]['chunks'])))
        payload = ''.join(row['data'] for row in sorted(rows, key=lambda row: row['chunk']))
        raw = zlib.decompress(base64.b64decode(payload))
        self.assertEqual(json.loads(raw), report)
        self.assertTrue(all(row['sha256'] == hashlib.sha256(raw).hexdigest() for row in rows))
        self.assertTrue(all(len(line) < 4000 for line in lines))
        self.assertTrue(all(sum(r['part'] == part for r in rows) <= 10 for part in [0, 1]))

    def test_invalid_part_label_and_nonfinite_data_fail(self):
        for label, part, parts in [('bad\nlabel', 0, 1), ('TEST', -1, 2), ('TEST', 2, 2), ('TEST', 0, 0)]:
            with self.subTest(label=label, part=part, parts=parts), self.assertRaises(ValueError):
                m.encode({}, label, part, parts)
        with self.assertRaises(ValueError):
            m.encode({'sample': float('nan')}, 'TEST')

    def test_oversized_receipts_are_refused_not_truncated(self):
        rng = random.Random(3)
        report = {'samples': [rng.random() for _ in range(10000)]}
        with self.assertRaises(ValueError):
            m.encode(report, 'TEST')

    def test_job_budget_counts_every_report_even_when_each_step_fits(self):
        # All publications fit individually. A job used to silently lose its
        # 51st annotation, despite each of its four receipt steps succeeding.
        reports = [{}, {}]
        self.assertEqual(m.check_budget(reports, 2, 48),
                         {'receipt_chunks': [1, 1], 'reserved_notices': 48,
                          'total': 50, 'limit': 50})
        with self.assertRaisesRegex(ValueError, 'fifty annotations per job'):
            m.check_budget(reports, 2, 49)
        self.assertEqual(len(m.encode({}, 'FIRST', 0, 2)), 1)

    def test_job_budget_still_enforces_each_step_and_keeps_all_chunks(self):
        rng = random.Random(32)
        report = {'samples': [rng.random() for _ in range(10000)]}
        with self.assertRaisesRegex(ValueError, 'ten notices per step'):
            m.check_budget([report], 1, 0)
        budget = m.check_budget([report], 4, 12)
        lines = [line for part in range(4) for line in m.encode(report, 'ALL', part, 4)]
        self.assertEqual(budget['receipt_chunks'], [len(lines)])
        self.assertEqual(budget['total'], len(lines) + 12)
        self.assertLessEqual(budget['total'], 50)

    def test_invalid_job_budgets_and_nonfinite_data_fail(self):
        for reports, parts, reserve in [([], 2, 0), ([{}], 0, 0),
                                        ([{}], 2, -1), ([{}], 2, 51)]:
            with self.subTest(parts=parts, reserve=reserve), self.assertRaises(ValueError):
                m.check_budget(reports, parts, reserve)
        with self.assertRaises(ValueError):
            m.check_budget([{'sample': float('inf')}], 2, 0)

    def test_budget_cli_emits_no_annotation_and_refuses_truncating_job(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'report.json'
            path.write_text('{}')
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(m.main([str(path), str(path), '--check-budget',
                                         '--parts', '2', '--reserved-notices', '48']), 0)
            self.assertNotIn('::notice::', output.getvalue())
            output = io.StringIO()
            with contextlib.redirect_stdout(output), self.assertRaises(ValueError):
                m.main([str(path), str(path), '--check-budget',
                        '--parts', '2', '--reserved-notices', '49'])
            self.assertEqual(output.getvalue(), '')
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                self.assertEqual(m.main([str(path), '--label', 'ONE']), 0)
            self.assertEqual(output.getvalue().strip(), m.encode({}, 'ONE')[0])

    def test_publication_and_budget_arguments_cannot_be_confused(self):
        for args in [['a', 'b', '--label', 'T'], ['a'],
                     ['a', '--label', 'T', '--reserved-notices', '1'],
                     ['a', '--check-budget', '--label', 'T'],
                     ['a', '--check-budget', '--part', '1']]:
            with self.subTest(args=args), contextlib.redirect_stderr(io.StringIO()), \
                 self.assertRaises(SystemExit) as exit_status:
                m.main(args)
            self.assertEqual(exit_status.exception.code, 2)

    def test_empty_report_is_still_one_checkable_payload(self):
        lines = m.encode({}, 'EMPTY')
        self.assertEqual(len(lines), 1)
        row = json.loads(lines[0].removeprefix('::notice::EVIDENCE '))
        self.assertEqual(zlib.decompress(base64.b64decode(row['data'])), b'{}')


if __name__ == '__main__':
    unittest.main()
