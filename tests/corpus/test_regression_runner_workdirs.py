"""Every test of a regression run has a directory of its own.

tests/regression/run_regression.py builds and runs each program in a
directory under one temporary root.  The directory was named after the
test, and three programs of tests/benchmark/programs carry the name of a
different program in tests/regression: both were built to one path, and a
`--filter` that selected the pair ran them side by side, where the compiler
could not write the binary the other test was executing ("Text file busy").
"""
import importlib.util
import pathlib
import sys
import unittest

_REPO = pathlib.Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location(
    "run_regression_workdirs", _REPO / "tests" / "regression" / "run_regression.py")
rr = importlib.util.module_from_spec(_spec)
sys.modules["run_regression_workdirs"] = rr
_spec.loader.exec_module(rr)


class WorkDirectories(unittest.TestCase):
    def test_two_tests_of_one_name_get_two_directories(self):
        root = pathlib.Path("/nonexistent/root")
        first = rr.work_directory(root, 0, "llvm_scalar_facts")
        second = rr.work_directory(root, 1, "llvm_scalar_facts")
        self.assertNotEqual(first, second)
        self.assertEqual(first.parent, root)
        self.assertEqual(second.parent, root)

    def test_the_name_stays_readable_in_the_path(self):
        self.assertTrue(
            rr.work_directory(pathlib.Path("/r"), 7, "abc").name.endswith(".abc"))

    def test_no_two_tests_of_the_default_corpus_share_a_directory(self):
        tests = rr.discover([rr.HERE, _REPO / "tests" / "benchmark" / "programs"])
        self.assertGreater(len(tests), 1000)
        root = pathlib.Path("/nonexistent/root")
        directories = {rr.work_directory(root, index, test.name)
                       for index, test in enumerate(tests)}
        self.assertEqual(len(directories), len(tests))


if __name__ == "__main__":
    unittest.main()
