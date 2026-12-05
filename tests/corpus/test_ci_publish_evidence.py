#!/usr/bin/env python3
import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import random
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

    def test_empty_report_is_still_one_checkable_payload(self):
        lines = m.encode({}, 'EMPTY')
        self.assertEqual(len(lines), 1)
        row = json.loads(lines[0].removeprefix('::notice::EVIDENCE '))
        self.assertEqual(zlib.decompress(base64.b64decode(row['data'])), b'{}')


if __name__ == '__main__':
    unittest.main()
