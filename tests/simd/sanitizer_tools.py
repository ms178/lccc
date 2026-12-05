"""Select a sanitizer-only fixture compiler without changing differential oracles.

The GCC 16.2 slice omits libsanitizer. CI supplies the verified Clang 23.1.7
prefix through LCCC_SANITIZER_CC; a PATH alias named gcc is not an independent
fallback. Only a missing runtime authorizes selection, never a source error.
"""
from functools import lru_cache
import os
from pathlib import Path
import re
import subprocess
import tempfile


def is_runtime_missing(diagnostic: str) -> bool:
    names = ('libasan', 'libubsan', 'libclang_rt.asan', 'libclang_rt.ubsan', '-lasan', '-lubsan')
    return any(any(name in line for name in names)
               and re.search(r'cannot find|no such file|library not found|unable to find', line)
               for line in diagnostic.lower().splitlines())


def sanitizer_compiler(cc: str, flags: tuple) -> str:
    return _select(cc, flags, os.environ.get('LCCC_SANITIZER_CC', 'clang-23'))


@lru_cache(maxsize=16)
def _select(cc: str, flags: tuple, fallback: str) -> str:
    if not any('sanitize' in flag for flag in flags):
        return cc
    with tempfile.TemporaryDirectory(prefix='lccc-sanitizer-probe-') as directory:
        source, output = Path(directory) / 'probe.c', Path(directory) / 'probe'
        source.write_text('int main(void) { return 0; }\n')
        def probe(compiler):
            return subprocess.run([compiler, *flags, str(source), '-o', str(output)],
                                  capture_output=True, text=True, timeout=60)
        try:
            first = probe(cc)
            if first.returncode == 0 or not is_runtime_missing(first.stdout + first.stderr):
                return cc
            if not fallback or fallback == cc:
                return cc
            second = probe(fallback)
            if second.returncode != 0 or second.stderr:
                return cc
            version = subprocess.run([fallback, '--version'], capture_output=True,
                                     text=True, timeout=30, check=True).stdout.splitlines()[0]
            print(f'NOTE sanitizer-only fixture compiler: {fallback} ({version}); '
                  f'differential oracle remains {cc}', flush=True)
            return fallback
        except (OSError, subprocess.SubprocessError, IndexError):
            # The caller runs the original command and reports the real failure.
            return cc
