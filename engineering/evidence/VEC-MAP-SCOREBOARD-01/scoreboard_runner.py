#!/usr/bin/env python3
"""Reproduce the VEC-MAP-SCOREBOARD-01 native compiler comparison.

This runner keeps the six reconstructed kernels and the driver in separate
translation units, checks exact output before timing, and emits a fresh JSON
report plus per-arm assembly. It never overwrites the frozen historical
baseline or candidate evidence unless the caller explicitly names those paths.

The default arms are LCCC -O2/-O3, GCC 16.2 -O3, and Clang 23.1.7 -O3.
ICX 2026.2 is added with --icx (or LCCC_ICX_BIN/ICX); --require-icx makes its
absence an error. The benchmark is a 2-vCPU VM screening result, not a claim
about a physical production CPU.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform as platform_module
import random
import re
import shutil
import statistics
import subprocess
import sys
import time
from typing import Any

ROOT = Path(__file__).resolve().parents[3]
EVIDENCE = ROOT / "engineering/evidence/VEC-MAP-SCOREBOARD-01"
FIXTURES = EVIDENCE / "fixtures"
KERNELS = (
    "abs_ternary",
    "select_of_load",
    "ksel_ch",
    "conditional_store",
    "kcond_constant",
    "kcond_dynamic",
)
EXACT_SEEDS = (0x5EED1234, 0xC0FFEE77, 0x0A0F0F15)
SEED_BASE = 0xBADC0DE0
SEED_STEP = 0x9E3779B1
SEED_KERNEL_STEP = 0x10001
ORDER_SEED = 0x126520261211


class BenchmarkError(RuntimeError):
    """The experiment could not produce trustworthy evidence."""


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def json_path(path: Path) -> str:
    resolved = path.resolve()
    try:
        return resolved.relative_to(ROOT).as_posix()
    except ValueError:
        return str(resolved)


def resolve_executable(value: str, *, relative_to: Path = ROOT) -> Path:
    candidate = Path(value).expanduser()
    if candidate.is_absolute() or candidate.parent != Path("."):
        if not candidate.is_absolute():
            candidate = relative_to / candidate
        candidate = candidate.resolve()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
        raise BenchmarkError(f"executable is missing or not executable: {candidate}")
    found = shutil.which(value)
    if found is None:
        raise BenchmarkError(f"executable not found on PATH: {value}")
    return Path(found).resolve()


def run_command(
    argv: list[str],
    *,
    cpu: int | None = None,
    cwd: Path = ROOT,
    extra_env: dict[str, str] | None = None,
) -> tuple[subprocess.CompletedProcess[str], dict[str, Any]]:
    env = os.environ.copy()
    env.update({"LC_ALL": "C", "LANG": "C"})
    if extra_env:
        env.update(extra_env)
    preexec_fn = None
    if cpu is not None:
        if not hasattr(os, "sched_setaffinity"):
            raise BenchmarkError("CPU pinning was requested but sched_setaffinity is unavailable")

        def pin_child() -> None:
            os.sched_setaffinity(0, {cpu})

        preexec_fn = pin_child
    command = [str(x) for x in argv]
    result = subprocess.run(
        command,
        cwd=cwd,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
        preexec_fn=preexec_fn,
    )
    record = {
        "command": command,
        "returncode": result.returncode,
        "stdout": result.stdout,
        "stderr": result.stderr,
    }
    if result.returncode != 0:
        raise BenchmarkError(
            f"command failed ({result.returncode}): {command!r}\n"
            f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result, record


def compiler_identity(path: Path, family: str) -> dict[str, Any]:
    result, _ = run_command([str(path), "--version"])
    version_text = (result.stdout + result.stderr).strip()
    first_line = version_text.splitlines()[0] if version_text else ""
    # The local compiler's banner may include extra provenance details that
    # are not relevant to reproducibility; retain only its stable version line.
    if family == "lccc":
        version_text = first_line
    if family == "gcc" and "16.2.0" not in version_text:
        raise BenchmarkError(f"GCC 16.2 is required, got {first_line!r}")
    if family == "clang" and "23.1.7" not in version_text:
        raise BenchmarkError(f"Clang 23.1.7 is required, got {first_line!r}")
    if family == "icx" and not re.search(r"\b2026\.2(?:\.[0-9]+)?\b", version_text):
        raise BenchmarkError(f"ICX 2026.2 is required, got {first_line!r}")
    entry: dict[str, Any] = {
        "launcher": str(path),
        "launcher_sha256": sha256_file(path),
        "version_line": first_line,
        "version_output": version_text,
    }
    if family == "gcc":
        dump, _ = run_command([str(path), "-dumpmachine"])
        entry["dumpmachine"] = dump.stdout.strip()
    return entry


def parse_result(stdout: str) -> tuple[int, str, str]:
    for line in stdout.splitlines():
        match = re.fullmatch(
            r"RESULT ([^ ]+) seed=([0-9]+) trip=(-?[0-9]+) hash=([0-9a-f]{16})",
            line,
        )
        if match:
            return int(match.group(2)), match.group(3), match.group(4)
    raise BenchmarkError(f"benchmark driver did not print a RESULT line: {stdout!r}")


def parse_bench(stdout: str) -> dict[str, Any]:
    result = parse_result(stdout)
    for line in stdout.splitlines():
        match = re.fullmatch(
            r"BENCH elapsed_ns=([0-9]+) reps=([0-9]+) ns_per_call=([0-9]+(?:\.[0-9]+)?)",
            line,
        )
        if match:
            elapsed_ns = int(match.group(1))
            reps = int(match.group(2))
            if reps <= 0 or elapsed_ns <= 0:
                raise BenchmarkError(f"invalid timing record: {line!r}")
            return {
                "checksum": result[2],
                "elapsed_ns": elapsed_ns,
                "reps": reps,
                "ns_per_call": elapsed_ns / reps,
            }
    raise BenchmarkError(f"benchmark driver did not print a BENCH line: {stdout!r}")


def percentile(sorted_values: list[float], p: float) -> float:
    if not sorted_values:
        raise BenchmarkError("cannot compute a percentile from no observations")
    position = (len(sorted_values) - 1) * p
    lo = math.floor(position)
    hi = math.ceil(position)
    if lo == hi:
        return sorted_values[lo]
    weight = position - lo
    return sorted_values[lo] * (1.0 - weight) + sorted_values[hi] * weight


def bootstrap_median_ci(
    values: list[float], *, seed: int, resamples: int = 20_000
) -> list[float]:
    if not values:
        raise BenchmarkError("cannot bootstrap an empty sample")
    rng = random.Random(seed)
    medians = [
        statistics.median(rng.choices(values, k=len(values)))
        for _ in range(resamples)
    ]
    medians.sort()
    return [percentile(medians, 0.025), percentile(medians, 0.975)]


def parse_cpuinfo() -> dict[str, str]:
    fields: dict[str, str] = {}
    try:
        text = Path("/proc/cpuinfo").read_text(errors="replace")
    except OSError:
        return fields
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, value = (part.strip() for part in line.split(":", 1))
        if key in {"vendor_id", "cpu family", "model", "model name", "stepping", "microcode"}:
            fields.setdefault(key, value)
    return fields


def cpu_identity(requested_cpu: int | None) -> tuple[dict[str, Any], int | None]:
    allowed: list[int] = []
    if hasattr(os, "sched_getaffinity"):
        allowed = sorted(os.sched_getaffinity(0))
    if requested_cpu is not None:
        if allowed and requested_cpu not in allowed:
            raise BenchmarkError(f"CPU {requested_cpu} is not in the allowed affinity set {allowed}")
        selected = requested_cpu
    else:
        selected = allowed[0] if allowed else None
    cpu = parse_cpuinfo()
    record: dict[str, Any] = {
        "machine": platform_module.machine(),
        "platform": platform_module.platform(),
        "logical_cpu_count": os.cpu_count(),
        "allowed_cpu_set_before_pin": allowed,
        "pinned_cpu": selected,
        "vendor_id": cpu.get("vendor_id"),
        "cpu_family": cpu.get("cpu family"),
        "model": cpu.get("model"),
        "model_name": cpu.get("model name"),
        "stepping": cpu.get("stepping"),
        "microcode": cpu.get("microcode"),
        "hardware_class_note": "Native VM screening only; not physical-client performance evidence",
    }
    return record, selected


def source_hashes() -> dict[str, str]:
    paths = (
        EVIDENCE / "scoreboard_runner.py",
        FIXTURES / "scoreboard_driver.c",
        FIXTURES / "scoreboard_kernels.c",
        ROOT / "src/passes/vectorize.rs",
        ROOT / "src/backend/x86/codegen/intrinsics_avx_mem.rs",
    )
    return {p.relative_to(ROOT).as_posix(): sha256_file(p) for p in paths}


def self_test() -> None:
    sample = (
        "RESULT ksel_ch seed=1592594996 trip=4096 hash=7d72022464622325\n"
        "BENCH elapsed_ns=300000000 reps=100000 ns_per_call=3000.000\n"
    )
    parsed = parse_bench(sample)
    assert parsed == {
        "checksum": "7d72022464622325",
        "elapsed_ns": 300_000_000,
        "reps": 100_000,
        "ns_per_call": 3000.0,
    }
    ci1 = bootstrap_median_ci([0.8, 0.9, 1.0, 1.1, 1.2], seed=7, resamples=1000)
    ci2 = bootstrap_median_ci([0.8, 0.9, 1.0, 1.1, 1.2], seed=7, resamples=1000)
    assert ci1 == ci2 and ci1[0] <= 1.0 <= ci1[1]
    assert parse_result("RESULT x seed=1 trip=2 hash=0123456789abcdef\n") == (
        1,
        "2",
        "0123456789abcdef",
    )
    print("scoreboard runner self-test: PASS")


def build_arms(args: argparse.Namespace) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    lccc = resolve_executable(args.lccc)
    gcc = resolve_executable(args.gcc)
    clang = resolve_executable(args.clang)
    icx_value = args.icx or os.environ.get("LCCC_ICX_BIN") or os.environ.get("ICX") or ""
    if args.require_icx and not icx_value:
        raise BenchmarkError("--require-icx was set but --icx/LCCC_ICX_BIN/ICX is empty")
    icx = resolve_executable(icx_value) if icx_value else None

    toolchains: dict[str, Any] = {
        "lccc": compiler_identity(lccc, "lccc"),
        "gcc16": compiler_identity(gcc, "gcc"),
        "clang2317": compiler_identity(clang, "clang"),
    }
    if icx is not None:
        toolchains["icx2026.2"] = compiler_identity(icx, "icx")

    arms: list[dict[str, Any]] = [
        {"name": "lccc-o2", "compiler": lccc, "family": "lccc", "opt": "-O2"},
        {"name": "lccc-o3", "compiler": lccc, "family": "lccc", "opt": "-O3"},
        {"name": "gcc-o3", "compiler": gcc, "family": "gcc", "opt": "-O3"},
        {"name": "clang-o3", "compiler": clang, "family": "clang", "opt": "-O3"},
    ]
    if icx is not None:
        arms.append({"name": "icx-o3", "compiler": icx, "family": "icx", "opt": "-O3"})
    return arms, {"lccc": lccc, "gcc": gcc, "clang": clang, "icx": icx, "toolchains": toolchains}


def compile_arms(
    arms: list[dict[str, Any]],
    tools: dict[str, Any],
    *,
    work_dir: Path,
    assembly_dir: Path,
) -> dict[str, Any]:
    kernel_src = FIXTURES / "scoreboard_kernels.c"
    driver_src = FIXTURES / "scoreboard_driver.c"
    base_flags = ["-std=c11", "-mavx2", "-mfma"]
    records: dict[str, Any] = {}
    work_dir.mkdir(parents=True, exist_ok=True)
    assembly_dir.mkdir(parents=True, exist_ok=True)
    linker = tools["gcc"]

    for arm in arms:
        name = arm["name"]
        compiler: Path = arm["compiler"]
        flags = [*base_flags, arm["opt"]]
        arm_dir = work_dir / name
        arm_dir.mkdir(parents=True, exist_ok=True)
        kernel_obj = arm_dir / "scoreboard_kernels.o"
        driver_obj = arm_dir / "scoreboard_driver.o"
        binary = arm_dir / "scoreboard"
        assembly = assembly_dir / f"scoreboard_kernels.{name}.s"
        commands: list[dict[str, Any]] = []
        for source, output in ((kernel_src, kernel_obj), (driver_src, driver_obj)):
            _, record = run_command(
                [str(compiler), *flags, "-c", str(source), "-o", str(output)]
            )
            commands.append(record)
        _, record = run_command(
            [str(compiler), *flags, "-S", str(kernel_src), "-o", str(assembly)]
        )
        commands.append(record)
        _, record = run_command(
            [str(linker), str(driver_obj), str(kernel_obj), "-o", str(binary)]
        )
        commands.append(record)
        records[name] = {
            "compiler": str(compiler),
            "flags": flags,
            "linker": str(linker),
            "commands": commands,
            "kernel_object_sha256": sha256_file(kernel_obj),
            "driver_object_sha256": sha256_file(driver_obj),
            "binary": json_path(binary),
            "binary_sha256": sha256_file(binary),
            "assembly_file": json_path(assembly),
            "assembly_bytes": assembly.stat().st_size,
            "assembly_sha256": sha256_file(assembly),
        }
    return records


def run_driver(
    binaries: dict[str, Path],
    arms: list[dict[str, Any]],
    mode: str,
    kernel: str,
    seed: int,
    *,
    reps: int | None = None,
    cpu: int | None = None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    results: dict[str, Any] = {}
    parsed: dict[str, Any] = {}
    for arm in arms:
        name = arm["name"]
        command = [str(binaries[name]), mode, kernel, str(seed)]
        if mode == "bench":
            assert reps is not None
            command.append(str(reps))
        result, record = run_command(command, cpu=cpu)
        results[name] = record
        parsed[name] = parse_bench(result.stdout) if mode == "bench" else parse_result(result.stdout)
    return results, parsed


def run_checks(
    arms: list[dict[str, Any]],
    compiled: dict[str, Any],
    kernels: list[str],
    *,
    cpu: int | None,
) -> dict[str, Any]:
    binaries = {
        name: resolve_executable(record["binary"])
        for name, record in compiled.items()
    }
    checks: dict[str, Any] = {}
    for kernel in kernels:
        kernel_checks: list[dict[str, Any]] = []
        for seed in EXACT_SEEDS:
            raw, parsed = run_driver(
                binaries, arms, "check", kernel, seed, cpu=cpu
            )
            signatures = {
                (item["returncode"], item["stdout"], item["stderr"])
                for item in raw.values()
            }
            if len(signatures) != 1:
                raise BenchmarkError(
                    f"exact output differs for {kernel} seed={seed}: "
                    f"{json.dumps(raw, indent=2, sort_keys=True)}"
                )
            checksums = {item[2] for item in parsed.values()}
            if len(checksums) != 1:
                raise BenchmarkError(f"checksum differs for {kernel} seed={seed}")
            kernel_checks.append(
                {
                    "seed": seed,
                    "arms": raw,
                    "exact_stdout_stderr_and_exit_match": True,
                    "scalar_reference_bitcheck_passed_in_driver": True,
                }
            )
        checks[kernel] = kernel_checks
    return checks


def comparison_summary(
    samples: list[dict[str, Any]],
    arms: list[dict[str, Any]],
    *,
    kernel_index: int,
) -> dict[str, Any]:
    references = [name for name in ("gcc-o3", "clang-o3", "icx-o3") if any(a["name"] == name for a in arms)]
    summary: dict[str, Any] = {}
    comparison_index = 0
    for left in ("lccc-o2", "lccc-o3"):
        for right in references:
            ratios = [
                sample["arms"][left]["ns_per_call"]
                / sample["arms"][right]["ns_per_call"]
                for sample in samples
            ]
            bootstrap_seed = 0x5A17 + kernel_index * 101 + comparison_index
            median_ratio = statistics.median(ratios)
            summary[f"{left}_over_{right}"] = {
                "paired_ratios": ratios,
                "median_ratio_left_over_right": median_ratio,
                "median_speedup_right_over_left": 1.0 / median_ratio,
                "bootstrap_95_percentile_ci_for_paired_median": bootstrap_median_ci(
                    ratios, seed=bootstrap_seed
                ),
                "interpretation": "ratio > 1 means LCCC takes longer; paired by block and input seed",
            }
            comparison_index += 1
    return summary


def run_benchmarks(
    arms: list[dict[str, Any]],
    compiled: dict[str, Any],
    kernels: list[str],
    *,
    rounds: int,
    target_ns: int,
    minimum_ns: int,
    calibration_reps: int,
    cpu: int | None,
) -> dict[str, Any]:
    binaries = {
        name: resolve_executable(record["binary"])
        for name, record in compiled.items()
    }
    order_rng = random.Random(ORDER_SEED)
    all_results: dict[str, Any] = {}

    for kernel_index, kernel in enumerate(kernels):
        calibration_seed = 0x51A7EED + kernel_index * SEED_KERNEL_STEP
        calibration_raw: dict[str, Any] = {}
        calibration: dict[str, Any] = {}
        for arm in arms:
            name = arm["name"]
            result, record = run_command(
                [str(binaries[name]), "bench", kernel, str(calibration_seed), str(calibration_reps)],
                cpu=cpu,
            )
            parsed = parse_bench(result.stdout)
            calibration[name] = {**parsed, "returncode": record["returncode"], "stdout": record["stdout"], "stderr": record["stderr"]}
            calibration_raw[name] = record
        if len({entry["checksum"] for entry in calibration.values()}) != 1:
            raise BenchmarkError(f"calibration output checksum differs for {kernel}")

        fastest_ns = min(item["ns_per_call"] for item in calibration.values())
        common_reps = max(1, math.ceil(target_ns / fastest_ns * 1.2))
        samples: list[dict[str, Any]] = []
        for block in range(rounds):
            seed = SEED_BASE + block * SEED_STEP + kernel_index * SEED_KERNEL_STEP
            order = [arm["name"] for arm in arms]
            order_rng.shuffle(order)
            attempts: list[dict[str, Any]] = []
            current_reps = common_reps
            accepted_raw: dict[str, Any] | None = None
            accepted_parsed: dict[str, Any] | None = None
            for attempt_index in range(5):
                raw: dict[str, Any] = {}
                parsed: dict[str, Any] = {}
                for name in order:
                    result, record = run_command(
                        [str(binaries[name]), "bench", kernel, str(seed), str(current_reps)],
                        cpu=cpu,
                    )
                    raw[name] = record
                    parsed[name] = parse_bench(result.stdout)
                if len({item["checksum"] for item in parsed.values()}) != 1:
                    raise BenchmarkError(f"timed checksum differs for {kernel}, block {block}")
                shortest = min(item["elapsed_ns"] for item in parsed.values())
                if shortest >= minimum_ns:
                    accepted_raw = raw
                    accepted_parsed = parsed
                    break
                attempts.append(
                    {
                        "attempt": attempt_index + 1,
                        "reps_per_arm": current_reps,
                        "shortest_elapsed_ns": shortest,
                    }
                )
                current_reps = max(
                    current_reps + 1,
                    math.ceil(current_reps * (minimum_ns / max(1, shortest)) * 1.15),
                )
            if accepted_raw is None or accepted_parsed is None:
                raise BenchmarkError(
                    f"could not reach the {minimum_ns} ns minimum for {kernel}, block {block}"
                )
            samples.append(
                {
                    "block": block,
                    "seed": seed,
                    "randomized_order": order,
                    "reps_per_arm": current_reps,
                    "discarded_short_attempts": attempts,
                    "arms": {
                        name: {**accepted_parsed[name], **accepted_raw[name]}
                        for name in order
                    },
                    "paired_exact_checksum_match": True,
                }
            )

        all_results[kernel] = {
            "calibration_calls_per_arm": calibration_reps,
            "calibration_seed": calibration_seed,
            "calibration": calibration,
            "minimum_accepted_arm_sample_ns": minimum_ns,
            "target_sample_ns": target_ns,
            "samples": samples,
            "paired_comparisons": comparison_summary(
                samples, arms, kernel_index=kernel_index
            ),
        }
    return all_results


def write_json(path: Path, value: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + f".tmp.{os.getpid()}")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    os.replace(temporary, path)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lccc", default=os.environ.get("LCCC_BIN", str(ROOT / "target/fastbuild/lccc")))
    parser.add_argument("--gcc", default=os.environ.get("GCC16", "gcc-16"))
    parser.add_argument("--clang", default=os.environ.get("CLANG", "clang-23"))
    parser.add_argument("--icx", default="", help="exact ICX 2026.2 binary; also reads LCCC_ICX_BIN/ICX")
    parser.add_argument("--require-icx", action="store_true", help="fail instead of omitting an unavailable ICX arm")
    parser.add_argument("--kernel", action="append", choices=KERNELS, help="benchmark only this kernel (repeatable)")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--target-sample-ms", type=float, default=300.0)
    parser.add_argument("--minimum-sample-ms", type=float, default=200.0)
    parser.add_argument("--calibration-reps", type=int, default=128)
    parser.add_argument("--cpu", type=int, default=None, help="pin runtime samples to this allowed logical CPU")
    parser.add_argument("--no-pin", action="store_true", help="do not pin runtime processes")
    parser.add_argument("--work-dir", type=Path, default=ROOT / "target/vec-map-scoreboard/work")
    parser.add_argument("--assembly-dir", type=Path, default=ROOT / "target/vec-map-scoreboard/assembly")
    parser.add_argument("--output", type=Path, default=ROOT / "target/vec-map-scoreboard/current-measurements.json")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args(argv)
    if args.self_test:
        return args
    if args.rounds < 1 or args.calibration_reps < 1:
        parser.error("--rounds and --calibration-reps must be positive")
    if args.target_sample_ms <= 0 or args.minimum_sample_ms <= 0:
        parser.error("sample durations must be positive")
    if args.target_sample_ms < args.minimum_sample_ms:
        parser.error("--target-sample-ms must be at least --minimum-sample-ms")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        self_test()
        return 0
    try:
        kernels = list(dict.fromkeys(args.kernel or KERNELS))
        arms, tools = build_arms(args)
        work_dir = (ROOT / args.work_dir).resolve() if not args.work_dir.is_absolute() else args.work_dir.resolve()
        assembly_dir = (ROOT / args.assembly_dir).resolve() if not args.assembly_dir.is_absolute() else args.assembly_dir.resolve()
        output = (ROOT / args.output).resolve() if not args.output.is_absolute() else args.output.resolve()
        cpu_info, cpu = cpu_identity(args.cpu)
        if args.no_pin:
            cpu = None
            cpu_info["pinned_cpu"] = None
        compiled = compile_arms(arms, tools, work_dir=work_dir, assembly_dir=assembly_dir)
        exact_checks = run_checks(arms, compiled, kernels, cpu=cpu)
        target_ns = round(args.target_sample_ms * 1_000_000)
        minimum_ns = round(args.minimum_sample_ms * 1_000_000)
        benchmarks = run_benchmarks(
            arms,
            compiled,
            kernels,
            rounds=args.rounds,
            target_ns=target_ns,
            minimum_ns=minimum_ns,
            calibration_reps=args.calibration_reps,
            cpu=cpu,
        )
        try:
            head = subprocess.run(
                ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
                check=True,
                capture_output=True,
                text=True,
            ).stdout.strip()
            dirty = bool(
                subprocess.run(
                    ["git", "-C", str(ROOT), "status", "--porcelain"],
                    check=True,
                    capture_output=True,
                    text=True,
                ).stdout.strip()
            )
        except (OSError, subprocess.CalledProcessError):
            head, dirty = "unknown", True
        report = {
            "schema": 2,
            "task_id": "VEC-MAP-SCOREBOARD-01-current",
            "status": "fresh local comparison; not a reproduction of historical fixtures or hardware",
            "repository": "ms178/lccc",
            "git_head": head,
            "worktree_dirty_at_measurement": dirty,
            "measured_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "source_fixtures": source_hashes(),
            "build_binary": {
                "path": json_path(Path(args.lccc).expanduser() if Path(args.lccc).is_absolute() else ROOT / args.lccc),
                "sha256": sha256_file(resolve_executable(args.lccc)),
                "build_profile": "target/fastbuild/lccc produced by scripts/build_lccc_fast.sh",
            },
            "toolchains": tools["toolchains"],
            "cpu": cpu_info,
            "compile_arms": compiled,
            "exact_output_checks": exact_checks,
            "benchmarks": benchmarks,
            "measurement_protocol": {
                "compiler_flags": {arm["name"]: ["-std=c11", arm["opt"], "-mavx2", "-mfma"] for arm in arms},
                "translation_units": "driver and kernels compiled separately; no LTO",
                "linker": "GCC 16.2 links each driver/kernel object pair",
                "differential_policy": "exact stdout, stderr and exit status across arms; driver bit-checks every output float against a scalar reference; timed checksums match per paired block",
                "timed_region": "repeated noinline external kernel calls only; initialization, output validation and checksum are outside the interval",
                "clock": "clock_gettime(CLOCK_MONOTONIC_RAW)",
                "warmup_calls_per_process": 5,
                "exact_check_seeds": list(EXACT_SEEDS),
                "paired_blocks": args.rounds,
                "per_block_seed_formula": f"{SEED_BASE:#x} + block*{SEED_STEP:#x} + kernel_index*{SEED_KERNEL_STEP:#x}",
                "randomized_order_seed": f"{ORDER_SEED:#x}",
                "default_target_sample_duration_ns": target_ns,
                "minimum_sample_duration_ns": minimum_ns,
                "paired_statistic": "median paired per-call runtime ratio; deterministic 95% bootstrap percentile interval",
                "affinity": "runtime checks and samples pinned to one allowed logical CPU" if cpu is not None else "runtime samples are unpinned",
                "scope_note": "Reconstructed source kernels only; no historical perf4.c identity claim; VM screening only.",
            },
        }
        write_json(output, report)
        print(f"scoreboard comparison complete: {json_path(output)}")
        print(f"assembly: {json_path(assembly_dir)}")
        for kernel, data in benchmarks.items():
            print(kernel)
            for label, comparison in data["paired_comparisons"].items():
                lo, hi = comparison["bootstrap_95_percentile_ci_for_paired_median"]
                print(
                    f"  {label}: median={comparison['median_ratio_left_over_right']:.3f} "
                    f"95% CI=[{lo:.3f}, {hi:.3f}]"
                )
        if "icx2026.2" not in tools["toolchains"]:
            print("ICX: not measured (no authenticated ICX 2026.2 binary supplied)")
        return 0
    except (BenchmarkError, OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f"scoreboard_runner: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
