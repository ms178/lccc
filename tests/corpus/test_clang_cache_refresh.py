"""The incremental publisher must preserve reviewed non-Clang payloads exactly."""
import copy
import hashlib
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))
import refresh_clang_toolchain_cache as refresh


class ClangCacheRefreshTests(unittest.TestCase):
    def test_only_previous_clang_parts_are_removed(self):
        cache = {'tools': {'clang': {'file': 'clang-old.tar.xz', 'version': 'old'},
                           'gcc': {'file': 'gcc.tar.xz', 'sha256': 'reviewed'}},
                 'priority': ['gcc', 'clang']}
        entries = {'clang-old.tar.xz.part00': 'old0', 'clang-old.tar.xz.part01': 'old1',
                   'gcc.tar.xz.part00': 'keep', 'CACHE.json.part00': 'metadata'}
        original = copy.deepcopy(cache)
        new, tree = refresh.replacement(cache, entries, 'new')
        self.assertEqual(tree, {'gcc.tar.xz.part00': 'keep', 'CACHE.json.part00': 'metadata'})
        self.assertEqual(new, cache)
        new['tools']['clang']['version'] = 'new'
        self.assertEqual(cache, original)
        self.assertEqual(len(entries), 4)

    def test_same_version_cannot_publish_a_redundant_tag(self):
        with self.assertRaisesRegex(ValueError, 'redundant'):
            refresh.replacement({'tools': {'clang': {'file': 'c', 'version': 'same'}}}, {}, 'same')

    def test_locked_tree_checks_refs_digest_and_full_tool_metadata(self):
        lock = json.loads((refresh.ROOT / 'engineering/toolchains/agent-cache-lock.json').read_text())
        raw_cache = {k: v for k, v in lock.items()
                     if k not in ('tag_sha', 'commit_sha', 'tree_sha', 'cache_json_sha256')}
        raw = (json.dumps(raw_cache, indent=2, sort_keys=True) + '\n').encode()
        lock['cache_json_sha256'] = hashlib.sha256(raw).hexdigest()
        responses = [b'', *(lock[k].encode() for k in ('tag_sha', 'commit_sha', 'tree_sha')),
                     raw, b'100644 blob abcd\tCACHE.json.part00\0']
        with patch.object(refresh, 'git', side_effect=responses):
            cache, entries = refresh.locked_tree(lock)
            self.assertEqual(cache, raw_cache)
            self.assertEqual(entries, {'CACHE.json.part00': '100644 blob abcd'})
        for index in (1, 2, 3, 4):
            corrupt = list(responses)
            corrupt[index] = b'changed'
            with self.subTest(index=index), patch.object(refresh, 'git', side_effect=corrupt):
                with self.assertRaises(ValueError):
                    refresh.locked_tree(lock)
        inconsistent = copy.deepcopy(lock)
        inconsistent['tools']['clang']['version'] = 'wrong'
        with patch.object(refresh, 'git', side_effect=responses), self.assertRaisesRegex(ValueError, 'tools'):
            refresh.locked_tree(inconsistent)


if __name__ == '__main__':
    unittest.main()
