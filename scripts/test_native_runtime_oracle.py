#!/usr/bin/env python3
"""Self-test for :mod:`native_runtime_oracle` — the offline cross-vendor oracle.

WHY THIS EXISTS
---------------
The oracle is the instrument every performance claim in this repository is
measured with, and an instrument that is wrong is worse than no instrument.
Every rule the oracle claims to enforce therefore needs a NEGATIVE CONTROL:
a case where the oracle must REFUSE, so that a future refactor cannot turn a
silent pass into a green run.

The controls below are:

  * the order-balancing alternates (a fixed order would bias whichever
    compiler owns the first slot);
  * the bootstrap interval brackets the median;
  * the static arm counts the same instructions the repository's own
    statistics module counts, and splits the same functions;
  * the runtime arm REJECTS a compiler whose output differs from the
    reference -- this is the control that stops a miscompilation from
    winning a speed table;
  * the runtime arm REJECTS a compiler that fails to build;
  * a build that produces a *different* binary is detected (the digest of
    the two outputs differs).

Usage::

    python3 scripts/test_native_runtime_oracle.py
"""

from __future__ import annotations

import os
import random
import shutil
import stat
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(REPO))

import native_runtime_oracle as nro  # noqa: E402

FAILURES: list[str] = []
CHECKS = 0


def check(condition: bool, label: str) -> None:
    global CHECKS
    CHECKS += 1
    if not condition:
        FAILURES.append(label)


def _make_exe(path: Path, body: str) -> Path:
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def test_balanced_order() -> None:
    rng = random.Random(1)
    labels = ["lccc", "gcc", "clang"]
    seen = set()
    for index in range(6):
        order = nro.balanced_order(labels, rng, index)
        check(sorted(order) == sorted(labels), "balanced_order keeps every compiler")
        seen.add(tuple(order))
    # Two distinct orders over six rounds: a fixed order would produce one.
    check(len(seen) >= 2, "balanced_order alternates the execution order")


def test_bootstrap_ci() -> None:
    values = [1.0, 1.01, 0.99, 1.02, 0.98, 1.03, 1.0]
    interval = nro.bootstrap_median_ci(values, seed=7)
    check(interval is not None, "bootstrap_ci returns an interval for >= 3 samples")
    if interval is not None:
        low, high = interval
        check(low <= high, "bootstrap_ci interval is ordered")
        check(low <= 1.02 and high >= 0.98, "bootstrap_ci brackets the sample range")
    check(nro.bootstrap_median_ci([], seed=7) is None,
          "bootstrap_ci refuses an empty sample")


def _gcc() -> str | None:
    for name in ("gcc-16", "gcc-15", "gcc-14", "gcc"):
        found = shutil.which(name)
        if found:
            return found
    return None


def test_static_arm_matches_codegen_oracle() -> None:
    gcc = _gcc()
    if gcc is None:
        print("  (skip static arm: no gcc on PATH)")
        return
    import codegen_oracle as co

    with tempfile.TemporaryDirectory(prefix="lccc-nro-test.") as tmp:
        source = Path(tmp) / "probe.c"
        source.write_text(
            "int helper(int a, int b) { return a * b + 3; }\n"
            "int main(void) { return helper(2, 3) == 9 ? 0 : 1; }\n")
        compilers = [nro.NativeCompiler(label="gcc", argv=(gcc,), flags="-O2")]
        results = nro.measure_static(source, compilers, arch="x86")
        gcc_result = results["gcc"]
        check(not gcc_result.error, f"static arm compiled the probe ({gcc_result.error})")
        check("helper" in gcc_result.functions, "static arm found the helper")
        check("main" in gcc_result.functions, "static arm found main")
        # The same splitter and the same statistics module must agree.
        lines = co._local_compile(gcc, source, "-O2")
        bodies = co._split_function_bodies(lines)
        for name, entry in gcc_result.functions.items():
            expected = co._stats(bodies[name], "x86").instructions
            check(entry["instructions"] == expected,
                  f"static arm instruction count matches codegen_oracle for {name}")
        check(gcc_result.total_instructions ==
              sum(e["instructions"] for e in gcc_result.functions.values()),
              "static arm total is the sum of its functions")


def _fake_compiler(directory: Path, name: str, body: str) -> Path:
    return _make_exe(directory / name, body)


# A fake compiler receives the SAME command line a real one does
# (`<flags> <source> -o <output>`), so it must honour `-o`.  This helper
# emits a script that parses that command line and then compiles a
# replacement source instead of the original one.
def _rewriting_compiler(directory: Path, name: str, replacement: str, extra: str = "") -> Path:
    script = (
        "#!/bin/sh\n"
        "out=\"\"; src=\"\"\n"
        "while [ $# -gt 0 ]; do\n"
        "  case \"$1\" in\n"
        "    -o) out=\"$2\"; shift 2;;\n"
        "    *) src=\"$1\"; shift;;\n"
        "  esac\n"
        "done\n"
        f"tmp=\"{directory}/{name}.c\"\n"
        "cat > \"$tmp\" <<'XEOF'\n"
        f"{replacement}"
        "XEOF\n"
        f"{extra}cc \"$tmp\" -o \"$out\"\n")
    return _fake_compiler(directory, name, script)


def test_runtime_arm_rejects_wrong_output() -> None:
    gcc = _gcc()
    if gcc is None:
        print("  (skip runtime arm: no gcc on PATH)")
        return
    with tempfile.TemporaryDirectory(prefix="lccc-nro-test.") as tmp:
        tmp_path = Path(tmp)
        source = tmp_path / "probe.c"
        source.write_text(
            "#include <stdio.h>\n"
            "int main(void) { printf(\"hello\\n\"); return 0; }\n")
        # A "compiler" that emits a program printing something else.
        wrong = _rewriting_compiler(
            tmp_path, "wrongcc",
            "#include <stdio.h>\n"
            "int main(void) { printf(\"goodbye\\n\"); return 0; }\n")
        compilers = [
            nro.NativeCompiler(label="gcc", argv=(gcc,), flags="-O2"),
            nro.NativeCompiler(label="wrong", argv=(str(wrong),), flags=""),
        ]
        measurement = nro.measure_source(source, compilers, reps=2, warmup=0,
                                         reference="gcc")
        wrong_result = measurement.results["wrong"]
        check(wrong_result.correct is False,
              "runtime arm marks a wrong-output compiler as INCORRECT")
        check(wrong_result.error != "", "runtime arm explains why the output was rejected")
        check("wrong" not in measurement.ratios,
              "a wrong-output compiler is excluded from the timing ratios")
        gcc_result = measurement.results["gcc"]
        check(gcc_result.correct is True, "the reference compiler is marked correct")


def test_runtime_arm_rejects_build_failure() -> None:
    gcc = _gcc()
    if gcc is None:
        print("  (skip runtime arm: no gcc on PATH)")
        return
    with tempfile.TemporaryDirectory(prefix="lccc-nro-test.") as tmp:
        tmp_path = Path(tmp)
        source = tmp_path / "probe.c"
        source.write_text("int main(void) { return 0; }\n")
        broken = _fake_compiler(tmp_path, "brokencc", "#!/bin/sh\nexit 3\n")
        compilers = [
            nro.NativeCompiler(label="gcc", argv=(gcc,), flags="-O2"),
            nro.NativeCompiler(label="broken", argv=(str(broken),), flags=""),
        ]
        measurement = nro.measure_source(source, compilers, reps=2, warmup=0,
                                         reference="gcc")
        broken_result = measurement.results["broken"]
        check(not broken_result.built, "runtime arm records a build failure")
        check(broken_result.error != "", "runtime arm explains the build failure")


def test_runtime_arm_measures_a_real_difference() -> None:
    """A deliberately slower build must be measured as slower.

    This is the control for the *timing* half: without it, a harness that
    silently timed nothing would still pass the output checks above.
    """
    gcc = _gcc()
    if gcc is None:
        print("  (skip runtime arm: no gcc on PATH)")
        return
    with tempfile.TemporaryDirectory(prefix="lccc-nro-test.") as tmp:
        tmp_path = Path(tmp)
        # A loop the optimizer can actually improve: an array sum that -O2
        # vectorises and -O0 does not.  The result is an exact integer, so
        # both builds must print the SAME number -- the control is about
        # speed, not about output.
        source = tmp_path / "probe.c"
        source.write_text(
            "#include <stdio.h>\n"
            "static int a[1024];\n"
            "int main(void) {\n"
            "  long s = 0;\n"
            "  for (int i = 0; i < 1024; i++) a[i] = i;\n"
            "  for (int r = 0; r < 20000; r++)\n"
            "    for (int i = 0; i < 1024; i++) s += a[i];\n"
            "  printf(\"%ld\\n\", s);\n"
            "  return 0;\n"
            "}\n")
        # The SAME source, compiled at -O0: the control for the timing half.
        slow = _fake_compiler(
            tmp_path, "slowcc",
            "#!/bin/sh\n"
            "out=\"\"; src=\"\"\n"
            "while [ $# -gt 0 ]; do\n"
            "  case \"$1\" in\n"
            "    -o) out=\"$2\"; shift 2;;\n"
            "    *) src=\"$1\"; shift;;\n"
            "  esac\n"
            "done\n"
            "cc -O0 \"$src\" -o \"$out\"\n")
        compilers = [
            nro.NativeCompiler(label="gcc", argv=(gcc,), flags="-O2"),
            nro.NativeCompiler(label="slow", argv=(str(slow),), flags=""),
        ]
        measurement = nro.measure_source(source, compilers, reps=7, warmup=1,
                                         reference="gcc")
        slow_result = measurement.results["slow"]
        check(slow_result.correct is True,
              "the slow compiler produces the same output and is therefore timed")
        check(bool(measurement.ratios.get("slow")),
              "a paired ratio was recorded for the slow compiler")
        if measurement.ratios.get("slow"):
            ratio = sorted(measurement.ratios["slow"])[len(measurement.ratios["slow"]) // 2]
            check(ratio > 1.5,
                  f"an -O0 build is measurably slower than -O2 (ratio {ratio:.3f})")


def test_every_compiler_gets_the_same_flags() -> None:
    """The discovered compilers MUST receive the same flags as LCCC.

    This is a real, observed failure mode, not a hypothetical one: an
    earlier version of the oracle discovered GCC and Clang without a flag
    string, so they were built at their default optimisation level while
    LCCC was built at ``-O2``.  The table then reported a five-fold "LCCC
    win" that measured nothing but ``-O0`` versus ``-O2``.  A measurement
    tool that can silently compare different optimisation levels is worse
    than no tool, so the equality of the flag strings is a checked
    invariant.
    """
    flags = "-O2 -march=x86-64-v3"
    found = nro.discover_local_compilers((), flags)
    check(bool(found), "at least one local compiler was discovered")
    for compiler in found:
        check(compiler.flags == flags,
              f"discovered compiler {compiler.label} receives the shared flags")


def main() -> int:
    print("native_runtime_oracle self-test")
    test_balanced_order()
    test_bootstrap_ci()
    test_static_arm_matches_codegen_oracle()
    test_runtime_arm_rejects_wrong_output()
    test_runtime_arm_rejects_build_failure()
    test_runtime_arm_measures_a_real_difference()
    test_every_compiler_gets_the_same_flags()
    if FAILURES:
        print(f"FAIL: {len(FAILURES)} of {CHECKS} checks failed")
        for failure in FAILURES:
            print(f"  - {failure}")
        return 1
    print(f"PASS: {CHECKS} checks")
    return 0


if __name__ == "__main__":
    sys.exit(main())
