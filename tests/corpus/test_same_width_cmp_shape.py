#!/usr/bin/env python3
"""Code shape of a same-width reinterpretation under a compare.

`(int8_t)byte < -64` is a signed compare of the byte's own eight bits. The
simplifier strips the same-width cast so the backend emits `cmpb $-64, %dil`
and no `movsbl` whose only reader is that compare (the `utf8_tgt` residual in
`tests/llvm-missed-optimizations`). Two shapes pin both sides of the rule:

1. The compare-only shape has no sign extension at all.
2. When the cast is ALSO read by a value that escapes, the cast stays live and
   the sign extension must still be emitted: stripping it there would be a
   miscompile of the escaping value, and the test catches it.

Correctness of every predicate on every bit pattern is the runtime fixture
`tests/regression/same_width_cmp_strip.c`; this module pins only the shape.
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
LCCC = Path(os.environ.get("LCCC", REPO / "target/fastbuild/lccc"))

SOURCE = r"""
#include <stdint.h>
__attribute__((noinline)) int utf8_tgt(uint8_t byte) {
    if ((int8_t)byte < -64) return byte & 63;
    return 0;
}
__attribute__((noinline)) int64_t live_cast(uint8_t b) {
    int8_t s = (int8_t)b;
    return (s < -64 ? 1 : 0) + (int64_t)s * 3;
}
"""


def function_body(asm: str, name: str) -> str:
    match = re.search(
        rf"^{re.escape(name)}:\n(.*?)^\.size {re.escape(name)},",
        asm,
        re.S | re.M,
    )
    if match is None:
        raise AssertionError(f"{name} missing from the emitted assembly")
    return match.group(1)


@unittest.skipUnless(LCCC.is_file(), "built LCCC required")
class SameWidthCompareShape(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory()
        tmp = Path(cls._tmp.name)
        src = tmp / "shape.c"
        src.write_text(SOURCE)
        asm = tmp / "shape.s"
        proc = subprocess.run(
            [
                str(LCCC),
                "-O2",
                "-march=x86-64-v3",
                "-fwrapv",
                "-S",
                "-o",
                str(asm),
                str(src),
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        if proc.returncode != 0:
            raise AssertionError(proc.stderr)
        cls.asm = asm.read_text()

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def test_compare_only_byte_has_no_sign_extension(self) -> None:
        body = function_body(self.asm, "utf8_tgt")
        self.assertRegex(body, r"(?m)^\s*cmpb\s+\$-64,\s*%[a-z0-9]+\s*$")
        self.assertNotRegex(
            body,
            r"(?m)^\s*(movs[bw][lqw]|movsx[dq]?|cltq|movsbq|movsbl)\b",
            "the same-width cast was not stripped: a sign extension remains",
        )

    def test_live_cast_keeps_its_sign_extension(self) -> None:
        body = function_body(self.asm, "live_cast")
        self.assertRegex(
            body,
            r"(?m)^\s*(movsbq|movsbl|movsx)\b",
            "the cast escapes into the result but its extension was removed",
        )


if __name__ == "__main__":
    unittest.main()
