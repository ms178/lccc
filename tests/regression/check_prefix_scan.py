#!/usr/bin/env python3
"""Prefix-scan correctness, firing/refusal, policy and exact vendor contracts.

QEMU is a correctness test, never a performance result. A local assembler may
be supplied independently of the exact Clang 23.1.6 semantic comparator.
"""
from __future__ import annotations

import argparse
import hashlib
from collections import Counter
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

from check_switch_cross_execute import START, select_linker

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/vectorize_prefix_scan.c"
STENCIL_SOURCE = ROOT / "tests/regression/vectorize_stencil_affine.c"
POSITIVE = {
    "scan_add32", "scan_xor32", "scan_or32", "scan_and32", "scan_add16", "scan_adds16",
    "scan_xor16", "scan_xors16", "scan_or16", "scan_and16", "scan_add_unsigned",
    "scan_add_size", "scan_add_long", "scan_add_start3", "scan_exadd32", "scan_exxor32",
    "scan_exor32", "scan_exadd16", "scan_exadds16", "scan_inplace", "scan_restrict", "scan_fixed257",
}
SCAN_COUNTS = {name: 1 for name in POSITIVE}
SCAN_COUNTS.update({"scan_two_loops": 2, "scan_map_between": 2, "scan_after_volatile": 1})
POSITIVE = set(SCAN_COUNTS)
NEGATIVE = {"scan_sub32", "scan_volatile", "scan_store_before_load", "scan_truncated_address", "scan_conditional"}
TRACE = re.compile(r"^\[VEC-SCAN\] fn=(\S+) ", re.MULTILINE)
COMMON = ["-fno-strict-aliasing", "-Wall", "-Wextra", "-Werror"]
EXPECTED = "prefix-scan 785f06caf3167df2 21671"


def run(command: list[str], env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
    result = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
    if result.returncode or re.search(r"\bwarning:", result.stderr, re.IGNORECASE):
        raise RuntimeError(f"{command!r} exit={result.returncode}\n{result.stdout}\n{result.stderr}")
    return result


def clean_env() -> dict[str, str]:
    # The positive gate must not inherit an ablation, ISA override or dump
    # mode from the caller. Preserve unrelated toolchain/linker configuration.
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CCC_", "LCCC_"))}
    return env | {"CCC_VERIFY_IR": "abort", "CCC_VALIDATE_SSA": "1", "CCC_VERIFY_REGALLOC": "1"}


def validate_trace(stderr: str, enabled: bool) -> None:
    got = Counter(TRACE.findall(stderr))
    want = Counter(SCAN_COUNTS) if enabled else Counter()
    if got != want:
        raise ValueError(f"scan firing/refusal mismatch: expected {dict(want)}, got {dict(got)}")


def function(text: str, name: str) -> str:
    match = re.search(rf"^{re.escape(name)}:.*?^\s*\.size\s+{re.escape(name)}\s*,", text, re.MULTILINE | re.DOTALL)
    if not match:
        raise ValueError(f"missing assembly function {name}")
    return match.group(0)


def codegen(compiler: str, flags: list[str], arch: str, enabled: bool, tmp: Path,
            env: dict[str, str]) -> None:
    output = tmp / "scan.s"
    result = run([compiler, *flags, *COMMON, "-DPREFIX_SCAN_KERNELS_ONLY", "-S", str(SOURCE), "-o", str(output)],
                 env | {"LCCC_DEBUG_VECTORIZE": "1"})
    validate_trace(result.stderr, enabled)
    text = output.read_text()
    # A trace alone does not prove the packed IR survived lowering. Pin a
    # machine instruction in each actual positive function, and its absence
    # in the refusal controls. AND uses idempotent shuffles, not zero padding.
    for name in POSITIVE | NEGATIVE:
        body = function(text, name)
        packed = bool(re.search(r"\b(?:v?pslldq|v?paddd|v?pand)\b", body)) if arch == "x86_64" else bool(re.search(r"\b(?:ext|ushll|sshll)\b", body))
        if enabled and name in POSITIVE:
            if arch == "aarch64" and name in {"scan_and32", "scan_and16"}:
                packed = bool(re.search(r"\band\s+v\d+\.16b", body))
            if not packed:
                raise ValueError(f"{arch} {name}: scan trace without packed machine code")
        elif name in NEGATIVE and packed:
            raise ValueError(f"{arch} {name}: refused scan emitted scan machinery")
    if arch == "x86_64" and "-mno-avx" in flags and re.search(r"^\s+v\w+\s", text, re.MULTILINE):
        raise ValueError("SSE2-only scan emitted a VEX instruction")


def stencil_codegen(compiler: str, flags: list[str], arch: str, packed: bool, tmp: Path,
                    env: dict[str, str]) -> None:
    output = tmp / "stencil.s"
    run([compiler, *flags, *COMMON, "-ffp-contract=off", "-DSTENCIL_AFFINE_KERNELS_ONLY", "-S",
         str(STENCIL_SOURCE), "-o", str(output)], env)
    text = output.read_text()
    if arch == "x86_64":
        positive = {"stencil_linear", "stencil_unsigned", "stencil_bounded_u8"}
        negative = {"stencil_wrap_u8", "stencil_wrap_i8", "stencil_wrap_u16", "stencil_wrap_store", "stencil_recip_wrap"}
        for name in positive | negative:
            emitted = bool(re.search(r"\b(?:v?addps|v?addpd)\b", function(text, name)))
            if emitted != (packed and name in positive):
                raise ValueError(f"{name}: stencil affine proof/codegen contract failed, packed={emitted}")
    if "-mno-avx" in flags and re.search(r"^\s+v\w+\s", text, re.MULTILINE):
        raise ValueError("SSE2-only stencil emitted VEX")


def stencil_oracle_flags(intel: bool) -> list[str]:
    # ICX defaults permit value-unsafe FP optimization. Match the repository's
    # strict FP oracle policy; combining fp-model with ffp-contract produces
    # an overriding-option warning, so do not suppress that warning or mix them.
    return ["-fno-fast-math", "-fp-model=strict"] if intel else ["-fno-fast-math", "-ffp-contract=off"]



def diagnose_stencil_oracle(cc: str, gcc: str, tmp: Path, env: dict[str, str], failure: str) -> None:
    """Collect controls without accepting any as a replacement for strict O2.

    Checks' generic error summarizer omits long diagnostic tails. Send the
    complete controls and minimal assembly through the existing hashed packet
    transport before the caller re-raises the original failure.
    """
    probe = ROOT / "tests/regression/fixtures/stencil_signed_cast_probe.c"
    fp = stencil_oracle_flags(True)
    records = []
    binary = tmp / "oracle-probe"
    for source in [STENCIL_SOURCE, probe]:
        for opt, extra in [("-O0", []), ("-O1", []), ("-O2", []),
                           ("-O2", ["-fno-vectorize", "-fno-slp-vectorize"]),
                           ("-O2", ["-fwrapv"]), ("-O2", ["-fno-strict-overflow"])]:
            flags = [opt, *COMMON, *fp, *extra]
            record = {"source": str(source.relative_to(ROOT)), "flags": flags}
            try:
                run([cc, *flags, str(source), "-o", str(binary)], env)
                result = subprocess.run([str(binary)], cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
                record.update(exit=result.returncode, stdout=result.stdout, stderr=result.stderr)
            except RuntimeError as error:
                record["producer_error"] = str(error)
            records.append(record)
    driver, kernel = tmp / "probe-driver.o", tmp / "probe-kernel.o"
    run([gcc, "-O2", *COMMON, *stencil_oracle_flags(False), "-DSTENCIL_PROBE_DRIVER_ONLY", "-c", str(probe), "-o", str(driver)], env)
    split = []
    for opt in ["-O0", "-O2"]:
        flags = [opt, *COMMON, *fp]
        run([cc, *flags, "-DSTENCIL_PROBE_KERNELS_ONLY", "-c", str(probe), "-o", str(kernel)], env)
        run([gcc, str(driver), str(kernel), "-o", str(binary)], env)
        result = subprocess.run([str(binary)], cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
        split.append({"kernel_flags": flags, "driver": "GCC 16.2 O2, separate TU, no LTO",
                      "exit": result.returncode, "stdout": result.stdout, "stderr": result.stderr})
    asm = tmp / "probe.s"
    run([cc, "-O2", *COMMON, *fp, "-DSTENCIL_PROBE_KERNELS_ONLY", "-S", str(probe), "-o", str(asm)], env)
    diagnosis = {"git_head": run(["git", "rev-parse", "HEAD"]).stdout.strip(),
                 "version": run([cc, "--version"]).stdout.splitlines()[0],
                 "source_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in [STENCIL_SOURCE, probe]},
                 "original_failure": failure, "controls": records, "separate_driver": split,
                 "minimal_assembly": function(asm.read_text(), "stencil_i8_probe"),
                 "scope": "diagnostic only; strict O2 remains mandatory and the job remains failed"}
    print("Stencil oracle diagnosis: " + json.dumps(diagnosis), flush=True)
    if os.environ.get("GITHUB_ACTIONS") == "true":
        sys.path.insert(0, str(ROOT / "scripts"))
        from benchmark_prefix_scans import pack_receipt
        for packet in pack_receipt({"diagnosis": diagnosis, "results": {}}):
            message = json.dumps(packet, separators=(",", ":"))
            print(f"::notice title=Stencil oracle diagnosis {packet['part'] + 1}/{packet['parts']}::{message}", flush=True)


def self_test() -> None:
    valid = "\n".join(f"[VEC-SCAN] fn={name} U32 Add inclusive prefix, Distance guard" for name in sorted(POSITIVE) for _ in range(SCAN_COUNTS[name]))
    validate_trace(valid, True)
    validate_trace("", False)
    for broken, enabled in [("", True), (valid, False), (valid + "\n" + valid.splitlines()[0], True),
                            (valid.replace("fn=scan_add32 ", "fn=scan_sub32 "), True)]:
        try:
            validate_trace(broken, enabled)
        except ValueError:
            continue
        raise AssertionError("trace negative control was accepted")
    try:
        function("scan_add32:\nret\n", "scan_add32")
    except ValueError:
        pass
    else:
        raise AssertionError("truncated assembly accepted")
    # A failed producer with convincing stdout must never pass the gate.
    try:
        run([sys.executable, "-c", "print('prefix-scan ok'); raise SystemExit(7)"])
    except RuntimeError:
        pass
    else:
        raise AssertionError("failing producer accepted")
    assert stencil_oracle_flags(True) == ["-fno-fast-math", "-fp-model=strict"]
    assert stencil_oracle_flags(False) == ["-fno-fast-math", "-ffp-contract=off"]
    print("prefix-scan harness negative controls PASS (6); strict FP option policy PASS")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=str(ROOT / "target/fastbuild/lccc"))
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--clang", help="exact Clang 23.1.6 semantic oracle")
    ap.add_argument("--icx", help="authenticated ICX 2026.2 semantic oracle")
    ap.add_argument("--cross", action="store_true")
    ap.add_argument("--assembler", help="cross assembly only, not a semantic oracle")
    ap.add_argument("--ld")
    ap.add_argument("--qemu-dir", type=Path)
    ap.add_argument("--report", type=Path)
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()
    self_test()
    if args.self_test:
        return
    if run([args.gcc, "-dumpfullversion"]).stdout.strip() != "16.2.0":
        raise ValueError("GCC 16.2.0 is required")
    if args.clang and run([args.clang, "-dumpversion"]).stdout.strip() != "23.1.6":
        raise ValueError("exact Clang 23.1.6 required; use --assembler for other assembly-only tools")
    if args.icx and not re.search(r"\b2026\.2(?:\.\d+)?\b", run([args.icx, "--version"]).stdout):
        raise ValueError("ICX 2026.2 required")
    compilers = [args.gcc] + ([args.clang] if args.clang else []) + ([args.icx] if args.icx else [])
    report = {"git_head": run(["git", "rev-parse", "HEAD"]).stdout.strip(),
              "source_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in [SOURCE, STENCIL_SOURCE]},
              "oracles": {cc: run([cc, "--version"]).stdout.splitlines()[0] for cc in compilers},
              "checksum": EXPECTED, "runtime": [], "codegen": [], "cross": "not requested",
              "stencil_affine": {"runtime": [], "expected": "stencil-affine ok", "no_simd": "not run: floating-point fixture"}}
    env = clean_env()
    with tempfile.TemporaryDirectory(prefix="lccc-prefix-scan-") as td:
        tmp = Path(td)
        binary = tmp / "test"
        for cc in compilers:
            print(f"prefix-scan exact oracle {cc}", flush=True)
            run([cc, "-O2", *COMMON, "-D_GNU_SOURCE", str(SOURCE), "-o", str(binary)], env)
            if run([str(binary)], env).stdout.strip() != EXPECTED:
                raise ValueError(f"{cc}: oracle checksum disagreement")
            report["runtime"].append({"compiler": cc, "arch": "x86_64", "mode": "oracle"})
            fp_flags = stencil_oracle_flags(cc == args.icx)
            report["stencil_affine"].setdefault("oracle_flags", {})[cc] = fp_flags
            run([cc, "-O2", *COMMON, *fp_flags, str(STENCIL_SOURCE), "-o", str(binary)], env)
            print(f"stencil-affine exact oracle {cc} {fp_flags}", flush=True)
            try:
                oracle_output = run([str(binary)], env).stdout.strip()
            except RuntimeError as error:
                if cc == args.icx:
                    diagnose_stencil_oracle(cc, args.gcc, tmp, env, str(error))
                raise RuntimeError(f"strict stencil oracle {cc} failed: {error}") from error
            if oracle_output != "stencil-affine ok":
                raise ValueError(f"{cc}: stencil affine oracle disagreement")
            report["stencil_affine"]["runtime"].append({"compiler": cc, "mode": "oracle"})
            if cc == args.icx:
                # Keep the original failing configuration as a labeled model
                # control, not the strict oracle. Only the diagnostic ordered-
                # sum trap is an accepted negative control; other crashes fail.
                run([cc, "-O2", *COMMON, "-ffp-contract=off", str(STENCIL_SOURCE), "-o", str(binary)], env)
                probe = subprocess.run([str(binary)], cwd=ROOT, env=env, capture_output=True, text=True, timeout=120)
                if (probe.returncode and (probe.returncode != -4 or "stencil-affine ordered sum got=" not in probe.stderr)) or (not probe.returncode and probe.stdout.strip() != "stencil-affine ok"):
                    raise RuntimeError(f"unexpected ICX default-model control failure: {probe.returncode} {probe.stdout} {probe.stderr}")
                observation = {"flags": ["-ffp-contract=off"], "exit": probe.returncode,
                               "stdout": probe.stdout.strip(), "stderr": probe.stderr.strip(),
                               "scope": "non-strict FP model control, NOT the strict semantic oracle"}
                report["stencil_affine"]["icx_default_model_control"] = observation
                print("ICX default FP-model control: " + json.dumps(observation), flush=True)
        variants = [
            ("sse2", ["-O2", "-mno-avx", "-mno-sse4.1"], {}, True),
            ("avx2", ["-O2", "-march=x86-64-v3"], {}, True),
            ("o3", ["-O3"], {}, True),
            ("ablation", ["-O2"], {"CCC_DISABLE_PASSES": "prefix_scan"}, False),
            ("master-off", ["-O2", "-fno-tree-vectorize"], {}, False),
            ("loop-off", ["-O2", "-fno-tree-loop-vectorize"], {}, False),
            ("slp-off", ["-O2", "-fno-tree-slp-vectorize"], {}, True),
            ("no-simd", ["-O2", "-mgeneral-regs-only"], {}, False),
            ("i686", ["-O2", "-m32"], {}, False),
        ]
        for name, flags, overrides, enabled in variants:
            settings = env | overrides
            arch = "i686" if "-m32" in flags else "x86_64"
            codegen(args.compiler, flags, arch, enabled, tmp, settings)
            run([args.compiler, *flags, *COMMON, "-D_GNU_SOURCE", str(SOURCE), "-o", str(binary)], settings)
            got = run([str(binary)], settings).stdout.strip()
            if got != EXPECTED:
                raise ValueError(f"{name}: checksum {got!r}, expected {EXPECTED!r}")
            report["runtime"].append({"compiler": args.compiler, "arch": arch, "mode": name})
            report["codegen"].append({"mode": name, "transforms": sum(SCAN_COUNTS.values()) if enabled else 0})
            print(f"prefix-scan {name} PASS ({EXPECTED})", flush=True)
            if name != "no-simd":
                stencil_codegen(args.compiler, flags, arch, name not in {"master-off", "loop-off", "i686"}, tmp, settings)
                run([args.compiler, *flags, *COMMON, "-ffp-contract=off", str(STENCIL_SOURCE), "-o", str(binary)], settings)
                if run([str(binary)], settings).stdout.strip() != "stencil-affine ok":
                    raise ValueError(f"{name}: stencil affine runtime disagreement")
                report["stencil_affine"]["runtime"].append({"compiler": args.compiler, "mode": name})
                print(f"stencil-affine {name} PASS", flush=True)
        if args.cross:
            assembler = args.assembler or args.clang
            if not assembler:
                raise ValueError("--cross needs --assembler or exact --clang")
            report["cross"] = "freestanding self-check under QEMU; not timings"
            report["assembler_only"] = run([assembler, "--version"]).stdout.splitlines()[0]
            compiler_dir = Path(shutil.which(args.compiler) or args.compiler).resolve().parent
            for arch, driver, emulation in [("aarch64", "lccc-arm", "aarch64linux"), ("riscv64", "lccc-riscv", "elf64lriscv")]:
                cc = str(compiler_dir / driver)
                qemu = str(args.qemu_dir / f"qemu-{arch}") if args.qemu_dir else shutil.which(f"qemu-{arch}")
                if not qemu:
                    raise ValueError(f"qemu-{arch} required")
                start = tmp / "start.s"
                startup = tmp / "start.o"
                start.write_text(START[arch])
                run([assembler, f"--target={arch}-linux-gnu", "-c", str(start), "-o", str(startup)], env)
                linker = select_linker(arch, args.ld)
                for opt, disabled in [("-O2", False), ("-O3", False), ("-O2", True)]:
                    settings = env | ({"CCC_DISABLE_PASSES": "prefix_scan"} if disabled else {})
                    codegen(cc, [opt], arch, arch == "aarch64" and not disabled, tmp, settings)
                    obj = tmp / "scan.o"
                    run([cc, opt, *COMMON, "-fno-builtin", "-DPREFIX_SCAN_FREESTANDING", "-c", str(SOURCE), "-o", str(obj)], settings)
                    run([*linker, "-m", emulation, "-static", "-e", "_start", str(startup), str(obj), "-o", str(binary)], env)
                    run([qemu, str(binary)], env)
                    report["runtime"].append({"compiler": cc, "arch": arch, "mode": f"{opt} {'off' if disabled else 'on'}"})
                    print(f"prefix-scan {arch} {opt} disabled={disabled} PASS", flush=True)
                    run([cc, opt, *COMMON, "-ffp-contract=off", "-fno-builtin", "-DPREFIX_SCAN_FREESTANDING", "-c", str(STENCIL_SOURCE), "-o", str(obj)], settings)
                    run([*linker, "-m", emulation, "-static", "-e", "_start", str(startup), str(obj), "-o", str(binary)], env)
                    run([qemu, str(binary)], env)
                    report["stencil_affine"]["runtime"].append({"compiler": cc, "mode": f"{arch} {opt} {'off' if disabled else 'on'}"})
                    print(f"stencil-affine {arch} {opt} disabled={disabled} PASS", flush=True)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    if os.environ.get("GITHUB_ACTIONS") == "true":
        # Keep every annotation under GitHub's truncation limit, including
        # the neighboring stencil matrix; the artifact retains the full JSON.
        for key, value in report.items():
            message = json.dumps({key: value}, separators=(",", ":")).replace("%", "%25").replace("\n", "%0A").replace("\r", "%0D")
            print(f"::notice title=Prefix scan contracts {key}::{message}")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
