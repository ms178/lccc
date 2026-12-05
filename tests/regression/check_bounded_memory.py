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
ISA = ROOT / "tests/regression/fixtures/library_fold/bounded_memory_isa.c"
ZERO = ROOT / "tests/regression/fixtures/library_fold/bounded_memory_zero.c"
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
    "bm_head_literal": "memchr",
    "bm_head_literal_reverse": "memchr",
    "bm_length": "strnlen",
    "bm_empty": "strnlen",
    "bm_bound": "memchr",
    "bm_needle": "memchr",
    "bm_order8": "memcmp",
    "bm_equal15": "memcmp",
    "bm_equal31": "memcmp",
    "bm_equal32": "memcmp",
    "bm_equal33": "memcmp",
    "bm_equal47": "memcmp",
    "bm_equal48": "memcmp",
    "bm_equal49": "memcmp",
    "bm_equal63": "memcmp",
    "bm_equal64": "memcmp",
    "bm_bcmp31": "bcmp",
    "bm_bcmp64": "bcmp",
}
RETAIN = {
    "bm_equal65": "memcmp",
    "bm_equal128": "memcmp",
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
                "bm_bcmp64",
                "bm_equal33",
                "bm_equal47",
                "bm_equal48",
                "bm_equal49",
                "bm_equal63",
                "bm_equal64",
                "bm_needle",
            }
            target_keep = arch != "x86_64" and name in {
                "bm_order8",
                "bm_equal31",
                "bm_equal32",
                "bm_bcmp31",
                "bm_bcmp64",
                "bm_equal33",
                "bm_equal47",
                "bm_equal48",
                "bm_equal49",
                "bm_equal63",
                "bm_equal64",
            }
            guarded_head = name in {"bm_head", "bm_head_reverse"}
            keep = bool(
                extra_flags or extra_env or size_keep or target_keep or guarded_head
            )
            if has_call(text, name, callee) != keep:
                raise RuntimeError(
                    f"mechanism {arch}/{opt}/{extra_flags}/{extra_env}/{name}: expected call={keep}\n"
                    + body(text, name)
                )
            if (
                guarded_head
                and arch in {"x86_64", "i686"}
                and opt == "-O2"
                and not extra_flags
                and not extra_env
            ):
                code = body(text, name)
                if not re.search(
                    r"\b(?:movzbl|cmpb|movb)\b[^\n]*\(", code
                ) or not re.search(r"\bj(?:e|ne|z|nz)\b", code):
                    raise RuntimeError(
                        f"{arch}/{name}: missing nonzero fast path or guard"
                    )
                count += 1
            count += 1
        for name, callee in RETAIN.items():
            if not has_call(text, name, callee):
                raise RuntimeError(
                    f"negative control lost call: {arch}/{opt}/{name}\n"
                    + body(text, name)
                )
            count += 1
    return count


def isa_controls(cc, work):
    executions = structural = 0
    for flags, enabled in [
        (["-mno-sse2"], False),
        (["-mno-sse"], False),
        (["-mgeneral-regs-only"], False),
        (["-mno-sse2", "-msse"], False),
        (["-msse2", "-mno-sse2"], False),
        (["-mno-sse2", "-msse2", "-mno-avx"], True),
        (["-march=x86-64", "-mno-avx"], True),
    ]:
        asm, exe = work / "isa.s", work / "isa"
        checked([cc, *FLAGS, "-O2", *flags, "-DBM_NO_MAIN", "-S", FIXTURE, "-o", asm])
        text = asm.read_text()
        for name, packed in [
            ("bm_equal31", enabled),
            ("bm_equal64", enabled),
            ("bm_equal64_sse2", True),
            ("bm_equal64_no_sse", False),
        ]:
            code = body(text, name)
            keep = not packed and name != "bm_equal31"
            if has_call(text, name, "memcmp") != keep or ("xmm" in code) != packed:
                raise RuntimeError(
                    f"ISA policy {flags}/{name}, expected packed={packed}:\n{code}"
                )
            if re.search(r"%[yz]mm|\bv(?:mov|pcmpeq|pand)", code):
                raise RuntimeError(
                    f"SSE2 baseline gained a wider/VEX instruction: {name}"
                )
            structural += 1
        checked([cc, *FLAGS, "-O2", *flags, FIXTURE, "-o", exe])
        checked([exe])
        executions += 1
    return executions, structural


def wide_packet_contract(cc, gcc, work):
    """Compile the permission matrix everywhere; execute AVX2 only when every
    host CPU advertises it. QEMU timings are never a substitute for this.
    """
    flags_rows = [
        set(line.split(":", 1)[1].split())
        for line in Path("/proc/cpuinfo").read_text().splitlines()
        if line.startswith("flags")
    ]
    native = bool(flags_rows) and all("avx2" in row for row in flags_rows)
    executions = structural = mutations = 0
    driver = work / "wide-guard-driver.o"
    checked([gcc, *FLAGS, "-O2", "-c", GUARD, "-o", driver])
    for flags, wide in [
        (["-mavx2"], True),
        (["-mavx2", "-mno-avx2"], False),
        (["-mavx2", "-mno-avx"], False),
        (["-mno-avx2", "-mavx2"], True),
        (["-mno-avx", "-mavx2"], True),
    ]:
        for opt in ("-O2", "-O3"):
            asm = work / "wide.s"
            checked([cc, *FLAGS, *flags, opt, "-DBM_NO_MAIN", "-S", FIXTURE, "-o", asm])
            text = asm.read_text()
            for name, wanted in [
                ("bm_equal32", wide),
                ("bm_equal64", wide),
                ("bm_equal31", False),
                ("bm_equal33", False),
                ("bm_equal64_no_avx2", False),
                ("bm_equal64_avx2", True),
            ]:
                code = body(text, name)
                if ("%ymm" in code) != wanted or has_call(text, name, "memcmp"):
                    raise RuntimeError(
                        f"wide packet permission {flags}/{opt}/{name}: {code}"
                    )
                if wanted and "vzeroupper" not in code:
                    raise RuntimeError(f"{name}: missing caller transition cleanup")
                structural += 1
            if not native:
                continue
            exe = work / "wide-values"
            checked([cc, *FLAGS, *flags, opt, "-DBM_RUN_AVX2", FIXTURE, "-o", exe])
            checked([exe])
            obj = work / "wide-guard.o"
            checked([cc, *FLAGS, *flags, opt, "-DBM_NO_MAIN", "-c", FIXTURE, "-o", obj])
            checked([gcc, driver, obj, "-o", exe])
            checked([exe])
            executions += 2
    if native:
        source = work / "wide-overread.c"
        original = FIXTURE.read_text()
        if original.count("EQ(32)") != 1:
            raise RuntimeError("wide overread mutation witness drifted")
        source.write_text(
            original.replace(
                "EQ(32)",
                "NI int bm_equal32(const void*a,const void*b)"
                "{return memcmp(a,b,64)==0;}",
            )
        )
        checked(
            [
                cc,
                *FLAGS,
                "-O2",
                "-mavx2",
                "-DBM_NO_MAIN",
                "-c",
                source,
                "-o",
                work / "wide-overread.o",
            ]
        )
        checked([gcc, driver, work / "wide-overread.o", "-o", work / "wide-overread"])
        checked([work / "wide-overread"], status=-11)
        mutations += 1
    return executions, structural, mutations


def null_observation_contract(cc, work):
    """Pin the explicit guard in native assembly; the separate QEMU test
    executes mapped guest zero without changing the host's mmap policy.
    """
    checks = 0

    def has_pointer_comparison(code):
        return re.search(r"\b(?:cmp|test)q\b[^\n]*%rdi", code) is not None

    for opt in ("-O2", "-O3"):
        outputs = []
        for flags in ([], ["-fno-delete-null-pointer-checks"]):
            asm = work / "null-policy.s"
            checked([cc, *FLAGS, opt, *flags, "-DBM_NO_MAIN", "-S", FIXTURE, "-o", asm])
            text = asm.read_text()
            outputs.append(text)
            for name in ("bm_head", "bm_head_reverse"):
                if not has_pointer_comparison(body(text, name)):
                    raise RuntimeError(
                        f"{name}/{opt}: dereference used as a nonnull proof"
                    )
                checks += 1
            for name in ("bm_head_literal", "bm_head_literal_reverse"):
                code = body(text, name)
                if re.search(r"\b(?:cmp|test)q\b|\(%", code):
                    raise RuntimeError(
                        f"{name}/{opt}: proven-literal predicate regressed: {code}"
                    )
                checks += 1
        if outputs[0] != outputs[1]:
            raise RuntimeError(f"{opt}: null-check off-request must remain inert")
        checks += 1
    mutation = work / "head-no-null.c"
    mutation.write_text(
        "int bm_head(const void *a,int c) { "
        "return *(const unsigned char *)a==(unsigned char)c; }\n"
    )
    asm = work / "head-no-null.s"
    checked([cc, *FLAGS, "-O2", "-S", mutation, "-o", asm])
    if has_pointer_comparison(body(asm.read_text(), "bm_head")):
        raise RuntimeError(
            "null-check mechanism ratchet cannot distinguish a direct byte test"
        )
    return checks


def mapped_zero_contract(candidate, gcc, clang, work):
    driver = work / "zero-driver.o"
    checked(
        [
            gcc,
            *FLAGS,
            "-m32",
            "-O2",
            "-fno-builtin",
            "-fno-delete-null-pointer-checks",
            "-c",
            ZERO,
            "-o",
            driver,
        ]
    )
    executions = 0
    for cc in (candidate, gcc, clang):
        for opt in ("-O0", "-O2", "-O3", "-Os"):
            for flags in ([], ["-fno-delete-null-pointer-checks"]):
                obj, exe = work / "zero.o", work / "zero"
                # This tests LCCC's mapped-zero extension against actual
                # libc. Clang's builtin head fold does not honor it, so that
                # optimizer is not a contractual oracle for address zero.
                builtin = [] if cc == candidate else ["-fno-builtin"]
                checked(
                    [
                        cc,
                        *FLAGS,
                        "-m32",
                        opt,
                        *flags,
                        *builtin,
                        "-DBM_NO_MAIN",
                        "-c",
                        FIXTURE,
                        "-o",
                        obj,
                    ]
                )
                checked([gcc, "-m32", driver, obj, "-o", exe])
                checked(["qemu-i386", "-B", "0x200000000", exe])
                executions += 1
    # The formerly shipped pointer-select shape still has a pointer compare
    # but gets a late match at guest zero wrong. Detect it by execution.
    original = FIXTURE.read_text()
    before = "return memchr(a,c,1024)==a;"
    if original.count(before) != 1:
        raise RuntimeError("mapped-zero mutation witness drifted")
    source = work / "zero-mutant.c"
    source.write_text(
        original.replace(
            before,
            "const void *found="
            "*(const unsigned char *)a==(unsigned char)c?a:(const void *)0; return found==a;",
        )
    )
    checked(
        [
            gcc,
            *FLAGS,
            "-m32",
            "-O2",
            "-fno-builtin",
            "-fno-delete-null-pointer-checks",
            "-DBM_NO_MAIN",
            "-c",
            source,
            "-o",
            work / "zero-mutant.o",
        ]
    )
    checked([gcc, "-m32", driver, work / "zero-mutant.o", "-o", work / "zero-mutant"])
    checked(["qemu-i386", "-B", "0x200000000", work / "zero-mutant"], status=1)
    return executions


def scoped_isa_contract(candidate, gcc, clang, work):
    executions = diagnostics = 0
    for flag in ("-mno-sse", "-mno-sse2", "-mgeneral-regs-only"):
        for cc in (candidate, gcc, clang):
            for opt in ("-O0", "-O2", "-O3", "-Os"):
                exe = work / "explicit-isa"
                checked([cc, *FLAGS, flag, opt, ISA, "-o", exe])
                checked([exe])
                executions += 1
        # A granted function cannot exempt its ungranted neighbor. Appending
        # live FP must still fail and name the neighbor, not the valid grant.
        source = work / "neighbor.c"
        source.write_text(
            ISA.read_text() + "\ndouble neighbor(double x) { return x+x; }\n"
        )
        result = subprocess.run(
            [
                str(candidate),
                *FLAGS,
                flag,
                "-O2",
                "-S",
                str(source),
                "-o",
                str(work / "neighbor.s"),
            ],
            env=ENV,
            capture_output=True,
            timeout=90,
        )
        if (
            result.returncode != 1
            or b"neighbor" not in result.stderr
            or b"SSE" not in result.stderr
            or b"warning" in result.stderr
        ):
            raise RuntimeError(
                f"ungranted neighbor did not fail closed ({flag}): {result.stderr!r}"
            )
        diagnostics += 1
    return executions, diagnostics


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
    executions = structural = diagnostics = 0
    wide_executions = wide_mutations = 0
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
        if args.cross:
            executions += mapped_zero_contract(candidate, args.gcc, args.clang, work)
        wide_executions, wide_structural, wide_mutations = wide_packet_contract(
            candidate, args.gcc, work
        )
        executions += wide_executions
        structural += wide_structural
        structural += null_observation_contract(candidate, work)
        scoped_executions, diagnostics = scoped_isa_contract(
            candidate, args.gcc, args.clang, work
        )
        executions += scoped_executions
        isa_executions, isa_structural = isa_controls(candidate, work)
        executions += isa_executions
        structural += isa_structural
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
        # Both scalar and SIMD terminal accesses have a live guard-page
        # mutation. A tail load that strays one byte must really fault.
        for length in (15, 33):
            source = work / "overread.c"
            witness = f"EQ({length})"
            if original.count(witness) != 1:
                raise RuntimeError(f"guard mutation witness drifted: {witness}")
            source.write_text(
                original.replace(
                    witness,
                    f"NI int bm_equal{length}(const void*a,const void*b)"
                    f"{{return memcmp(a,b,{length + 1})==0;}}",
                )
            )
            checked(
                [args.gcc, *FLAGS, "-O2", "-c", GUARD, "-o", work / "guard-driver.o"]
            )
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
        f"{diagnostics} scoped-ISA diagnostics; "
        f"{len(mutations) + 3 + int(args.cross) + wide_mutations} mutations detected; "
        f"{wide_executions} native AVX2 execution cells"
    )


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"FAIL bounded memory: {error}")
