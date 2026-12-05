"""The sanitizer-only oracle must not loop through a GCC PATH alias or hide errors."""
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sanitizer_tools as tools

FLAGS = ('-fsanitize=address,undefined', '-Werror')


def result(code=0, stderr='', stdout=''):
    return subprocess.CompletedProcess([], code, stdout, stderr)


class SanitizerSelectionTests(unittest.TestCase):
    def setUp(self):
        tools._select.cache_clear()

    def test_missing_runtime_not_runtime_bug(self):
        for text in ('ld: cannot find libasan_preinit.o: No such file',
                     'ld: cannot find -lubsan',
                     'clang: error: no such file: libclang_rt.asan.a'):
            self.assertTrue(tools.is_runtime_missing(text), text)
        for text in ('runtime error: signed overflow in libubsan.so',
                     'AddressSanitizer: heap-buffer-overflow in libasan.so',
                     'error: unknown type name', 'undefined reference to __asan_version_mismatch_check'):
            self.assertFalse(tools.is_runtime_missing(text), text)

    def test_gcc_alias_can_use_explicit_pinned_fixture_compiler(self):
        with patch.dict(tools.os.environ, {'LCCC_SANITIZER_CC': '/pinned/clang-23'}), \
             patch.object(tools.subprocess, 'run', side_effect=[
                 result(1, 'ld: cannot find -lasan'), result(),
                 result(stdout='clang version 23.1.7\n')]) as run:
            self.assertEqual(tools.sanitizer_compiler('gcc', FLAGS), '/pinned/clang-23')
            self.assertEqual([call.args[0][0] for call in run.call_args_list],
                             ['gcc', '/pinned/clang-23', '/pinned/clang-23'])

    def test_source_errors_and_broken_driver_never_switch(self):
        for response in (result(1, 'error: unknown type name'), FileNotFoundError('compiler absent')):
            tools._select.cache_clear()
            with self.subTest(response=response), \
                 patch.object(tools.subprocess, 'run', side_effect=[response]) as run:
                self.assertEqual(tools.sanitizer_compiler('broken-cc', FLAGS), 'broken-cc')
                self.assertEqual(run.call_count, 1)

    def test_working_primary_and_non_sanitized_builds_stay_primary(self):
        with patch.object(tools.subprocess, 'run', return_value=result()) as run:
            self.assertEqual(tools.sanitizer_compiler('gcc-16', FLAGS), 'gcc-16')
            self.assertEqual(tools.sanitizer_compiler('gcc-16', ('-O2',)), 'gcc-16')
            self.assertEqual(run.call_count, 1)

    def test_failed_or_warning_emitting_fallback_is_not_success(self):
        for response in (result(1, 'missing runtime'), result(0, 'warning: not clean')):
            tools._select.cache_clear()
            with self.subTest(response=response), \
                 patch.object(tools.subprocess, 'run', side_effect=[
                     result(1, 'ld: cannot find -lasan'), response]):
                self.assertEqual(tools.sanitizer_compiler('gcc-16', FLAGS), 'gcc-16')

    def test_fallback_choice_is_part_of_cache_identity(self):
        with patch.object(tools.subprocess, 'run', side_effect=[
                result(1, 'ld: cannot find -lasan'), result(), result(stdout='clang version 23.1.7\n'),
                result(1, 'ld: cannot find -lasan'), result(), result(stdout='clang version 23.1.7\n')]) as run:
            for fallback in ('/first/clang', '/second/clang'):
                with patch.dict(tools.os.environ, {'LCCC_SANITIZER_CC': fallback}):
                    self.assertEqual(tools.sanitizer_compiler('gcc-16', FLAGS), fallback)
            self.assertEqual(run.call_count, 6)

    def test_probes_use_isolated_temporary_paths(self):
        with patch.object(tools.subprocess, 'run', return_value=result()) as run:
            for cc in ('gcc-16', 'clang-23'):
                tools.sanitizer_compiler(cc, FLAGS)
            sources = [Path(call.args[0][-3]) for call in run.call_args_list]
            self.assertNotEqual(sources[0].parent, sources[1].parent)
            self.assertFalse(any(source.exists() for source in sources))


if __name__ == '__main__':
    unittest.main()
