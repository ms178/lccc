#!/usr/bin/env python3
"""Differential and mutation gate for BFD-compatible COMMON sorting.

This builds one object with distinct SHN_COMMON alignments, then checks the
symbol-address order produced by BFD 2.47 and lccc-ld for the no-value,
ascending and descending forms.  The fixture deliberately uses a 32-byte
size at alignment 1 and a 1-byte size at alignment 16 in a second pair, so a
size-based implementation cannot accidentally pass the alignment contract.

`--self-test` also runs argument-mutated lccc-ld shims (ascending changed to
descending and vice versa) and proves the effect predicate rejects each one.
No repository source or installed linker is modified.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
EXPECTED = {
    "default": ("--sort-common", ["sc_small_high_align", "sc_big_low_align"]),
    "ascending": ("--sort-common=ascending", ["sc_big_low_align", "sc_small_high_align"]),
    "descending": ("--sort-common=descending", ["sc_small_high_align", "sc_big_low_align"]),
}

COMMON_C = """\
char sc_big_low_align[32] __attribute__((aligned(1)));
char sc_small_high_align __attribute__((aligned(16)));
"""
START_S = """\
.globl _start
.type _start,@function
_start:
    jmp _start
.section .note.GNU-stack,\"\",@progbits
"""


def resolve_tool(value: str | None, candidates: tuple[str, ...], label: str) -> str:
    if value:
        found = shutil.which(value) if os.sep not in value else value
        if found and os.path.isfile(found):
            return str(Path(found).resolve())
        raise RuntimeError(f"{label} not found: {value}")
    for candidate in candidates:
        found = shutil.which(candidate)
        if found:
            return str(Path(found).resolve())
    raise RuntimeError(f"{label} not found (tried {', '.join(candidates)})")


def run(command: list[str], cwd: Path) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(command, cwd=cwd, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, check=False, timeout=60)


def compile_inputs(cc: str, work: Path) -> tuple[Path, Path]:
    common = work / "common.c"
    start = work / "start.s"
    common.write_text(COMMON_C)
    start.write_text(START_S)
    obj_common = work / "common.o"
    obj_start = work / "start.o"
    for command in (
        [cc, "-fcommon", "-c", str(common), "-o", str(obj_common)],
        [cc, "-c", str(start), "-o", str(obj_start)],
    ):
        result = run(command, work)
        if result.returncode:
            detail = (result.stderr + result.stdout).decode(errors="replace")
            raise RuntimeError(f"fixture compile failed: {shlex.join(command)}\n{detail}")
    return obj_start, obj_common


def symbol_order(nm: str, image: Path, work: Path) -> list[str]:
    result = run([nm, "-n", str(image)], work)
    if result.returncode:
        detail = (result.stderr + result.stdout).decode(errors="replace")
        raise RuntimeError(f"nm failed for {image}: {detail}")
    values: list[tuple[int, str]] = []
    wanted = {"sc_big_low_align", "sc_small_high_align"}
    for line in result.stdout.decode(errors="replace").splitlines():
        match = re.match(r"^([0-9a-fA-F]+)\s+\w\s+(\S+)$", line)
        if match and match.group(2) in wanted:
            values.append((int(match.group(1), 16), match.group(2)))
    got = {name for _, name in values}
    if got != wanted:
        raise RuntimeError(f"{image}: COMMON symbols differ; missing={sorted(wanted-got)}, "
                           f"unexpected={sorted(got-wanted)}")
    values.sort()
    if len({address for address, _ in values}) != len(values):
        raise RuntimeError(f"{image}: expected distinct COMMON addresses, got {values}")
    return [name for _, name in values]


def link_one(linker: list[str], mode: str, flags: str | list[str], obj_start: Path,
             obj_common: Path, work: Path, nm: str) -> tuple[list[str] | None, str]:
    image = work / f"{mode}.{len(list(work.glob(mode + '.*')))}.elf"
    flag_args = [flags] if isinstance(flags, str) else list(flags)
    command = [*linker, "-e", "_start", *flag_args, str(obj_start), str(obj_common),
               "-o", str(image)]
    result = run(command, work)
    diagnostics = (result.stderr + result.stdout).decode(errors="replace")
    if result.returncode or not image.is_file():
        return None, diagnostics
    return symbol_order(nm, image, work), diagnostics


def ordered(names: list[str] | None, expected: list[str]) -> bool:
    return names == expected


def verify_linker(linker: list[str], label: str, obj_start: Path,
                  obj_common: Path, work: Path, nm: str) -> list[str]:
    problems: list[str] = []
    for mode, (flag, expected) in EXPECTED.items():
        names, diagnostics = link_one(linker, mode, flag, obj_start, obj_common, work, nm)
        if names is None:
            problems.append(f"{label}/{mode}: link failed: {diagnostics.strip()[:350]}")
        elif not ordered(names, expected):
            problems.append(f"{label}/{mode}: COMMON address order is {names}, expected {expected}")
    bad_flag = "--sort-common=yes"
    image = work / f"{label}.invalid.elf"
    result = run([*linker, "-e", "_start", bad_flag, str(obj_start),
                  str(obj_common), "-o", str(image)], work)
    diagnostic = (result.stderr + result.stdout).decode(errors="replace")
    if result.returncode == 0 or "invalid common section sorting option: yes" not in diagnostic:
        problems.append(f"{label}/invalid-value: expected named refusal, rc={result.returncode}, "
                        f"diagnostic={diagnostic.strip()[:350]!r}")
    return problems


def verify_no_sort_restores_input_order(linker: list[str], label: str,
                                       obj_start: Path, obj_common: Path,
                                       work: Path, nm: str) -> list[str]:
    baseline, baseline_diag = link_one(linker, "no-sort-baseline", [],
                                       obj_start, obj_common, work, nm)
    restored, restored_diag = link_one(
        linker, "no-sort-restored",
        ["--sort-common=ascending", "--no-sort-common"],
        obj_start, obj_common, work, nm)
    if baseline is None or restored is None:
        return [f"{label}/no-sort-common: link failed; baseline={baseline_diag.strip()[:250]!r}, "
                f"restored={restored_diag.strip()[:250]!r}"]
    if baseline != restored:
        return [f"{label}/no-sort-common: order {restored} differs from backend baseline {baseline}"]
    print(f"  {label}/no-sort-common restores backend order {baseline}")
    return []


def mutation_wrapper(path: Path, real_ld: str, replacement: dict[str, str]) -> None:
    path.write_text(
        "#!/usr/bin/env python3\n"
        "import os, sys\n"
        f"real = {real_ld!r}\n"
        f"replacement = {replacement!r}\n"
        "args = [replacement.get(arg, arg) for arg in sys.argv[1:]]\n"
        "os.execv(real, [real, *args])\n"
    )
    path.chmod(0o755)


def self_test(real_ld: str, bfd: str, cc: str, nm: str) -> list[str]:
    problems: list[str] = []
    with tempfile.TemporaryDirectory(prefix="lccc-sort-common-") as td:
        work = Path(td)
        obj_start, obj_common = compile_inputs(cc, work)
        problems.extend(verify_linker([real_ld], "lccc-ld", obj_start, obj_common, work, nm))
        problems.extend(verify_linker([bfd], "bfd", obj_start, obj_common, work, nm))

        for mode, replacement in (
            ("ascending", {"--sort-common=ascending": "--sort-common=descending"}),
            ("descending", {"--sort-common=descending": "--sort-common=ascending"}),
        ):
            mutant = work / f"mutant-{mode}.py"
            mutation_wrapper(mutant, real_ld, replacement)
            flag, expected = EXPECTED[mode]
            names, diagnostics = link_one([sys.executable, str(mutant)], mode,
                                           flag, obj_start, obj_common, work, nm)
            if names is None:
                problems.append(f"mutation/{mode}: mutant link failed unexpectedly: "
                                f"{diagnostics.strip()[:300]}")
            elif ordered(names, expected):
                problems.append(f"mutation/{mode}: effect gate accepted the opposite-order mutant")
            else:
                print(f"  mutation caught: {mode} became "
                      f"{names} (required {expected})")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ld", default=os.environ.get("LCCC_LD", str(ROOT / "target/fastbuild/lccc-ld")))
    parser.add_argument("--bfd", default=os.environ.get("LCCC_BFD_LD"))
    parser.add_argument("--cc", default=os.environ.get("CC", "gcc-16"))
    parser.add_argument("--nm", default=None)
    parser.add_argument("--self-test", action="store_true",
                        help="also mutate each ordering flag and require the effect check to fail")
    args = parser.parse_args()
    try:
        real_ld = resolve_tool(args.ld, (), "lccc-ld")
        bfd = resolve_tool(args.bfd, ("ld.bfd", "ld"), "BFD ld")
        cc = resolve_tool(args.cc, ("gcc-16", "gcc"), "C compiler")
        nm = resolve_tool(args.nm, ("nm",), "nm")
        with tempfile.TemporaryDirectory(prefix="lccc-sort-common-") as td:
            work = Path(td)
            obj_start, obj_common = compile_inputs(cc, work)
            problems = verify_linker([real_ld], "lccc-ld", obj_start, obj_common, work, nm)
            problems.extend(verify_no_sort_restores_input_order(
                [real_ld], "lccc-ld", obj_start, obj_common, work, nm))
            problems.extend(verify_linker([bfd], "bfd", obj_start, obj_common, work, nm))
        if args.self_test:
            problems.extend(self_test(real_ld, bfd, cc, nm))
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
        print(f"FAIL sort-common gate: {exc}", file=sys.stderr)
        return 1
    if problems:
        for problem in problems:
            print(f"FAIL {problem}", file=sys.stderr)
        return 1
    print("PASS sort-common ordering and invalid-value diagnostics (BFD + lccc-ld)")
    if args.self_test:
        print("PASS sort-common effect mutation controls")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
