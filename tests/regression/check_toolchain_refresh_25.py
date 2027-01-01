#!/usr/bin/env python3
"""Focused differential gate for the delivered toolchain-refresh subset.

Every comparison below was measured against GCC 16.2.x; the gate runs the
oracle live so a host GCC change fails loudly instead of matching a stale
expectation.  Delivered surface:

* driver multilib/search queries:
  -print-multi-directory, -print-multi-os-directory, -print-search-dirs;
* PGO honesty:
  -Wmissing-profile for missing -fprofile-use inputs (including GCC's
  '.gcda' naming/auxiliary rules and -Werror trailer), native .profraw
  profiles still suppressing it, explicit refusal of an existing GCC .gcda,
  and -fauto-profile missing/magic/version diagnostics (valid AutoFDO headers
  are refused explicitly; summary import remains deferred);
* preprocessor warnings:
  macro redefinition (token/whitespace equivalence and system-header
  suppression), -Wunused-macros, -Wendif-labels;
* inline-asm constraint grammar:
  Z range, V non-offsettable class, named-constraint bracket/comment errors,
  output immediate-class rejection, and diagnostic ordering;
* deferred-warning honesty:
  unimplemented warning switches stay diagnosed as tolerated/unimplemented
  (strict mode fails), while malformed -Wimplicit-fallthrough= arguments
  match GCC's driver wording.

Deferred items are recorded in backlog.md and the batch review: semantic
warning emitters (-Wredundant-decls, -Wmissing-variable-declarations,
-Wdeclaration-after-statement, -Woverride-init, -Wmissing-braces,
-Wtype-limits, -Wdouble-promotion, -Wimplicit-fallthrough emission,
-Wunused-macros is delivered), the C90/pedantic diagnostic family,
attribute-argument validation, valid AutoFDO import, and harness-cache-11 /
PGO architecture work.
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ENV = {**os.environ, "LC_ALL": "C"}


def run(compiler: list[str], args: list[str], cwd: Path | None = None,
        env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [*compiler, *args],
        cwd=cwd or ROOT,
        env=env or ENV,
        text=True,
        capture_output=True,
        timeout=60,
    )


def _diag_header_lines(stderr: str) -> list[str]:
    out = []
    for line in stderr.splitlines():
        if line.startswith(("ccc:", "cc1:")):
            continue
        if re.search(r":\d+:\d+: (?:warning|error|fatal error): ", line):
            out.append(line)
    return out


def source_diags(stderr: str) -> list[str]:
    """Compiler/source diagnostics only, without GCC caret lines or LCCC trailers."""
    return _diag_header_lines(stderr)


def message_tail(line: str) -> str:
    match = re.search(r": (?:warning|error|fatal error): (.*)$", line)
    return match.group(1) if match else line


def asm_messages(stderr: str) -> list[str]:
    return [message_tail(line) for line in _diag_header_lines(stderr)]


def profile_diags(stderr: str) -> list[str]:
    """Profile-related source diagnostics plus GCC/LCCC promotion trailer."""
    lines = []
    for line in _diag_header_lines(stderr):
        if (
            "profile" in line.lower()
            or "AutoFDO" in line
            or "summary information" in line
        ):
            lines.append(line)
    for line in stderr.splitlines():
        if line.startswith("cc1:") and "warnings being treated as errors" in line:
            lines.append(line)
    return lines


def error_message_lines(stderr: str) -> list[str]:
    out = []
    for line in stderr.splitlines():
        match = re.search(r"error: (.*)$", line)
        if match:
            out.append(match.group(1))
    return out


def search_dirs_problems(stdout: str, require_32: bool) -> list[str]:
    """Validate `-print-search-dirs` semantically against the installed runtime.

    The exact installation prefix is machine-dependent (a distro GCC lives
    under /usr/lib/gcc, the hosted oracle under a relocatable cache prefix)
    and must not be pinned to one host.  Everything that makes the answer
    usable by a build system is checked instead: GCC's three labelled lines,
    `=`-prefixed absolute search lists, an install directory that actually
    carries the target's crtbegin.o/libgcc.a, and the multilib 32/ ordering
    for -m32.
    """
    problems: list[str] = []
    lines = stdout.splitlines()
    if len(lines) != 3:
        return [f"expected 3 lines, got {len(lines)}: {stdout!r}"]
    keys = ("install", "programs", "libraries")
    values: dict[str, str] = {}
    for key, line in zip(keys, lines):
        prefix = f"{key}: "
        if not line.startswith(prefix):
            problems.append(f"{key} line lacks {prefix!r}: {line!r}")
            continue
        values[key] = line[len(prefix):]
    if problems:
        return problems
    install = values["install"]
    if not (install.startswith("/") and install.endswith("/")):
        problems.append(f"install is not an absolute directory with trailing slash: {install!r}")
    if not re.search(r"/\d+(?:\.\d+)*/$", install):
        problems.append(f"install has no versioned GCC directory: {install!r}")
    if not os.path.isdir(install):
        problems.append(f"install directory does not exist: {install!r}")
    for key in ("programs", "libraries"):
        raw = values[key]
        if not raw.startswith("="):
            problems.append(f"{key} lacks the leading '=': {raw[:60]!r}")
            continue
        entries = raw[1:].split(":")
        if not entries or any(not entry for entry in entries):
            problems.append(f"{key} has an empty search entry: {raw[:80]!r}")
            continue
        for entry in entries:
            if not (entry.startswith("/") and entry.endswith("/")):
                problems.append(f"{key} entry is not absolute with trailing slash: {entry!r}")
                break
        if key == "programs" and not any("bin/" in entry for entry in entries):
            problems.append("programs list never reaches a bin/ directory")
        if key == "libraries":
            if install not in entries:
                problems.append(f"libraries omits the install directory {install!r}")
            if require_32:
                first = f"{install}32/"
                if entries[0] != first:
                    problems.append(f"-m32 libraries must start with {first!r}, got {entries[0]!r}")
            elif entries[0] != install:
                problems.append(f"native libraries must start with {install!r}, got {entries[0]!r}")
    if problems:
        return problems
    runtime = install + ("32/" if require_32 else "")
    for name in ("crtbegin.o", "libgcc.a"):
        path = runtime + name
        if not os.path.isfile(path):
            problems.append(f"reported runtime directory lacks {path}")
    return problems


def support_file_problems(stdout: str, basename: str) -> list[str]:
    """A `-print-file-name=` support answer must name a real file in a coherent
    GCC runtime directory, never a bare fallback token or a stale release path."""
    lines = stdout.splitlines()
    if len(lines) != 1:
        return [f"expected one line, got {stdout!r}"]
    path = lines[0]
    problems: list[str] = []
    if not path.startswith("/"):
        problems.append(f"support path is not absolute: {path!r}")
    if os.path.basename(path) != basename:
        problems.append(f"support path {path!r} does not end in {basename!r}")
    if not os.path.isfile(path):
        problems.append(f"support path does not exist: {path!r}")
        return problems
    directory = os.path.dirname(path)
    for sibling in ("crtbegin.o", "libgcc.a"):
        if not os.path.isfile(os.path.join(directory, sibling)):
            problems.append(f"support directory {directory!r} lacks {sibling}")
    return problems


def compare_case(label: str, oracle, candidate, failures: list[str]) -> None:
    if oracle != candidate:
        failures.append(f"{label}: mismatch\n  oracle : {oracle!r}\n  lccc   : {candidate!r}")
    else:
        print(f"toolchain refresh {label}: PASS")


def self_test() -> int:
    """Prove the comparison helpers notice injected regressions."""
    failures: list[str] = []
    compare_case("selftest-equal", [("a", 1)], [("a", 1)], failures)
    if failures:
        print("ERROR: self-test rejected equal values", file=sys.stderr)
        return 1
    compare_case("selftest-mismatch", [("a", 1)], [("a", 2)], failures)
    if len(failures) != 1:
        print("ERROR: self-test missed an injected mismatch", file=sys.stderr)
        return 1
    sample = (
        "x.c:1:1: warning: 'p.gcda' profile count data file not found [-Wmissing-profile]\n"
        "    1 | int x;\n"
        "ccc: error: trailer\n"
        "cc1: some warnings being treated as errors\n"
    )
    if profile_diags(sample) != [
        "x.c:1:1: warning: 'p.gcda' profile count data file not found [-Wmissing-profile]",
        "cc1: some warnings being treated as errors",
    ]:
        print("ERROR: self-test profile extraction is wrong", file=sys.stderr)
        return 1
    asm_sample = (
        "x.c:1:1: warning: 'asm' operand 0 probably does not match constraints\n"
        "x.c:1:1: error: impossible constraint in 'asm'\n"
        "ccc: error: trailer\n"
    )
    if asm_messages(asm_sample) != [
        "'asm' operand 0 probably does not match constraints",
        "impossible constraint in 'asm'",
    ]:
        print("ERROR: self-test asm extraction is wrong", file=sys.stderr)
        return 1
    if error_message_lines("gcc: error: bad") != ["bad"] or \
            error_message_lines("ccc: error: bad") != ["bad"]:
        print("ERROR: self-test driver error extraction is wrong", file=sys.stderr)
        return 1
    # Search-dir/support-file validators must accept a coherent install and
    # reject every mutation that would let a broken/stale query pass.
    with tempfile.TemporaryDirectory(prefix="lccc-gate-selftest-") as td:
        root = Path(td) / "gcc" / "x86_64-pc-linux-gnu" / "16.2.0"
        (root / "32").mkdir(parents=True)
        for name in ("crtbegin.o", "libgcc.a", "32/crtbegin.o", "32/libgcc.a"):
            (root / name).write_bytes(b"marker")
        install_dir = str(root) + "/"
        good = (
            f"install: {install_dir}\n"
            f"programs: ={install_dir}:{root.parent.parent}/bin/\n"
            f"libraries: ={install_dir}:/usr/lib/\n"
        )
        if search_dirs_problems(good, False):
            print("ERROR: self-test rejected a coherent -print-search-dirs answer",
                  file=sys.stderr)
            return 1
        good32 = (
            f"install: {install_dir}\n"
            f"programs: ={install_dir}:{root.parent.parent}/bin/\n"
            f"libraries: ={install_dir}32/:{install_dir}:/usr/lib/\n"
        )
        if search_dirs_problems(good32, True):
            print("ERROR: self-test rejected a coherent -m32 search-dirs answer",
                  file=sys.stderr)
            return 1
        for bad, require32 in (
            ("install: /stale/gcc/13/\nprograms: /usr/bin/\nlibraries: /usr/lib/\n", False),
            (good.replace("programs: =", "programs: "), False),
            (good.replace("install: " + install_dir, "install: relative/16.2.0/", 1), False),
            (good.replace(install_dir, "/nonexistent/gcc/16.2.0/", 1), False),
            (good32.replace(f"libraries: ={install_dir}32/", f"libraries: ={install_dir}", 1), True),
            (good.replace("install: " + install_dir, "install: /tmp/gcc/", 1), False),
        ):
            if not search_dirs_problems(bad, require32):
                print("ERROR: self-test missed a malformed search-dirs mutation",
                      file=sys.stderr)
                return 1
        (root / "32" / "crtbegin.o").unlink()
        if not search_dirs_problems(good32, True):
            print("ERROR: self-test missed a missing 32-bit runtime", file=sys.stderr)
            return 1
        if support_file_problems(str(root / "crtbegin.o") + "\n", "crtbegin.o"):
            print("ERROR: self-test rejected a coherent support-file answer", file=sys.stderr)
            return 1
        for bad, name in (("crtbegin.o\n", "crtbegin.o"),
                          (str(root / "missing.o") + "\n", "missing.o"),
                          (str(root / "crtbegin.o") + "\n", "libgcc.a")):
            if not support_file_problems(bad, name):
                print("ERROR: self-test missed a malformed support-file answer",
                      file=sys.stderr)
                return 1
    print("toolchain refresh self-test: PASS")
    return 0


def check_driver_queries(lccc: list[str], gcc: list[str], failures: list[str]) -> None:
    mode_cases = (
        ([], "../lib64"),
        (["-m32"], "../lib32"),
        (["-m16"], "../lib64"),
        (["-m64"], "../lib64"),
        (["-m32", "-m64"], "../lib64"),
        (["-m64", "-m32"], "../lib32"),
        (["-m16", "-m32"], "../lib32"),
        (["-m32", "-m16"], "../lib64"),
    )
    for mode, expected_osdir in mode_cases:
        label = " ".join(mode) or "default"
        argv = [*mode, "-print-multi-directory", "-x", "c", "/dev/null"]
        g = run(gcc, argv)
        lc = run(lccc, argv)
        compare_case(
            f"query {label} -print-multi-directory",
            (g.returncode, g.stdout),
            (lc.returncode, lc.stdout),
            failures,
        )
        argv = [*mode, "-print-multi-os-directory", "-x", "c", "/dev/null"]
        g = run(gcc, argv)
        lc = run(lccc, argv)
        oracle_osdir = g.stdout.strip()
        # The canonical GCC 16.2 oracle answers ../lib64 for the primary
        # multilib; a distro GCC that folds lib64 into lib may answer ../lib.
        # LCCC always reports the canonical configured spelling, so compare
        # exact against canonical and only tolerate the documented host fold.
        if g.returncode not in (0,) or oracle_osdir not in (expected_osdir, "../lib" if expected_osdir == "../lib64" else expected_osdir):
            failures.append(
                f"query {label} -print-multi-os-directory oracle changed: "
                f"rc={g.returncode} stdout={g.stdout!r}"
            )
        elif lc.returncode != 0 or lc.stdout != expected_osdir + "\n" or lc.stderr:
            failures.append(
                f"query {label} -print-multi-os-directory: expected {expected_osdir!r}, "
                f"got rc={lc.returncode} stdout={lc.stdout!r} stderr={lc.stderr!r}"
            )
        else:
            print(f"toolchain refresh query {label} -print-multi-os-directory: PASS")

    for mode in ([], ["-m32"]):
        label = " ".join(mode) or "default"
        argv = [*mode, "-print-search-dirs"]
        g = run(gcc, argv)
        lc = run(lccc, argv)
        require_32 = "-m32" in mode
        problems = search_dirs_problems(g.stdout, require_32)
        if g.returncode != 0 or problems:
            failures.append(f"query {label} -print-search-dirs oracle changed: rc={g.returncode} {problems}")
            continue
        problems = search_dirs_problems(lc.stdout, require_32)
        if lc.returncode != 0 or lc.stderr or problems:
            failures.append(
                f"query {label} -print-search-dirs: rc={lc.returncode} "
                f"stderr={lc.stderr!r} problems={problems}"
            )
            continue
        oracle_install = g.stdout.splitlines()[0]
        lccc_install = lc.stdout.splitlines()[0]
        if oracle_install == lccc_install and g.stdout != lc.stdout:
            failures.append(
                f"query {label} -print-search-dirs: same install but body differs\n"
                f"  oracle : {g.stdout!r}\n  lccc   : {lc.stdout!r}"
            )
        else:
            print(f"toolchain refresh query {label} -print-search-dirs: PASS"
                  + ("" if oracle_install == lccc_install else " (semantic; distinct runtime prefixes)"))

    for mode in ([], ["-m32"]):
        mode_label = " ".join(mode) or "default"
        for name in ("crtbegin.o", "libgcc.a"):
            query = f"-print-file-name={name}"
            argv = [*mode, query]
            g = run(gcc, argv)
            lc = run(lccc, argv)
            problems = support_file_problems(g.stdout, name)
            if g.returncode != 0 or problems:
                failures.append(f"query {mode_label} {query} oracle changed: rc={g.returncode} {problems}")
                continue
            problems = support_file_problems(lc.stdout, name)
            if lc.returncode != 0 or lc.stderr or problems:
                failures.append(
                    f"query {mode_label} {query}: rc={lc.returncode} "
                    f"stderr={lc.stderr!r} problems={problems}"
                )
                continue
            g_dir = os.path.realpath(os.path.dirname(g.stdout.strip()))
            lc_dir = os.path.realpath(os.path.dirname(lc.stdout.strip()))
            if g_dir == lc_dir and g.stdout != lc.stdout:
                failures.append(
                    f"query {mode_label} {query}: same runtime dir but stdout differs "
                    f"(oracle {g.stdout!r}, lccc {lc.stdout!r})"
                )
            else:
                print(f"toolchain refresh query {mode_label} {query}: PASS"
                      + ("" if g_dir == lc_dir else " (semantic; distinct runtime prefixes)"))


def check_pgo(lccc: list[str], gcc: list[str], failures: list[str],
              tmp: Path) -> None:
    source = tmp / "pgo.c"
    source.write_text("int f(int x) { return x + 1; }\nint main(void) { return f(1) - 2; }\n")
    common = [str(source), "-o", str(tmp / "out.o"), "-c"]
    cases = (
        ("missing-dir-object", ["-fprofile-use=prof", *common]),
        ("missing-dir-trailing-slash", ["-fprofile-use=prof/", *common]),
        ("missing-bare-object", ["-fprofile-use", *common]),
        ("missing-bare-default-output", ["-fprofile-use", "-c", str(source)]),
        ("missing-link", ["-fprofile-use=prof", str(source), "-o", str(tmp / "prog")]),
        ("missing-link-exe", ["-fprofile-use=prof", str(source), "-o", str(tmp / "prog.exe")]),
        ("missing-dir-option", ["-fprofile-use", "-fprofile-dir=pd", *common]),
        ("missing-suppressed", ["-fprofile-use=prof", "-Wno-missing-profile", *common]),
        ("missing-werror-select", ["-fprofile-use=prof", "-Werror=missing-profile", *common]),
        ("missing-werror-all", ["-fprofile-use=prof", "-Werror", *common]),
    )
    for label, args in cases:
        g = run(gcc, args, tmp)
        lc = run(lccc, args, tmp)
        compare_case(f"pgo {label}", (g.returncode, profile_diags(g.stderr)),
                     (lc.returncode, profile_diags(lc.stderr)), failures)

    # Native lccc profile must satisfy -fprofile-use without a foreign-format warning.
    native_dir = tmp / "native-pgo"
    native_bin = tmp / "native-pgo-bin"
    gen = run(lccc, ["-O2", f"-fprofile-generate={native_dir}", str(source), "-o", str(native_bin)], tmp)
    if gen.returncode != 0:
        failures.append(f"pgo native generate failed: {gen.stderr[:240]!r}")
    else:
        trained = subprocess.run([str(native_bin)], cwd=tmp, env=ENV,
                                 capture_output=True, text=True, timeout=30)
        use = run(lccc, [f"-fprofile-use={native_dir}", *common], tmp)
        if trained.returncode != 0 or use.returncode != 0 or profile_diags(use.stderr):
            failures.append(
                "pgo native-use: expected silent profile use "
                f"(train rc={trained.returncode}, use rc={use.returncode}, "
                f"stderr={profile_diags(use.stderr)!r})"
            )
        else:
            print("toolchain refresh pgo native-profile-no-foreign-warning: PASS")

    # A present GCC .gcda is refused explicitly, not silently treated as loaded.
    gcda_dir = tmp / "gcda-only"
    gcda_dir.mkdir()
    # common uses an absolute -o, which GCC names verbatim under the profile
    # directory (`<dir>//abs/out.gcda`) rather than `#`-mangled.
    absolute_gcda = str((tmp / "out").resolve()).lstrip("/") + ".gcda"
    gcda = gcda_dir / absolute_gcda
    gcda.parent.mkdir(parents=True, exist_ok=True)
    gcda.write_bytes(b"garbage")
    lc = run(lccc, [f"-fprofile-use={gcda_dir}", *common], tmp)
    if lc.returncode != 0 or not any(
        "uses GCC .gcda format" in line and "does not load" in line
        for line in profile_diags(lc.stderr)
    ):
        failures.append(f"pgo gcda-unsupported: missing explicit refusal: {lc.stderr!r}")
    else:
        print("toolchain refresh pgo gcda-unsupported: PASS")

    bad = tmp / "bad.afdo"
    bad.write_bytes(b"garbage")
    version4 = tmp / "v4.afdo"
    version4.write_bytes(struct.pack("<II", 0x67636461, 4))
    version3 = tmp / "v3.afdo"
    version3.write_bytes(struct.pack("<II", 0x67636461, 3))
    auto_cases = (
        ("auto-default-missing", ["-fauto-profile", *common]),
        ("auto-explicit-missing", ["-fauto-profile=nope.afdo", *common]),
        ("auto-bad-magic", [f"-fauto-profile={bad}", *common]),
        ("auto-version-mismatch", [f"-fauto-profile={version4}", *common]),
        ("auto-preprocess-silent", ["-fauto-profile=nope.afdo", "-E", str(source)]),
        ("auto-syntax-only-silent", ["-fauto-profile=nope.afdo", "-fsyntax-only", str(source)]),
    )
    for label, args in auto_cases:
        g = run(gcc, args, tmp)
        lc = run(lccc, args, tmp)
        compare_case(f"pgo {label}", (g.returncode, profile_diags(g.stderr)),
                     (lc.returncode, profile_diags(lc.stderr)), failures)
    # Valid AutoFDO header: GCC proceeds into summary parsing; lccc refuses by name.
    g = run(gcc, [f"-fauto-profile={version3}", *common], tmp)
    lc = run(lccc, [f"-fauto-profile={version3}", *common], tmp)
    g_messages = [message_tail(line) for line in profile_diags(g.stderr)]
    lc_messages = [message_tail(line) for line in profile_diags(lc.stderr)]
    if g.returncode == 0 or not any("cannot read summary information" in m for m in g_messages):
        failures.append(f"pgo auto-valid-header oracle changed: rc={g.returncode} {g_messages!r}")
    elif lc.returncode == 0 or not any(
        "is not supported by lccc (profile import is not implemented)" in m
        for m in lc_messages
    ):
        failures.append(f"pgo auto-valid-header: lccc must refuse explicitly: rc={lc.returncode} {lc_messages!r}")
    else:
        print("toolchain refresh pgo auto-valid-header-refused: PASS")


def check_preprocessor(lccc: list[str], gcc: list[str], failures: list[str],
                       tmp: Path) -> None:
    inc = tmp / "inc.h"
    inc.write_text("#define INC_UNUSED 1\n#define INC_USED 2\n")
    sysinc = tmp / "sysinc"
    sysinc.mkdir()
    (sysinc / "redef_sys.h").write_text("#define SYS_REDEF 1\n#define SYS_REDEF 2\n")

    redef_cases = {
        "redef-different": ("#define A 1\n#define A 2\nint x = A;\n", ["-fsyntax-only"]),
        "redef-whitespace-equivalent": ("#define A 1  +  2\n#define A 1 + 2\nint x;\n", ["-fsyntax-only"]),
        "redef-whitespace-different": ("#define A 1+2\n#define A 1 + 2\nint x;\n", ["-fsyntax-only"]),
        "redef-include-back": ("#define A 1\n#include \"inc.h\"\n#define A 2\nint x = A;\n", ["-fsyntax-only"]),
        "redef-werror": ("#define A 1\n#define A 2\nint x = A;\n", ["-Werror", "-fsyntax-only"]),
        "system-header-leaf": ("#include <sys/cdefs.h>\nint x;\n", ["-Werror", "-fsyntax-only"]),
        "system-header-isystem": (
            "#include <redef_sys.h>\nint x;\n",
            ["-isystem", str(sysinc), "-Werror", "-fsyntax-only"],
        ),
        "system-header-bundled-intrinsic": (
            "#include <emmintrin.h>\nint x;\n",
            ["-Werror", "-fsyntax-only"],
        ),
    }
    for label, (text, flags) in redef_cases.items():
        path = tmp / f"{label}.c"
        path.write_text(text)
        g = run(gcc, [*flags, str(path)], tmp)
        lc = run(lccc, [*flags, str(path)], tmp)
        compare_case(
            f"preprocessor {label}",
            (g.returncode, sorted(source_diags(g.stderr))),
            (lc.returncode, sorted(source_diags(lc.stderr))),
            failures,
        )

    unused_cases = {
        "unused-basic": "#define A 1\n#define B 2\nint x;\n",
        "unused-used": "#define A 1\nint x = A;\n",
        "unused-ifdef": "#define A 1\n#ifdef A\nint x;\n#endif\n",
        "unused-defined": "#define A 1\n#if defined(A)\nint x;\n#endif\n",
        "unused-undef": "#define A 1\n#undef A\nint x;\n",
        "unused-redef": "#define A 1\n#define A 2\nint x = A;\n",
        "unused-redef-unused": "#define A 1\n#define A 2\nint x;\n",
        "unused-function-like": "#define F(x) ((x) + (x))\nint x;\n",
        "unused-include": "#include \"inc.h\"\nint x = INC_USED;\n",
        "unused-pragma": (
            "#pragma GCC diagnostic push\n"
            "#pragma GCC diagnostic ignored \"-Wunused-macros\"\n"
            "#define A 1\n"
            "#pragma GCC diagnostic pop\n"
            "#define B 2\n"
            "int x;\n"
        ),
    }
    for label, text in unused_cases.items():
        path = tmp / f"{label}.c"
        path.write_text(text)
        g = run(gcc, ["-Wunused-macros", "-fsyntax-only", str(path)], tmp)
        lc = run(lccc, ["-Wunused-macros", "-fsyntax-only", str(path)], tmp)
        compare_case(
            f"preprocessor {label}",
            (g.returncode, sorted(source_diags(g.stderr))),
            (lc.returncode, sorted(source_diags(lc.stderr))),
            failures,
        )
    # Command-line -D is not a file-local unused definition for GCC or LCCC.
    path = tmp / "unused-cmdline.c"
    path.write_text("int x;\n")
    g = run(gcc, ["-Wunused-macros", "-DFOO=1", "-fsyntax-only", str(path)], tmp)
    lc = run(lccc, ["-Wunused-macros", "-DFOO=1", "-fsyntax-only", str(path)], tmp)
    compare_case("preprocessor unused-cmdline-D",
                 (g.returncode, sorted(source_diags(g.stderr))),
                 (lc.returncode, sorted(source_diags(lc.stderr))), failures)
    # Explicit off is a negative control; promoted unused-macros is an error.
    g = run(gcc, ["-Wno-unused-macros", "-fsyntax-only", str(tmp / "unused-basic.c")], tmp)
    lc = run(lccc, ["-Wno-unused-macros", "-fsyntax-only", str(tmp / "unused-basic.c")], tmp)
    compare_case("preprocessor unused-disabled",
                 (g.returncode, sorted(source_diags(g.stderr))),
                 (lc.returncode, sorted(source_diags(lc.stderr))), failures)
    g = run(gcc, ["-Wunused-macros", "-Werror=unused-macros", "-fsyntax-only",
                  str(tmp / "unused-basic.c")], tmp)
    lc = run(lccc, ["-Wunused-macros", "-Werror=unused-macros", "-fsyntax-only",
                    str(tmp / "unused-basic.c")], tmp)
    compare_case("preprocessor unused-werror",
                 (g.returncode, sorted(source_diags(g.stderr))),
                 (lc.returncode, sorted(source_diags(lc.stderr))), failures)

    endif_cases = {
        "endif-active": "#if 1\n#endif junk\nint x;\n",
        "endif-else": "#if 0\n#else junk\n#endif\nint x;\n",
        "endif-skipped-else": "#if 1\n#else junk\n#endif\nint x;\n",
        "endif-nested-active": "#if 0\n#if 1\n#endif junk\n#endif\nint x;\n",
        "endif-nested-inactive": "#if 0\n#if 0\n#endif junk\n#endif\nint x;\n",
        "endif-nested-outer-skipped": "#if 1\n#if 0\n#endif junk\n#endif\nint x;\n",
        "endif-comment": "#if 1\n#endif /* comment */\nint x;\n",
    }
    for label, text in endif_cases.items():
        path = tmp / f"{label}.c"
        path.write_text(text)
        for flags in (["-fsyntax-only"], ["-Wno-endif-labels", "-fsyntax-only"],
                      ["-Werror=endif-labels", "-fsyntax-only"]):
            g = run(gcc, [*flags, str(path)], tmp)
            lc = run(lccc, [*flags, str(path)], tmp)
            compare_case(
                f"preprocessor {label} {' '.join(flags)}",
                (g.returncode, sorted(source_diags(g.stderr))),
                (lc.returncode, sorted(source_diags(lc.stderr))),
                failures,
            )


ASM_CASES = {
    "z-output-impossible": ('int f(void){int r; asm("" : "=Z"(r)); return r;}\n'),
    "z-output-float-impossible": ('int f(void){float fl; asm("" : "=Z"(fl)); return 0;}\n'),
    "v-variable-impossible": ('int a; int f(void){asm("" :: "V"(a)); return 0;}\n'),
    "v-constant-not-addressable": ('int f(void){asm("" :: "V"(1)); return 0;}\n'),
    "z-0-accepted": ('int f(void){asm("" :: "Z"(0)); return 0;}\n'),
    "z-max-accepted": ('int f(void){asm("" :: "Z"(0x7fffffff)); return 0;}\n'),
    "z-2pow31-rejected": ('int f(void){asm("" :: "Z"(0x80000000)); return 0;}\n'),
    "z-negative-rejected": ('int f(void){asm("" :: "Z"(-1)); return 0;}\n'),
    "z-unsigned-max-rejected": ('int f(void){asm("" :: "Z"(0xffffffffu)); return 0;}\n'),
    "s-output-impossible": ('int f(void){int r; asm("" : "=s"(r)); return r;}\n'),
    "named-bad-comment": ('int f(void){int x=1,r; asm("" : "=r"(r), [x] "+r"(x) : "[x]#@@@"(1)); return r;}\n'),
    "named-missing-close": ('int f(void){int a=1,r; asm("" : "=r"(r) : "[x" (a)); return r;}\n'),
    "v-r-constant-accepted": ('int f(void){asm("" :: "V,r"(1)); return 0;}\n'),
    "v-r-variable-accepted": ('int a; int f(void){asm("" :: "V,r"(a)); return 0;}\n'),
    "input-modifier-before-alt-mismatch": ('int a; int f(void){int r; asm("" : "=r"(r) : "r,=r"(a)); return r;}\n'),
    "z-r-output-alt-mismatch": ('int a; int f(void){int r; asm("" : "=Z,r"(r) : "r"(a)); return r;}\n'),
    "z-r-output-matched-alts-accepted": ('int a; int f(void){int r; asm("" : "=Z,r"(r) : "r,r"(a)); return r;}\n'),
    "immediate-comment-letters-accepted": ('int f(void){asm("" :: "i#zzz"(1)); return 0;}\n'),
}


def check_asm(lccc: list[str], gcc: list[str], failures: list[str],
              tmp: Path) -> None:
    for mode in ("-m64", "-m32"):
        for label, text in ASM_CASES.items():
            path = tmp / f"asm-{mode[1:]}-{label}.c"
            path.write_text(text)
            g = run(gcc, [mode, "-c", str(path), "-o", str(tmp / "asm.o")], tmp)
            lc = run(lccc, [mode, "-c", str(path), "-o", str(tmp / "asm.o")], tmp)
            compare_case(
                f"asm {mode} {label}",
                (g.returncode, asm_messages(g.stderr)),
                (lc.returncode, asm_messages(lc.stderr)),
                failures,
            )


def check_deferred_warning_honesty(lccc: list[str], gcc: list[str],
                                   failures: list[str], tmp: Path) -> None:
    src = tmp / "deferred.c"
    src.write_text("struct S { int a, b; };\nstruct S s = { .a = 1, .a = 2 };\n")
    # Unimplemented semantic warning flags must be diagnosed, not silently
    # advertised as supported, and strict mode must turn that into a refusal.
    lc = run(lccc, ["-Woverride-init", "-fsyntax-only", str(src)], tmp)
    if lc.returncode != 0 or "unrecognized command-line option '-Woverride-init' is tolerated but not implemented" not in lc.stderr:
        failures.append(f"deferred -Woverride-init not honestly tolerated: rc={lc.returncode} {lc.stderr!r}")
    else:
        print("toolchain refresh deferred -Woverride-init-tolerated: PASS")
    strict = run(lccc, ["-Woverride-init", "-fsyntax-only", str(src)], tmp,
                 env={**ENV, "LCCC_STRICT_OPTIONS": "1"})
    if strict.returncode == 0 or "LCCC_STRICT_OPTIONS is set" not in strict.stderr:
        failures.append(f"deferred strict warning flag did not fail: rc={strict.returncode} {strict.stderr!r}")
    else:
        print("toolchain refresh deferred strict-warning-refusal: PASS")

    # Malformed implicit-fallthrough levels match GCC's driver wording, while
    # the valid switch remains explicitly tolerated until the warning exists.
    valid_src = tmp / "valid.c"
    valid_src.write_text("int x;\n")
    invalid = (
        ["-Wimplicit-fallthrough="],
        ["-Wimplicit-fallthrough=x"],
        ["-Wimplicit-fallthrough=-1"],
        ["-Wimplicit-fallthrough=6"],
        ["-Werror=implicit-fallthrough=x"],
    )
    for flags in invalid:
        g = run(gcc, [*flags, "-fsyntax-only", str(valid_src)], tmp)
        lc = run(lccc, [*flags, "-fsyntax-only", str(valid_src)], tmp)
        compare_case(
            f"deferred implicit-fallthrough-invalid {' '.join(flags)}",
            (g.returncode, error_message_lines(g.stderr)),
            (lc.returncode, error_message_lines(lc.stderr)),
            failures,
        )
    for flag in ("-Wimplicit-fallthrough=03", "-Werror=implicit-fallthrough=6"):
        lc = run(lccc, [flag, "-fsyntax-only", str(valid_src)], tmp)
        if lc.returncode != 0 or "is tolerated but not implemented" not in lc.stderr:
            failures.append(f"deferred {flag} not honestly tolerated: rc={lc.returncode} {lc.stderr!r}")
        else:
            print(f"toolchain refresh deferred {flag}-tolerated: PASS")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--lccc", default="target/fastbuild/lccc")
    parser.add_argument("--gcc", default="gcc-16")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()

    lccc_path = Path(args.lccc)
    if lccc_path.exists():
        lccc_path = lccc_path.resolve()
    lccc = [str(lccc_path)]
    gcc = [shutil.which(args.gcc) or args.gcc]
    failures: list[str] = []
    with tempfile.TemporaryDirectory(prefix="lccc-toolchain-refresh-25-") as td:
        tmp = Path(td)
        check_driver_queries(lccc, gcc, failures)
        check_pgo(lccc, gcc, failures, tmp)
        check_preprocessor(lccc, gcc, failures, tmp)
        check_asm(lccc, gcc, failures, tmp)
        check_deferred_warning_honesty(lccc, gcc, failures, tmp)

    if failures:
        for failure in failures:
            print(f"ERROR: {failure}", file=sys.stderr)
        print(f"toolchain refresh 25: FAIL ({len(failures)} mismatches)", file=sys.stderr)
        return 1
    print("toolchain refresh 25: PASS (GCC differential subset)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
