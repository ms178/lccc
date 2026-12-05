#!/usr/bin/env python3
"""MB-44 exact-range memory rules: values, observations, policy and four ISAs.

Widths, compiler modes and aliases are coverage, not additional work items.
Native oracles execute libc with builtin folding disabled. QEMU is not timing.
"""

from __future__ import annotations
import argparse
import os
from pathlib import Path
import re
import resource
import subprocess
import tempfile

from check_alloca_builtins import TARGETS
from check_library_fold import body

ROOT = Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests/regression/fixtures/library_fold/bounded_memory.c"
GUARD = ROOT / "tests/regression/fixtures/library_fold/bounded_memory_guard.c"
HELPERS = ROOT / "tests/regression/fixtures/library_fold/freestanding_libc.c"
FLAGS = ["-std=gnu17", "-Wall", "-Wextra", "-Werror"]
ENV = {
    k: v
    for k, v in os.environ.items()
    if k == "LCCC_SYSROOT" or not k.startswith(("CCC_", "LCCC_"))
}
ENV.update(CCC_VERIFY_IR="abort", CCC_VERIFY_REGALLOC="1")
CALLS = {
    "bm_head": "memchr",
    "bm_head_reverse": "memchr",
    "bm_length": "strnlen",
    "bm_empty": "strnlen",
    "bm_bound": "memchr",
    "bm_needle": "memchr",
    "bm_order8": "memcmp",
    "bm_equal15": "memcmp",
    "bm_equal31": "memcmp",
    "bm_equal32": "memcmp",
    "bm_bcmp31": "bcmp",
}
RETAIN = {
    "bm_equal64": "memcmp",
    "bm_order64": "memcmp",
    "bm_multi": "memchr",
    "bm_full": "memchr",
    "bm_other": "memchr",
    "bm_head_dynamic": "memchr",
    "bm_opaque": "strnlen",
    "bm_many": "memchr",
}


def checked(command, *, env=ENV, status=0):
    p = subprocess.run(
        [str(x) for x in command], capture_output=True, env=env, timeout=90
    )
    if p.returncode != status or p.stderr:
        raise RuntimeError(
            f"{command}: status={p.returncode}, expected={status}: {p.stderr!r}"
        )
    return p.stdout


def has_call(text, name, callee):
    return bool(re.search(r"(?<![\w.])" + callee + r"(?![\w.])", body(text, name)))


def mechanisms(cc, arch, work):
    count = 0
    for opt, extra_flags, extra_env in [
        ("-O2", [], {}),
        ("-Os", [], {}),
        ("-O2", ["-fno-builtin"], {}),
        ("-O2", [], {"CCC_DISABLE_PASSES": "library_fold"}),
    ]:
        asm = work / "mechanism.s"
        checked(
            [cc, *FLAGS, opt, *extra_flags, "-DBM_NO_MAIN", "-S", FIXTURE, "-o", asm],
            env=ENV | extra_env,
        )
        text = asm.read_text()
        for name, callee in CALLS.items():
            size_keep = opt == "-Os" and name in {
                "bm_order8",
                "bm_equal15",
                "bm_equal31",
                "bm_equal32",
                "bm_bcmp31",
                "bm_needle",
            }
            target_keep = arch != "x86_64" and name in {
                "bm_order8",
                "bm_equal31",
                "bm_equal32",
                "bm_bcmp31",
            }
            keep = bool(extra_flags or extra_env or size_keep or target_keep)
            if has_call(text, name, callee) != keep:
                raise RuntimeError(
                    f"mechanism {arch}/{opt}/{extra_flags}/{extra_env}/{name}: expected call={keep}\n"
                    + body(text, name)
                )
            count += 1
        for name, callee in RETAIN.items():
            if not has_call(text, name, callee):
                raise RuntimeError(
                    f"negative control lost call: {arch}/{opt}/{name}\n"
                    + body(text, name)
                )
            count += 1
    return count


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", default="target/fastbuild/lccc")
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--clang", required=True)
    ap.add_argument("--cross", action="store_true")
    args = ap.parse_args()
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    candidate = Path(args.lccc).resolve()
    if checked([args.gcc, "-dumpfullversion"]).strip() != b"16.2.0":
        raise RuntimeError("requires exact GCC 16.2.0")
    if not re.search(rb"clang version 23\.1\.7\b", checked([args.clang, "--version"])):
        raise RuntimeError("requires exact Clang 23.1.7")
    executions = structural = 0
    with tempfile.TemporaryDirectory(prefix="lccc-bounded-memory-") as tmp:
        work = Path(tmp)
        for label, cc in [
            ("gcc-libc", args.gcc),
            ("clang-libc", args.clang),
            ("candidate", candidate),
        ]:
            for arch in [[], ["-m32"]]:
                for opt in ["-O0", "-O2", "-O3", "-Os"]:
                    exe = work / "values"
                    checked(
                        [
                            cc,
                            *FLAGS,
                            *arch,
                            opt,
                            *([] if label == "candidate" else ["-fno-builtin"]),
                            FIXTURE,
                            "-o",
                            exe,
                        ]
                    )
                    checked([exe])
                    executions += 1
        # These controls must execute too; an assembly-only keep-call test can
        # miss a bad ABI, dropped argument effect, or incorrect null-zero case.
        for extra_flags, extra_env in [
            (["-fno-builtin"], {}),
            ([], {"CCC_DISABLE_PASSES": "library_fold"}),
        ]:
            checked(
                [
                    candidate,
                    *FLAGS,
                    "-O2",
                    *extra_flags,
                    FIXTURE,
                    "-o",
                    work / "disabled",
                ],
                env=ENV | extra_env,
            )
            checked([work / "disabled"])
            executions += 1
        for arch in [[], ["-m32"]]:
            driver = work / "guard-driver.o"
            checked([args.gcc, *FLAGS, *arch, "-O2", "-c", GUARD, "-o", driver])
            for opt in ["-O0", "-O2", "-O3", "-Os"]:
                obj, exe = work / "guard.o", work / "guard"
                checked(
                    [
                        candidate,
                        *FLAGS,
                        *arch,
                        opt,
                        "-DBM_NO_MAIN",
                        "-c",
                        FIXTURE,
                        "-o",
                        obj,
                    ]
                )
                checked([args.gcc, *arch, driver, obj, "-o", exe])
                checked([exe])
                executions += 1
        targets = TARGETS if args.cross else {"x86_64": TARGETS["x86_64"]}
        for arch, (driver, machine, emulator, stub) in targets.items():
            cc = candidate.parent / driver
            structural += mechanisms(cc, arch, work)
            if not args.cross:
                continue
            start = work / "start.s"
            start.write_text(stub)
            checked([cc, "-c", start, "-o", work / "start.o"])
            checked(
                [
                    cc,
                    *FLAGS,
                    "-O0",
                    "-ffreestanding",
                    "-fno-builtin",
                    "-fno-pic",
                    "-fno-pie",
                    "-c",
                    HELPERS,
                    "-o",
                    work / "helper.o",
                ]
            )
            for opt in ["-O0", "-O2", "-O3", "-Os"]:
                obj, exe = work / "cross.o", work / "cross"
                checked(
                    [cc, *FLAGS, opt, "-fno-pic", "-fno-pie", "-c", FIXTURE, "-o", obj]
                )
                checked(
                    [
                        cc,
                        "-nostdlib",
                        "-static",
                        work / "start.o",
                        obj,
                        work / "helper.o",
                        "-o",
                        exe,
                    ]
                )
                header = checked(["readelf", "-h", exe]).decode()
                segments = checked(["readelf", "-l", exe]).decode()
                if machine not in header or "INTERP" in segments:
                    raise RuntimeError(f"wrong target ELF or dynamic loader: {arch}")
                checked([*([emulator] if emulator else []), exe])
                executions += 1
        mutations = [
            ("int r=memcmp(a,b,8);", "int r=memcmp(b,a,8);", 3),
            (r'memchr("aba\0\200",c,5)', r'memchr("aba\0\200"+2,c,3)', 10),
            (r'strnlen(&"xxxabc\0def"[3],n)', r'strnlen(&"xxxabcd\0ef"[3],n)', 14),
        ]
        original = FIXTURE.read_text()
        for before, after, status in mutations:
            if original.count(before) != 1:
                raise RuntimeError(f"mutation witness drifted: {before}")
            source = work / "mutant.c"
            source.write_text(original.replace(before, after))
            checked(
                [args.gcc, *FLAGS, "-O2", "-fno-builtin", source, "-o", work / "mutant"]
            )
            checked([work / "mutant"], status=status)
        source = work / "overread.c"
        source.write_text(
            original.replace(
                "EQ(15)",
                "NI int bm_equal15(const void*a,const void*b)"
                "{return memcmp(a,b,16)==0;}",
            )
        )
        checked([args.gcc, *FLAGS, "-O2", "-c", GUARD, "-o", work / "guard-driver.o"])
        checked(
            [
                candidate,
                *FLAGS,
                "-O2",
                "-DBM_NO_MAIN",
                "-c",
                source,
                "-o",
                work / "overread.o",
            ]
        )
        checked(
            [
                args.gcc,
                work / "guard-driver.o",
                work / "overread.o",
                "-o",
                work / "overread",
            ]
        )
        checked([work / "overread"], status=-11)
    print(
        f"PASS bounded memory: {executions} executions; {structural} mechanism/policy checks; "
        f"{len(mutations) + 1} mutations detected"
    )


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"FAIL bounded memory: {error}")
