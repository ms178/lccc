#!/usr/bin/env python3
"""Measured integer scans: identical GCC driver, separate kernel TUs, no LTO.

Default delivery mode requires GCC 16.2, Clang 23.1.6, and ICX 2026.2.
--local-gcc-only explicitly labels preliminary local tuning, never substitutes
another Clang/ICX version. Same-binary pass ablation is NOT a pre-PR comparison.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
KERNELS = ROOT / "tests/regression/vectorize_prefix_scan.c"
DRIVER = ROOT / "tests/benchmark/fixtures/prefix_scan_runtime.c"
BASE_CASES = ["add-u32", "xor-u32", "add-u16", "add-i16", "exclusive-add-u32"]
FOLLOWUP_CASES = ["sub-u32", "exclusive-sub-u32", "exclusive-and-u32", "store-first-u32", "store-first-u16"]
CASES = BASE_CASES + FOLLOWUP_CASES


def run(command: list[str], env: dict[str, str] | None = None) -> str:
    p = subprocess.run(command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=180)
    if p.returncode or re.search(r"\bwarning:", p.stderr, re.IGNORECASE):
        raise RuntimeError(f"{command!r}: exit={p.returncode}\n{p.stdout}\n{p.stderr}")
    return p.stdout



def parse_sample(output: str) -> tuple[float, str]:
    fields = output.split()
    if len(fields) != 2 or not re.fullmatch(r"[0-9a-f]{16}", fields[1]):
        raise ValueError(f"malformed timing output: {fields}")
    seconds = float(fields[0])
    if not math.isfinite(seconds) or seconds <= 0:
        raise ValueError("timer must advance by a positive finite duration")
    return seconds, fields[1]


def change_entry_guard(assembly: str, function_name: str, threshold: int, original_threshold: int = 16) -> str:
    pattern = rf"^{function_name}:.*?^\.size {function_name},.*?$"
    match = re.search(pattern, assembly, re.MULTILINE | re.DOTALL)
    old = f"    cmpl ${original_threshold}, %edx"
    if not match or match.group().count(old) != 1:
        raise ValueError(f"entry guard shape changed in {function_name}; refusing an ambiguous assembly edit")
    body = match.group().replace(old, f"    cmpl ${threshold}, %edx", 1)
    return assembly[:match.start()] + body + assembly[match.end():]


def verify_guard_code(control: bytes, variant: bytes, threshold: int, expected: int = 5) -> list[int]:
    if not control or len(control) != len(variant):
        raise ValueError("guard experiment changed text size or produced empty code")
    changed = [i for i, (a, b) in enumerate(zip(control, variant)) if a != b]
    if threshold == 16:
        if changed:
            raise ValueError("unchanged guard control is not byte identical")
    elif len(changed) != expected or any(i < 2 or control[i-2:i] != b"\x83\xfa" or control[i] != 16 or variant[i] != threshold for i in changed):
        raise ValueError("guard experiment changed machine code beyond the five entry immediates")
    return changed


def pack_receipt(report: dict) -> list[dict]:
    # Checks caps notices per STEP as well as bytes per notice. Thirty row
    # notices silently retained only nine rows plus provenance. Transfer raw
    # samples losslessly in numbered packets; derived statistics are exactly
    # reproducible from these samples and remain in the ordinary JSON artifact.
    raw = {k: v for k, v in report.items() if k != "results"}
    raw["results"] = {key: {k: row[k] for k in ["elements", "rounds", "checksum", "samples_s", "short_sample_warning"]}
                      for key, row in report["results"].items()}
    text = json.dumps(raw, separators=(",", ":")).encode()
    encoded = base64.b64encode(zlib.compress(text, 9)).decode()
    chunks = [encoded[i:i+3000] for i in range(0, len(encoded), 3000)]
    if len(chunks) > 9:
        raise ValueError("receipt exceeds Checks notice capacity; use fewer cases per workflow step")
    digest = hashlib.sha256(text).hexdigest()
    return [{"codec": "zlib+base64", "part": i, "parts": len(chunks), "sha256": digest, "data": data}
            for i, data in enumerate(chunks)]


def unpack_receipt(packets: list[dict]) -> dict:
    if not packets:
        raise ValueError("missing timing receipt")
    ordered = sorted(packets, key=lambda p: p["part"])
    n, digest = ordered[0]["parts"], ordered[0]["sha256"]
    if len(ordered) != n or [p["part"] for p in ordered] != list(range(n)) or any(
            p["parts"] != n or p["sha256"] != digest or p["codec"] != "zlib+base64" for p in ordered):
        raise ValueError("missing, duplicate or mixed receipt packets")
    raw = zlib.decompress(base64.b64decode("".join(p["data"] for p in ordered), validate=True))
    if hashlib.sha256(raw).hexdigest() != digest:
        raise ValueError("receipt digest mismatch")
    return json.loads(raw)


def self_test() -> None:
    assert parse_sample("0.01 0123456789abcdef\n") == (0.01, "0123456789abcdef")
    rejected = 0
    for output in [f"{v} 0000000000000000" for v in ["nan", "inf", "-inf", "0", "-1", "oops"]] + ["0.1 short", "0.1 0123456789abcdef extra"]:
        try:
            parse_sample(output)
        except ValueError:
            rejected += 1
        else:
            raise AssertionError(f"malformed sample accepted: {output}")
    valid = "scan_add32:\n    cmpl $16, %edx\n.size scan_add32, .-scan_add32\n"
    assert "$8" in change_entry_guard(valid, "scan_add32", 8)
    for broken in [valid.replace("$16", "$32"), valid.replace(".size", "    cmpl $16, %edx\n.size")]:
        try:
            change_entry_guard(broken, "scan_add32", 8)
        except ValueError:
            rejected += 1
        else:
            raise AssertionError("ambiguous/missing guard accepted")
    control, variant = b"\x83\xfa\x10" * 5, b"\x83\xfa\x08" * 5
    assert len(verify_guard_code(control, variant, 8)) == 5
    verify_guard_code(control, control, 16)
    for broken in [variant + b"\x90", b"\x90" + variant[1:], control]:
        try:
            verify_guard_code(control, broken, 8)
        except ValueError:
            rejected += 1
        else:
            raise AssertionError("uncontrolled machine-code experiment accepted")
    for code in ["print('0.1 0123456789abcdef'); raise SystemExit(7)", "import sys; print('warning: synthetic', file=sys.stderr)"]:
        try:
            run([sys.executable, "-c", code])
        except RuntimeError:
            rejected += 1
        else:
            raise AssertionError("failed/warning-producing timing command accepted")
    if DRIVER.parent == ROOT / "tests/benchmark/programs":
        raise AssertionError("two-TU driver must not enter the standalone corpus")
    rng = random.Random(51)
    report = {"git_head": "synthetic-control", "results": {f"case/{i}": {
        "elements": i + 1, "rounds": 1234567, "checksum": "0123456789abcdef",
        "samples_s": {name: [round(rng.uniform(0.1, 0.2), 9) for _ in range(9)] for name in ["lccc", "ablated", "gcc", "clang", "icx"]},
        "short_sample_warning": False} for i in range(30)}}
    packets = pack_receipt(report)
    assert len(packets) <= 9 and max(len(json.dumps(p)) for p in packets) < 3500
    assert unpack_receipt(list(reversed(packets))) == report
    for broken in [packets[:-1], packets + packets[:1], [{**p, "sha256": "bad"} for p in packets]]:
        try:
            unpack_receipt(broken)
        except ValueError:
            rejected += 1
        else:
            raise AssertionError("incomplete/corrupt receipt accepted")
    print(f"prefix-scan benchmark harness controls PASS ({rejected} rejections)", flush=True)


def validate_runtime_driver(gcc: str, driver: Path, kernels: Path, tmp: Path,
                            env: dict[str, str]) -> list[str]:
    """Reject an incorrect middle prefix, carry, and final timed array.

    GNU --wrap intercepts just the separately compiled exclusive-AND kernel;
    its correct implementation still runs. A last-element-only checksum would
    miss the middle-prefix mutations, especially after AND collapses to zero.
    """
    source = tmp / "driver-control.c"
    source.write_text("""#include <stdint.h>
extern uint32_t __real_scan_exand32(uint32_t *, const uint32_t *, int, uint32_t);
uint32_t __wrap_scan_exand32(uint32_t *d, const uint32_t *a, int n, uint32_t seed) {
    uint32_t result = __real_scan_exand32(d, a, n, seed);
    if (FAULT == 1 || (FAULT == 3 && seed < 1024)) d[n / 2] ^= 1u;
    return result ^ (FAULT == 2 ? 1u : 0u);
}
""")
    passed = []
    for fault, name in enumerate(["clean", "middle-prefix", "carry", "timed-array"]):
        binary = tmp / f"driver-control-{fault}"
        run([gcc, "-O2", "-fno-lto", "-Wall", "-Wextra", "-Werror", f"-DFAULT={fault}",
             str(source), str(driver), str(kernels), "-Wl,--wrap=scan_exand32", "-o", str(binary)], env)
        proc = subprocess.run([str(binary), str(CASES.index("exclusive-and-u32")), "64", "9"],
                              cwd=ROOT, env=env, capture_output=True, text=True, timeout=30)
        if fault == 0:
            if proc.returncode or proc.stderr:
                raise ValueError(f"clean timing-driver control failed: {proc.stderr}")
            parse_sample(proc.stdout)
        elif proc.returncode != 1 or "prefix benchmark" not in proc.stderr or proc.stdout:
            raise ValueError(f"timing-driver mutation {name} was not rejected correctly: {proc!r}")
        passed.append(name)
    print("prefix-scan runtime driver controls PASS (clean + 3 rejected corruptions)", flush=True)
    return passed


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=str(ROOT / "target/fastbuild/lccc"))
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--prior-compiler", help="optional saved earlier checkpoint; not implicitly a pre-PR baseline")
    ap.add_argument("--cases", default=",".join(BASE_CASES))
    ap.add_argument("--guard-thresholds", help="local-only emitted-assembly research; compare with the 16-trip reference, e.g. 8,16,32")
    ap.add_argument("--guard-original-threshold", type=int, default=8, help="entry guard in the compiler under test (old 5d7d53b checkpoint: 16)")
    ap.add_argument("--clang")
    ap.add_argument("--icx")
    ap.add_argument("--local-gcc-only", action="store_true")
    ap.add_argument("--isa", choices=("sse2", "avx2"), default="avx2")
    ap.add_argument("--sizes", default="16,64,1024,16384")
    ap.add_argument("--pairs", type=int, default=9)
    ap.add_argument("--min-seconds", type=float, default=0.1)
    ap.add_argument("--output", type=Path)
    ap.add_argument("--self-test", action="store_true")
    args = ap.parse_args()
    self_test()
    if args.self_test:
        return
    if not args.output:
        ap.error("--output is required for measurements")
    if not args.local_gcc_only and not (args.clang and args.icx):
        ap.error("delivery measurements require exact --clang and --icx; local tuning needs --local-gcc-only")
    if args.guard_thresholds and not args.local_gcc_only:
        ap.error("guard experiments are local design research, not delivery vendor measurements")
    cases = args.cases.split(",")
    if not cases or any(c not in CASES for c in cases) or len(set(cases)) != len(cases):
        ap.error("--cases must select distinct known scan types")
    thresholds = [int(t) for t in args.guard_thresholds.split(",")] if args.guard_thresholds else []
    if thresholds and (16 not in thresholds or any(t < 4 or t > 127 or t % 4 for t in thresholds)):
        ap.error("guard experiments need the unchanged 16 control and multiples of four in 4..127")
    if args.local_gcc_only and (args.clang or args.icx):
        ap.error("local-only mode cannot name partial vendor comparators")
    if args.pairs < 3 or not 0.02 <= args.min_seconds <= 10:
        ap.error("at least three pairs and 0.02..10 seconds per sample required")
    sizes = [int(n) for n in args.sizes.split(",")]
    if not sizes or any(n < 1 or n > 8388608 for n in sizes):
        ap.error("sizes must be positive and at most 8388608")
    if run([args.gcc, "-dumpfullversion"]).strip() != "16.2.0":
        raise ValueError("GCC 16.2.0 required")
    if args.clang and run([args.clang, "-dumpversion"]).strip() != "23.1.6":
        raise ValueError("exact Clang 23.1.6 required")
    if args.icx and not re.search(r"\b2026\.2(?:\.\d+)?\b", run([args.icx, "--version"])):
        raise ValueError("ICX 2026.2 required")
    compilers = {"lccc": args.compiler, "ablated": args.compiler, "gcc": args.gcc}
    if not args.local_gcc_only:
        compilers |= {"clang": args.clang, "icx": args.icx}
    if args.prior_compiler:
        compilers["prior-checkpoint"] = args.prior_compiler
    allowed = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else []
    if allowed:
        os.sched_setaffinity(0, {allowed[0]})
    cpu = Path("/proc/cpuinfo").read_text() if Path("/proc/cpuinfo").exists() else ""
    report = {
        "scope": "preliminary local GCC-only tuning" if args.local_gcc_only else "exact three-vendor synthetic workload comparison",
        "method": "same GCC driver object, separate kernel TUs, no LTO; in-process monotonic time; rotated/reversed order",
        "baseline": "same LCCC binary with only prefix_scan disabled, NOT a pre-PR binary",
        "pairs": args.pairs, "minimum_calibration_seconds": args.min_seconds,
        "isa": args.isa, "affinity_cpu": allowed[0] if allowed else None,
        "host": {"platform": platform.platform(), "cpu": next((s.split(":", 1)[1].strip() for s in cpu.splitlines() if s.startswith("model name")), "unknown")},
        "versions": {name: run([cc, "--version"]).splitlines()[0] for name, cc in compilers.items()},
        "source_sha256": {str(p.relative_to(ROOT)): hashlib.sha256(p.read_bytes()).hexdigest() for p in [KERNELS, DRIVER]},
        "command": sys.argv, "results": {},
        "git_head": run(["git", "rev-parse", "HEAD"]).strip(),
        "git_tracked_changes": run(["git", "status", "--porcelain", "--untracked-files=no"]).splitlines(),
        "compiler_sha256": {name: hashlib.sha256(Path(shutil.which(cc) or cc).read_bytes()).hexdigest() for name, cc in compilers.items()},
        "prior_checkpoint_note": "explicit saved compiler, see binary SHA; NOT implicitly pre-PR" if args.prior_compiler else None,
    }
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CCC_", "LCCC_"))}
    flags = ["-O2", "-fno-strict-aliasing", "-fno-lto", "-Wall", "-Wextra", "-Werror"]
    flags += ["-march=x86-64-v3"] if args.isa == "avx2" else ["-march=x86-64", "-mno-avx", "-mno-sse4.1"]
    report["kernel_flags"] = flags
    with tempfile.TemporaryDirectory(prefix="lccc-scan-timing-") as td:
        tmp = Path(td)
        driver = tmp / "driver.o"
        run([args.gcc, "-O2", "-fno-lto", "-Wall", "-Wextra", "-Werror", "-c", str(DRIVER), "-o", str(driver)], env)
        binaries = {}
        for name, cc in compilers.items():
            obj, binary = tmp / f"{name}.o", tmp / name
            settings = env | ({"CCC_DISABLE_PASSES": "prefix_scan"} if name == "ablated" else {})
            run([cc, *flags, "-DPREFIX_SCAN_KERNELS_ONLY", "-c", str(KERNELS), "-o", str(obj)], settings)
            run([args.gcc, "-fno-lto", str(driver), str(obj), "-o", str(binary)], env)
            binaries[name] = str(binary)
        report["runtime_driver_controls"] = validate_runtime_driver(args.gcc, driver, tmp / "gcc.o", tmp, env)
        if thresholds:
            asm = tmp / "guard-original.s"
            run([args.compiler, *flags, "-DPREFIX_SCAN_KERNELS_ONLY", "-S", str(KERNELS), "-o", str(asm)], env)
            original = asm.read_text()
            report["guard_experiment"] = {"method": f"only entry cmpl ${args.guard_original_threshold}, %edx changed; all threshold variants use the same GCC assembler and driver", "original_assembly_sha256": hashlib.sha256(asm.read_bytes()).hexdigest(), "thresholds": thresholds}
            text_images = {}
            objcopy = shutil.which("objcopy")
            if not objcopy:
                raise ValueError("guard experiments require objcopy for byte-exact controls")
            for threshold in thresholds:
                modified = original
                for function_name in ["scan_add32", "scan_xor32", "scan_add16", "scan_adds16", "scan_exadd32"]:
                    modified = change_entry_guard(modified, function_name, threshold, args.guard_original_threshold)
                variant_asm = tmp / f"threshold-{threshold}.s"
                variant_asm.write_text(modified)
                obj, binary = tmp / f"threshold-{threshold}.o", tmp / f"threshold-{threshold}"
                run([args.gcc, "-c", str(variant_asm), "-o", str(obj)], env)
                run([args.gcc, "-fno-lto", str(driver), str(obj), "-o", str(binary)], env)
                binaries[f"threshold-{threshold}"] = str(binary)
                image = tmp / f"threshold-{threshold}.text"
                run([objcopy, "-O", "binary", "--only-section=.text", str(obj), str(image)], env)
                text_images[threshold] = image.read_bytes()
            report["guard_experiment"]["control"] = "threshold-16 (same external assembler), NOT lccc binary layout"
            report["guard_experiment"]["changed_text_byte_offsets"] = {str(t): verify_guard_code(text_images[16], image, t) for t, image in text_images.items()}
        def sample(name: str, case: int, n: int, rounds: int) -> tuple[float, str]:
            return parse_sample(run([binaries[name], str(case), str(n), str(rounds)], env))
        for case_name in cases:
            case = CASES.index(case_name)
            for n in sizes:
                rounds = max(1024, 1048576 // n)
                # Calibrate the FASTEST implementation, not just the scalar
                # baseline. All compared samples then use the SAME work count.
                for _ in range(6):
                    probes = {name: sample(name, case, n, rounds) for name in binaries}
                    if len({checksum for _, checksum in probes.values()}) != 1:
                        raise ValueError(f"{case_name}/{n}: calibration checksum disagreement {probes}")
                    fastest = min(s for s, _ in probes.values())
                    if fastest >= args.min_seconds:
                        break
                    rounds = int(rounds * args.min_seconds / fastest * 1.15) + 1
                else:
                    raise ValueError("calibration failed to produce long-enough samples")
                expected = next(iter(probes.values()))[1]
                times = {name: [] for name in binaries}
                names = list(binaries)
                for pair in range(args.pairs):
                    order = names[pair % len(names):] + names[:pair % len(names)]
                    if pair % 2:
                        order.reverse()
                    for name in order:
                        seconds, checksum = sample(name, case, n, rounds)
                        if checksum != expected:
                            raise ValueError(f"{case_name}/{n}: unstable/wrong checksum {name}")
                        times[name].append(seconds)
                medians = {name: statistics.median(ts) for name, ts in times.items()}
                key = f"{case_name}/{n}"
                paired = {}
                rng = random.Random(0x531268)
                for name, samples in times.items():
                    if name == "lccc":
                        continue
                    ratios = [a / b for a, b in zip(samples, times["lccc"])]
                    boot = sorted(statistics.median(rng.choices(ratios, k=len(ratios))) for _ in range(2000))
                    paired[name] = {"median": statistics.median(ratios), "min": min(ratios), "max": max(ratios), "bootstrap_95": [boot[49], boot[1949]]}
                report["results"][key] = {"elements": n, "rounds": rounds, "checksum": expected,
                    "samples_s": times, "median_s": medians, "paired_over_lccc": paired,
                    "median_ns_per_element": {name: s * 1e9 / (rounds * n) for name, s in medians.items()},
                    "over_lccc": {name: s / medians["lccc"] for name, s in medians.items() if name != "lccc"},
                    "short_sample_warning": min(min(ts) for ts in times.values()) < args.min_seconds * 0.8}
                if thresholds:
                    report["results"][key]["guard_speedup_over_16"] = {str(t): medians["threshold-16"] / medians[f"threshold-{t}"] for t in thresholds}
                print(key, report["results"][key].get("guard_speedup_over_16", report["results"][key]["over_lccc"]), flush=True)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    if os.environ.get("GITHUB_ACTIONS") == "true":
        def notice(title: str, data: dict) -> None:
            message = json.dumps(data, separators=(",", ":")).replace("%", "%25").replace("\n", "%0A").replace("\r", "%0D")
            print(f"::notice title={title}::{message}")
        packets = pack_receipt(report)
        notice("Prefix scan timing provenance", {k: report[k] for k in ["scope", "method", "baseline", "versions", "host", "isa", "affinity_cpu", "pairs", "compiler_sha256", "git_head", "source_sha256", "kernel_flags"]})
        for packet in packets:
            notice(f"Prefix scan receipt {packet['part'] + 1}/{packet['parts']}", packet)



if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
