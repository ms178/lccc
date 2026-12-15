"""Contract tests for ``scripts/ld_bench.py``.

The link-time benchmark is the only thing in the tree that turns a "lccc-ld
is N ms slower" claim into something a later session can re-run, so its own
contract has to hold without a linker, a corpus or a POSIX host:

* the script must be importable and its CLI must refuse a missing or
  malformed ``--linker`` rather than silently benchmarking nothing,
* a corpus with no objects must be an error, not an empty 0 ms result,
* ``summarize`` must report the minimum and the median of the samples, and
  the timing must come from the *child*, not from the parent's own CPU,
* the round-robin loop must rotate timing positions and give every linker
  the same number of slots, and a linker that fails must abort the run (exit
  1) instead of leaving a half-table that reads like a comparison.

The module is loaded straight off disk so these tests exercise the shipped
script, not a copy of it.
"""
from __future__ import annotations

import importlib.util
import pathlib
import unittest
from unittest import mock

REPO = pathlib.Path(__file__).resolve().parents[2]
BENCH = REPO / "scripts" / "ld_bench.py"

_spec = importlib.util.spec_from_file_location("ld_bench_under_test", BENCH)
ld_bench = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ld_bench)


class CorpusSelectionTests(unittest.TestCase):
    def test_no_objects_is_an_error(self):
        with mock.patch.object(ld_bench.os, "listdir", return_value=["a.c", "b.txt"]):
            with self.assertRaises(SystemExit):
                ld_bench.corpus_objects("/nowhere")

    def test_object_order_is_sorted_and_filtered(self):
        names = ["u10.o", "u2.o", "main.o", "notes.txt", "chain.o"]
        with mock.patch.object(ld_bench.os, "listdir", return_value=names):
            got = ld_bench.corpus_objects("/c")
        # Sorted, `.o` only.  Linker input order is part of what is measured,
        # so the order must be a function of the names, not of readdir.
        self.assertEqual(
            [pathlib.Path(p).name for p in got],
            ["chain.o", "main.o", "u10.o", "u2.o"],
        )


class TimingTests(unittest.TestCase):
    def test_round_robin_rotates_every_linker_through_each_position(self):
        linkers = [("a", "/a"), ("b", "/b"), ("c", "/c")]
        orders = [ld_bench.round_robin_order(linkers, i) for i in range(4)]
        self.assertEqual(
            orders,
            [
                [("a", "/a"), ("b", "/b"), ("c", "/c")],
                [("b", "/b"), ("c", "/c"), ("a", "/a")],
                [("c", "/c"), ("a", "/a"), ("b", "/b")],
                [("a", "/a"), ("b", "/b"), ("c", "/c")],
            ],
        )
        self.assertEqual(ld_bench.round_robin_order([], 0), [])

    def test_summarize_reports_min_and_median(self):
        lo, med = ld_bench.summarize([0.5, 0.1, 0.3])
        self.assertEqual(lo, 0.1)
        self.assertEqual(med, 0.3)

    def test_timed_uses_child_rusage_and_wall_clock(self):
        usage = [(1.0, 0.5), (1.25, 0.75)]
        completed = mock.Mock(returncode=0)
        with mock.patch.object(ld_bench, "_child_times", side_effect=usage), \
                mock.patch.object(ld_bench.subprocess, "run", return_value=completed):
            (cpu, wall), code = ld_bench.timed(["/bin/true"])
        self.assertEqual(code, 0)
        # 0.25 user + 0.25 sys, not the parent's own CPU time.
        self.assertAlmostEqual(cpu, 0.5)
        self.assertGreaterEqual(wall, 0.0)

    def test_timed_never_reports_negative_cpu(self):
        usage = [(2.0, 0.0), (1.0, 0.0)]
        with mock.patch.object(ld_bench, "_child_times", side_effect=usage), \
                mock.patch.object(ld_bench.subprocess, "run",
                                  return_value=mock.Mock(returncode=0)):
            (cpu, _), _ = ld_bench.timed(["/bin/true"])
        self.assertEqual(cpu, 0.0)

    def test_pin_uses_taskset_when_present(self):
        with mock.patch.object(ld_bench.shutil, "which", return_value="/usr/bin/taskset"):
            self.assertEqual(ld_bench.pin(), ["/usr/bin/taskset", "-c", "0"])
        with mock.patch.object(ld_bench.shutil, "which", return_value=None):
            self.assertEqual(ld_bench.pin(), [])


class CommandLineTests(unittest.TestCase):
    def test_requires_at_least_one_linker(self):
        with mock.patch.object(ld_bench, "corpus_objects", return_value=["/c/u0.o"]):
            with self.assertRaises(SystemExit):
                ld_bench.cmd_run(["/c"])

    def test_rejects_malformed_linker_spec(self):
        with mock.patch.object(ld_bench, "corpus_objects", return_value=["/c/u0.o"]):
            with self.assertRaises(SystemExit):
                ld_bench.cmd_run(["/c", "--linker", "just-a-path"])

    def test_rejects_missing_linker_binary(self):
        with mock.patch.object(ld_bench, "corpus_objects", return_value=["/c/u0.o"]), \
                mock.patch.object(ld_bench.os.path, "exists", return_value=False):
            with self.assertRaises(SystemExit):
                ld_bench.cmd_run(["/c", "--linker", "lccc=/no/such/lccc-ld"])

    def test_failing_linker_aborts_the_run(self):
        calls = []

        def fake_run_once(path, objs, out, link_args):
            calls.append(path)
            return (0.01, 0.02), (1 if path == "/bad" else 0)

        with mock.patch.object(ld_bench, "corpus_objects", return_value=["/c/u0.o"]), \
                mock.patch.object(ld_bench.os.path, "exists", return_value=True), \
                mock.patch.object(ld_bench.os, "makedirs"), \
                mock.patch.object(ld_bench, "run_once", side_effect=fake_run_once), \
                mock.patch.object(ld_bench, "hash_file", return_value="deadbeef"), \
                mock.patch("builtins.print"):
            code = ld_bench.cmd_run(
                ["/c", "--linker", "lccc=/good", "--linker", "bad=/bad", "--reps", "3"]
            )
        self.assertEqual(code, 1)
        # Round-robin stops at the first failure: the good linker ran once in
        # the first slot, the bad one once, and no further slots were used.
        self.assertEqual(calls, ["/good", "/bad"])

    def test_success_reports_identical_images_and_rotates_order(self):
        calls = []

        def fake_run_once(path, objs, out, link_args):
            calls.append(path)
            return (0.01, 0.02), 0

        with mock.patch.object(ld_bench, "corpus_objects", return_value=["/c/u0.o"]), \
                mock.patch.object(ld_bench.os.path, "exists", return_value=True), \
                mock.patch.object(ld_bench.os, "makedirs"), \
                mock.patch.object(ld_bench, "run_once", side_effect=fake_run_once), \
                mock.patch.object(ld_bench, "hash_file", return_value="cafe"), \
                mock.patch("builtins.print"):
            code = ld_bench.cmd_run(
                ["/c", "--linker", "a=/x", "--linker", "b=/y", "--reps", "3"]
            )
        self.assertEqual(code, 0)
        self.assertEqual(calls, ["/x", "/y", "/y", "/x", "/x", "/y"])


if __name__ == "__main__":
    unittest.main()
