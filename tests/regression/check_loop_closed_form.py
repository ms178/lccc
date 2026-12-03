#!/usr/bin/env python3
"""Affine-loop proof: native oracles, cross-ISA execution, codegen and ablation.

Cross execution is freestanding, checks every result and effect count in C,
and uses Clang only to assemble the startup stub. It is not a QEMU timing
claim. --clang and --icx select semantic oracles; --assembler does NOT.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from check_llvm_missed_zero_choice import body, gcc_oracle_identity, run
from check_switch_cross_execute import START, select_linker

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/loop_closed_form.c"
SHORT_FOLDS = ("cf_wrap_up", "cf_wrap_down", "cf_signed_cross")
LONG_FOLDS = ("cf_long_odd", "cf_long_even", "cf_long_64", "cf_full_orbit")
OPTS = ("-O2", "-O3", "-Os")
COMMON = ("-fwrapv", "-fno-builtin", "-Wall", "-Wextra", "-Werror")
BRANCH = {
    "x86_64": re.compile(r"^(?:j\w*|loop\w*)\b"),
    "i686": re.compile(r"^(?:j\w*|loop\w*)\b"),
    "aarch64": re.compile(r"^(?:b(?:\.\w+)?|cbn?z|tbn?z)\b"),
    "riscv64": re.compile(r"^(?:b\w+|j|jr|jal|jalr|tail)\b"),
}
CALL = {
    "x86_64": re.compile(r"^call\w*\b"), "i686": re.compile(r"^call\w*\b"),
    "aarch64": re.compile(r"^(?:bl|blr)\b"), "riscv64": re.compile(r"^(?:call|jal|jalr)\b"),
}


def instructions(text, name, arch="x86_64"):
    # Clang appends a comment to labels. Preserve AArch64's #immediates;
    # only x86/RISC-V use # for comments. The shared parser requires .size.
    comment = "//" if arch == "aarch64" else "#"
    return body("\n".join(line.split(comment, 1)[0] for line in text.splitlines()), name)


def check_fold(text, name, arch, enabled):
    code = instructions(text, name, arch)
    branches = any(BRANCH[arch].match(line) for line in code)
    calls = any(CALL[arch].match(line) for line in code)
    if not code:
        raise ValueError(f"empty function: {arch} {name}")
    if enabled and (branches or calls):
        raise ValueError(f"surviving counting loop/call: {arch} {name}: {code}")
    if not enabled and not branches:
        raise ValueError(f"ablation did not restore the loop: {arch} {name}: {code}")
    return len(code)


def check_codegen(compiler, arch_flags, arch, tmp, env, off, report):
    # Prove elimination BEFORE running an enormous trip count. This is also
    # done for each long-trip oracle, not just for LCCC.
    for opt in OPTS:
        for mode, settings in (("on", env), ("off", off)):
            asm_path = tmp / "compiler.s"
            run([compiler, *arch_flags, opt, *COMMON, "-S", str(SOURCE), "-o", str(asm_path)], env=settings)
            asm = asm_path.read_text()
            for name in SHORT_FOLDS + LONG_FOLDS:
                size = check_fold(asm, name, arch, mode == "on")
                if mode == "on" and arch == "x86_64" and name != "cf_long_64" and size != 2:
                    raise ValueError(f"missed two-instruction exit value: {opt} {name}: {size}")
                report["instruction_counts"].setdefault(f"{arch} {opt} {name}", {})[mode] = size
            if not any(BRANCH[arch].match(line) for line in instructions(asm, "cf_unreachable", arch)):
                raise ValueError(f"{arch}: an unreachable residue-class bound must not become an exit")


def check_oracle_codegen(cc, arch_flags, arch, tmp, report):
    asm_path = tmp / "oracle.s"
    run([cc, *arch_flags, "-O2", *COMMON, "-S", str(SOURCE), "-o", str(asm_path)])
    asm = asm_path.read_text()
    for name in SHORT_FOLDS + LONG_FOLDS:
        # No code-size constraint on another compiler, but never let an
        # unfurled billion-trip reference hang the runtime leg.
        size = check_fold(asm, name, arch, True)
        report["instruction_counts"].setdefault(f"{arch} -O2 {name}", {})[cc] = size


def supports_m32(gcc, tmp):
    source = tmp / "probe.c"
    source.write_text("int main(void) { return 0; }\n")
    binary = tmp / "probe"
    result = subprocess.run([gcc, "-m32", str(source), "-o", str(binary)], capture_output=True, timeout=60)
    if result.returncode:
        return False
    try:
        return subprocess.run([str(binary)], capture_output=True, timeout=10).returncode == 0
    except OSError:
        return False


def modes(long_trips, env, off):
    result = [(opt, env) for opt in (OPTS if long_trips else ("-O0", "-O1", *OPTS))]
    return result if long_trips else result + [("-O2", off)]


def cross_execute(args, tmp, env, off, report):
    assembler = args.assembler or args.clang
    if not assembler:
        raise ValueError("--cross needs --assembler (assembly only) or --clang (also a semantic oracle)")
    report["cross_assembler"] = run([assembler, "--version"]).decode().splitlines()[0]
    compiler_dir = Path(shutil.which(args.compiler) or args.compiler).resolve().parent
    for arch, driver, emulation in (("aarch64", "lccc-arm", "aarch64linux"),
                                    ("riscv64", "lccc-riscv", "elf64lriscv")):
        compiler = str(compiler_dir / driver)
        linker = select_linker(arch, args.ld)
        qemu = str(args.qemu_dir / f"qemu-{arch}") if args.qemu_dir else shutil.which(f"qemu-{arch}")
        if not qemu:
            raise FileNotFoundError(f"--cross requires qemu-{arch}")
        target = f"--target={arch}-linux-gnu"
        check_codegen(compiler, [], arch, tmp, env, off, report)
        if args.clang:
            check_oracle_codegen(args.clang, [target], arch, tmp, report)
        start = tmp / "start.s"
        startup = tmp / "start.o"
        start.write_text(START[arch])
        run([assembler, target, "-c", str(start), "-o", str(startup)])
        obj, binary = tmp / "test.o", tmp / "test"
        for long_trips in (False, True):
            defines = ["-DCLOSED_FORM_LONG_TRIPS"] if long_trips else []
            variants = [(compiler, opt, settings) for opt, settings in modes(long_trips, env, off)]
            if args.clang:
                variants.append((args.clang, "-O2", env))
            for cc, opt, settings in variants:
                cross_flags = [target, "-ffreestanding", "-fno-pic", "-fno-pie", "-fno-stack-protector"] if cc == args.clang else []
                # -c exercises LCCC's assembler too, not merely Clang's.
                run([cc, *cross_flags, opt, *COMMON, *defines, "-c", str(SOURCE), "-o", str(obj)], env=settings)
                run([*linker, "-m", emulation, "-static", "-e", "_start", str(startup), str(obj), "-o", str(binary)])
                run([qemu, str(binary)])  # C self-checks, including effect counts; printf is a stub.
                report["runtime_modes"].append({"arch": arch, "compiler": cc, "opt": opt,
                                                "long_trips": long_trips, "disabled": settings is off,
                                                "validation": "freestanding self-check (not a timing)"})


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=os.environ.get("CCC", str(ROOT / "target/fastbuild/lccc")))
    ap.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    ap.add_argument("--clang", help="exact Clang 23.1.6 semantic oracle")
    ap.add_argument("--icx", help="authenticated Intel ICX 2026.2 semantic oracle (x86-64 only)")
    ap.add_argument("--cross", action="store_true", help="require AArch64 and RV64 execution")
    ap.add_argument("--assembler", help="cross assembler only; NOT a semantic oracle")
    ap.add_argument("--ld", help="GNU-compatible linker supporting both cross targets")
    ap.add_argument("--qemu-dir", type=Path)
    ap.add_argument("--report", type=Path)
    ap.add_argument("--self-test", action="store_true", help="run parser/negative-control tests without compilers")
    args = ap.parse_args()
    # Every ordinary invocation also exercises the rejection tests.
    from test_check_loop_closed_form import self_test
    self_test()
    if args.self_test:
        return
    gcc_oracle_identity(run([args.gcc, "-dumpfullversion"]).decode().strip())
    if args.clang and run([args.clang, "-dumpversion"]).decode().strip() != "23.1.6":
        raise ValueError("requires exact Clang 23.1.6; --assembler does not make an oracle claim")
    if args.icx and not re.search(r"\b2026\.2(?:\.\d+)?\b", run([args.icx, "--version"]).decode()):
        raise ValueError("requires Intel ICX 2026.2")
    compilers = [args.gcc] + ([args.clang] if args.clang else []) + ([args.icx] if args.icx else [])
    report = {
        "oracles": {cc: run([cc, "--version"]).decode().splitlines()[0] for cc in compilers},
        "instruction_counts": {}, "runtime_modes": [],
        "cross_runtime": "required" if args.cross else "not requested",
    }
    env = os.environ | {"CCC_VERIFY_IR": "abort", "CCC_VALIDATE_SSA": "1", "CCC_VERIFY_REGALLOC": "1"}
    env.pop("CCC_DISABLE_PASSES", None)
    off = env | {"CCC_DISABLE_PASSES": "loop_closed_form"}
    with tempfile.TemporaryDirectory(prefix="lccc-closed-form-") as tmp_name:
        tmp = Path(tmp_name)
        for arch_flags, arch in (([], "x86_64"), (["-m32"], "i686")):
            check_codegen(args.compiler, arch_flags, arch, tmp, env, off, report)
        arches = [([], "x86_64")]
        if supports_m32(args.gcc, tmp):
            arches.append((["-m32"], "i686"))
            report["m32_runtime"] = "enabled"
        else:
            report["m32_runtime"] = "skipped: GCC cannot link/run -m32; assembly contracts still checked"
        if args.icx:
            report["icx_m32"] = "not supported by the ICX Linux compiler; GCC and Clang remain i686 oracles"
        for arch_flags, arch in arches:
            oracles = [cc for cc in compilers if arch == "x86_64" or cc != args.icx]
            for cc in oracles:
                check_oracle_codegen(cc, arch_flags, arch, tmp, report)
            expected = {}
            for long_trips in (False, True):
                defines = ["-DCLOSED_FORM_LONG_TRIPS"] if long_trips else []
                for cc in oracles:
                    binary = tmp / "oracle"
                    run([cc, *arch_flags, "-O2", *COMMON, *defines, str(SOURCE), "-o", str(binary)])
                    result = run([str(binary)])
                    if long_trips in expected and result != expected[long_trips]:
                        raise ValueError(f"oracle disagreement: {arch}, long={long_trips}")
                    expected[long_trips] = result
                for opt, settings in modes(long_trips, env, off):
                    binary = tmp / "compiled"
                    run([args.compiler, *arch_flags, opt, *COMMON, *defines, str(SOURCE), "-o", str(binary)], env=settings)
                    if run([str(binary)]) != expected[long_trips]:
                        raise ValueError(f"runtime mismatch: {arch} {opt}, long={long_trips}, disabled={settings is off}")
                    report["runtime_modes"].append({"arch": arch, "compiler": args.compiler, "opt": opt,
                                                    "long_trips": long_trips, "disabled": settings is off})
            report[f"{arch}_checksums"] = {str(k): v.decode().strip() for k, v in expected.items()}
        if args.cross:
            cross_execute(args, tmp, env, off, report)
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(f"PASS loop closed form: {len(report['runtime_modes'])} runtime modes; m32={report['m32_runtime']}; cross={report['cross_runtime']}")
    for name in SHORT_FOLDS + LONG_FOLDS:
        print(name, report["instruction_counts"][f"x86_64 -O2 {name}"])
    if os.environ.get("GITHUB_ACTIONS") == "true":
        # Check annotations remain accessible through the REST API even
        # when the reviewer cannot download raw Actions logs/artifacts.
        summary = {
            "oracles": report["oracles"], "runtime_modes": len(report["runtime_modes"]),
            "targets": sorted({mode["arch"] for mode in report["runtime_modes"]}),
            "x86_64_O2": {name: report["instruction_counts"][f"x86_64 -O2 {name}"]
                          for name in SHORT_FOLDS + LONG_FOLDS},
            "timing_claim": False,
        }
        message = json.dumps(summary, separators=(",", ":")).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print(f"::notice title=Affine loop evidence::{message}")


if __name__ == "__main__":

    main()
