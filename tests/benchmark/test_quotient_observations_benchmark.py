#!/usr/bin/env python3
"""Fail closed on incomplete, duplicated or corrupt paired timing matrices."""
import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "quotient_pricing", ROOT / "scripts/benchmark_quotient_observations.py")
PRICING = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PRICING)


def matrix(labels=PRICING.LABELS):
    return "\n".join(f"{r}\t{label}\t{1000 + r}" for r in range(3) for label in labels)


class PairedSamples(unittest.TestCase):
    def test_complete_exact_rounds(self):
        samples = PRICING.parse_samples(matrix(), 3)
        self.assertEqual(set(samples), set(PRICING.LABELS))
        self.assertTrue(all(set(rows) == {0, 1, 2} for rows in samples.values()))

    def test_icx_must_have_every_pair(self):
        labels = (*PRICING.LABELS, "icx")
        self.assertIn("icx", PRICING.parse_samples(matrix(labels), 3, labels))
        with self.assertRaises(ValueError):
            PRICING.parse_samples(matrix(), 3, labels)

    def test_corrupt_matrices_refuse(self):
        good = matrix()
        corrupt = [
            "\n".join(good.splitlines()[1:]),
            good + "\n0\tbaseline\t1000",
            good.replace("0\tbaseline\t1000", "3\tbaseline\t1000"),
            good.replace("0\tbaseline\t1000", "0\tother\t1000"),
            good.replace("0\tbaseline\t1000", "0\tbaseline\t0"),
            good.replace("0\tbaseline\t1000", "0\tbaseline\t-1"),
            good.replace("0\tbaseline\t1000", "0\tbaseline\tNaN"),
        ]
        for text in corrupt:
            with self.subTest(text=text), self.assertRaises(ValueError):
                PRICING.parse_samples(text, 3)


if __name__ == "__main__":
    unittest.main()
