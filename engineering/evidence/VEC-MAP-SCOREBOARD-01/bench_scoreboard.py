#!/usr/bin/env python3
"""Reproducible paired runtime/codegen scoreboard for VEC-MAP-SCOREBOARD-01.

The kernels and timing driver are separate translation units and are never
linked with LTO. Each arm gets identical source, ISA flags, deterministic
input seeds and paired call counts. The driver verifies every output float
against a scalar C reference before timing and emits a checksum after each
sample. This is a screening benchmark, not a claim about a particular retail
CPU.

The first version of this harness was ignored by the repository-wide
``bench_*`` rule and was not present in the checkout. This tracked script is a
reconstruction from the preserved fixtures, protocol metadata and raw samples;
new output records this script's own hash and is kept separate from the older
baseline/candidate evidence.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import zlib
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[3]
EVIDENCE = Path(__file__).resolve().parent
FIXTURES = EVIDENCE / "fixtures"
KERNEL_SOURCE = FIXTURES / "scoreboard_kernels.c"
DRIVER_SOURCE = FIXTURES / "scoreboard_driver.c"
DEFAULT_LCCC = ROOT / "target/fastbuild/lccc"
DEFAULT_GCC = os.environ.get("GCC16", "gcc-16")
DEFAULT_CLANG = os.environ.get("CLANG", "clang-23")
DEFAULT_ICX = os.environ.get("ICX") or shutil.which("icx") or ""
BASE_FLAGS = ("-std=c11", "-mavx2", "-mfma")
CALIBRATION_REPS = 128
BLOCK_SEED_BASE = 0xBADC0DE0
BLOCK_SEED_STEP = 0x9E3779B1
KERNEL_SEED_STEP = 0x10001
ORDER_SEED = 0x126520261211
CHECK_SEEDS = (0x5EED0001, 0xC001D00D, 0xBAD5EED)
BENCH_RE = re.compile(
    r"^BENCH elapsed_ns=(\d+) reps=(\d+) ns_per_call=([0-9]+(?:\.[0-9]+)?)$",
    re.MULTILINE,
)
RESULT_RE = re.compile(r"^RESULT ([A-Za-z0-9_]+) seed=(\d+) trip=(\d+) hash=([0-9a-f]{16})$", re.MULTILINE)


@dataclass(frozen=True)
class Arm:
    name: str
    compiler: str
    opt: str
    family: str

    @property
    def flags(self) -> tuple[str, ...]:
        return (*BASE_FLAGS, self.opt)


@dataclass
class BuiltArm:
    spec: Arm
    binary: Path
    kernel_asm: Path
    details: dict[str, Any]


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def resolve_executable(value: str | Path | None) -> str | None:
    if value is None or not str(value).strip():
        return None
    raw = str(value).strip()
    if os.sep in raw or (os.altsep and os.altsep in raw):
        path = Path(raw).expanduser()
        if not path.is_absolute():
            path = (Path.cwd() / path).resolve()
        else:
            path = path.resolve()
        return str(path) if path.is_file() and os.access(path, os.X_OK) else None
    found = shutil.which(raw)
    return str(Path(found).resolve()) if found else None


def run(command: list[str], *, timeout: int = 180) -> subprocess.CompletedProcess[str]:
    try:
        return subprocess.run(
            command,
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"timed out after {timeout}s: {' '.join(command)}") from error


def run_checked(command: list[str], *, label: str, timeout: int = 180) -> subprocess.CompletedProcess[str]:
    result = run(command, timeout=timeout)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise RuntimeError(
            f"{label} failed with exit {result.returncode}: {' '.join(command)}\n"
            f"{detail[-4000:]}"
        )
    return result


def compiler_version(command: str, family: str) -> str:
    # The in-tree compiler's banner contains project branding that is not
    # useful as measurement provenance. Its exact executable SHA-256 is the
    # stable identity recorded below.
    if family == "lccc":
        return "identified by executable SHA-256"
    result = run([command, "--version"], timeout=30)
    text = (result.stdout or result.stderr).splitlines()
    return text[0].strip() if result.returncode == 0 and text else "version unavailable"


def compiler_record(command: str, family: str) -> dict[str, Any]:
    path = Path(command).resolve()
    return {
        "command": command,
        "resolved_path": str(path),
        "sha256": sha256_file(path),
        "version_line": compiler_version(command, family),
    }


def path_for_record(path: Path) -> str:
    try:
        return str(path.resolve().relative_to(ROOT))
    except ValueError:
        return str(path.resolve())


def normalized_command(command: list[str], temp_root: Path) -> list[str]:
    out: list[str] = []
    for arg in command:
        value = str(arg)
        value = value.replace(str(temp_root.resolve()), "$TMP")
        value = value.replace(str(ROOT), "$ROOT")
        out.append(value)
    return out


def compile_arm(
    arm: Arm,
    compiler: str,
    linker: str,
    temp_root: Path,
    assembly_dir: Path,
) -> BuiltArm:
    arm_dir = temp_root / arm.name
    arm_dir.mkdir(parents=True, exist_ok=True)
    kernel_obj = arm_dir / "scoreboard_kernels.o"
    driver_obj = arm_dir / "scoreboard_driver.o"
    binary = arm_dir / "scoreboard"
    asm_path = assembly_dir / f"scoreboard_kernels.{arm.name}.s"
    flags = list(arm.flags)
    commands: list[dict[str, Any]] = []

    compile_commands = (
        ("compile kernels", [compiler, *flags, "-c", str(KERNEL_SOURCE), "-o", str(kernel_obj)]),
        ("compile driver", [compiler, *flags, "-c", str(DRIVER_SOURCE), "-o", str(driver_obj)]),
        ("emit kernel assembly", [compiler, *flags, "-S", str(KERNEL_SOURCE), "-o", str(asm_path)]),
        ("link", [linker, str(driver_obj), str(kernel_obj), "-o", str(binary)]),
    )
    for label, command in compile_commands:
        result = run_checked(command, label=f"{arm.name}: {label}")
        commands.append({
            "label": label,
            "command": normalized_command(command, temp_root),
            "returncode": result.returncode,
            "stdout": result.stdout,
            "stderr": result.stderr,
        })

    return BuiltArm(
        spec=arm,
        binary=binary,
        kernel_asm=asm_path,
        details={
            "compiler": compiler,
            "flags": flags,
            "commands": commands,
            "kernel_object_sha256": sha256_file(kernel_obj),
            "driver_object_sha256": sha256_file(driver_obj),
            "binary_sha256": sha256_file(binary),
            "assembly_file": path_for_record(asm_path),
            "assembly_bytes": asm_path.stat().st_size,
            "assembly_sha256": sha256_file(asm_path),
        },
    )


def parse_result(text: str, expected_name: str, expected_seed: int) -> dict[str, Any]:
    matches = list(RESULT_RE.finditer(text))
    if len(matches) != 1:
        raise RuntimeError(f"expected one RESULT line for {expected_name}, got: {text!r}")
    match = matches[0]
    if match.group(1) != expected_name or int(match.group(2)) != expected_seed:
        raise RuntimeError(f"unexpected RESULT identity: {match.group(0)}")
    return {
        "kernel": match.group(1),
        "seed": int(match.group(2)),
        "trip": int(match.group(3)),
        "checksum": match.group(4),
    }


def run_check(binary: Path, kernel: str, seed: int) -> dict[str, Any]:
    command = [str(binary), "check", kernel, str(seed)]
    result = run_checked(command, label=f"exact-output check {kernel} seed={seed}", timeout=120)
    parsed = parse_result(result.stdout, kernel, seed)
    return {
        "returncode": result.returncode,
        "stdout": result.stdout,
        "stderr": result.stderr,
        "stdout_sha256": hashlib.sha256(result.stdout.encode()).hexdigest(),
        **parsed,
    }


def check_all_outputs(arms: dict[str, BuiltArm], seeds: tuple[int, ...]) -> list[dict[str, Any]]:
    checks: list[dict[str, Any]] = []
    for kernel_index, kernel in enumerate(KERNELS):
        for seed in seeds:
            results = {name: run_check(arm.binary, kernel, seed) for name, arm in arms.items()}
            checksums = {result["checksum"] for result in results.values()}
            outputs = {(result["returncode"], result["stdout"], result["stderr"]) for result in results.values()}
            if len(checksums) != 1 or len(outputs) != 1:
                raise RuntimeError(
                    f"exact-output mismatch for {kernel} seed={seed}: "
                    + json.dumps(results, sort_keys=True)
                )
            checks.append({
                "kernel": kernel,
                "kernel_index": kernel_index,
                "seed": seed,
                "exact_stdout_stderr_and_exit_match": True,
                "arms": results,
            })
    return checks


def parse_bench(text: str, kernel: str, seed: int, expected_reps: int) -> dict[str, Any]:
    result = parse_result(text, kernel, seed)
    matches = list(BENCH_RE.finditer(text))
    if len(matches) != 1:
        raise RuntimeError(f"expected one BENCH line for {kernel}, got: {text!r}")
    elapsed_ns, reps, ns_per_call = matches[0].groups()
    elapsed_ns_i, reps_i = int(elapsed_ns), int(reps)
    if reps_i != expected_reps:
        raise RuntimeError(f"driver used {reps_i} repetitions, expected {expected_reps}")
    if elapsed_ns_i <= 0:
        raise RuntimeError(f"non-positive timed interval for {kernel}")
    return {
        **result,
        "elapsed_ns": elapsed_ns_i,
        "reps": reps_i,
        "ns_per_call": float(ns_per_call),
    }


def run_bench(binary: Path, kernel: str, seed: int, reps: int) -> dict[str, Any]:
    command = [str(binary), "bench", kernel, str(seed), str(reps)]
    result = run_checked(command, label=f"timed run {kernel} seed={seed}", timeout=300)
    return parse_bench(result.stdout, kernel, seed, reps)


def percentile(sorted_values: list[float], p: float) -> float:
    if len(sorted_values) == 1:
        return sorted_values[0]
    position = p * (len(sorted_values) - 1)
    lower = math.floor(position)
    upper = math.ceil(position)
    if lower == upper:
        return sorted_values[lower]
    weight = position - lower
    return sorted_values[lower] * (1.0 - weight) + sorted_values[upper] * weight


def bootstrap_median_ci(values: list[float], seed: int, iterations: int = 10000) -> list[float]:
    if not values:
        raise ValueError("bootstrap requires at least one observation")
    rng = random.Random(seed)
    n = len(values)
    medians = sorted(
        statistics.median(values[rng.randrange(n)] for _ in range(n))
        for _ in range(iterations)
    )
    return [percentile(medians, 0.025), percentile(medians, 0.975)]


def deterministic_order(names: list[str], block: int, kernel_index: int) -> list[str]:
    order = list(names)
    rng = random.Random(ORDER_SEED ^ (block * 0x9E3779B97F4A7C15) ^ kernel_index)
    rng.shuffle(order)
    return order


def measure_kernel(
    kernel: str,
    kernel_index: int,
    arms: dict[str, BuiltArm],
    blocks: int,
    target_ns: int,
    minimum_ns: int,
) -> dict[str, Any]:
    calibration_seed = BLOCK_SEED_BASE + kernel_index * KERNEL_SEED_STEP
    calibration: dict[str, Any] = {}
    estimates: list[float] = []
    for name, arm in arms.items():
        sample = run_bench(arm.binary, kernel, calibration_seed, CALIBRATION_REPS)
        calibration[name] = sample
        estimates.append(sample["ns_per_call"])
    fastest_estimate = min(estimates)
    reps = max(CALIBRATION_REPS, math.ceil(target_ns / fastest_estimate))
    accepted: list[dict[str, Any]] = []

    for block in range(blocks):
        seed = BLOCK_SEED_BASE + block * BLOCK_SEED_STEP + kernel_index * KERNEL_SEED_STEP
        order = deterministic_order(list(arms), block, kernel_index)
        discarded: list[dict[str, Any]] = []
        attempt_reps = reps
        for attempt in range(5):
            timed: dict[str, Any] = {}
            for name in order:
                sample = run_bench(arms[name].binary, kernel, seed, attempt_reps)
                timed[name] = sample
            shortest = min(sample["elapsed_ns"] for sample in timed.values())
            if shortest >= minimum_ns:
                checksums = {sample["checksum"] for sample in timed.values()}
                if len(checksums) != 1:
                    raise RuntimeError(
                        f"timed checksum mismatch for {kernel} block={block}: "
                        + json.dumps({name: item["checksum"] for name, item in timed.items()})
                    )
                accepted.append({
                    "block": block,
                    "seed": seed,
                    "reps_per_arm": attempt_reps,
                    "randomized_order": order,
                    "paired_exact_checksum_match": True,
                    "discarded_short_attempts": discarded,
                    "arms": timed,
                })
                break
            discarded.append({
                "attempt": attempt,
                "reps_per_arm": attempt_reps,
                "elapsed_ns_by_arm": {name: item["elapsed_ns"] for name, item in timed.items()},
            })
            scale = max(1.25, (minimum_ns / max(shortest, 1)) * 1.10)
            attempt_reps = max(attempt_reps + 1, math.ceil(attempt_reps * scale))
        else:
            raise RuntimeError(
                f"could not reach minimum sample duration for {kernel} block={block}; "
                f"last reps={attempt_reps}, minimum={minimum_ns}ns"
            )
        reps = attempt_reps

    arm_summary: dict[str, Any] = {}
    for name in arms:
        observations = [sample["arms"][name]["ns_per_call"] for sample in accepted]
        arm_summary[name] = {
            "median_ns_per_call": statistics.median(observations),
            "ns_per_call_by_block": observations,
        }

    paired: dict[str, Any] = {}
    lccc_names = [name for name in arms if name.startswith("lccc-")]
    oracle_names = [name for name in arms if not name.startswith("lccc-")]
    for numerator in lccc_names:
        for denominator in oracle_names:
            ratios = [
                sample["arms"][numerator]["ns_per_call"]
                / sample["arms"][denominator]["ns_per_call"]
                for sample in accepted
            ]
            ci_seed = ORDER_SEED ^ zlib.crc32(f"{kernel}:{numerator}/{denominator}".encode())
            paired[f"{numerator}/{denominator}"] = {
                "numerator": numerator,
                "denominator": denominator,
                "ratio_by_block": ratios,
                "median_ratio": statistics.median(ratios),
                "bootstrap_95_percent_ci": bootstrap_median_ci(ratios, ci_seed),
                "interpretation": "above 1 means numerator is slower",
            }

    return {
        "trip": KERNEL_TRIPS[kernel],
        "calibration_calls_per_arm": CALIBRATION_REPS,
        "calibration": calibration,
        "target_sample_ns": target_ns,
        "minimum_accepted_arm_sample_ns": minimum_ns,
        "arm_summary": arm_summary,
        "paired_comparisons": paired,
        "samples": accepted,
    }


def cpu_identity() -> dict[str, Any]:
    model = "unknown"
    try:
        for line in Path("/proc/cpuinfo").read_text(errors="replace").splitlines():
            if line.lower().startswith("model name"):
                model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    return {
        "model": model,
        "logical_cpus": os.cpu_count(),
        "platform": platform.platform(),
        "machine": platform.machine(),
    }


def git_value(*args: str, default: str = "unknown") -> str:
    result = run(["git", *args], timeout=30)
    return result.stdout.strip() if result.returncode == 0 else default


def fixture_hashes() -> dict[str, str]:
    paths = (Path(__file__).resolve(), KERNEL_SOURCE, DRIVER_SOURCE, ROOT / "src/passes/vectorize.rs")
    return {path_for_record(path): sha256_file(path) for path in paths if path.is_file()}


def self_test() -> int:
    parsed = parse_bench(
        "RESULT probe seed=5 trip=9 hash=0123456789abcdef\n"
        "BENCH elapsed_ns=100 reps=2 ns_per_call=50.000\n",
        "probe",
        5,
        2,
    )
    if parsed["ns_per_call"] != 50.0 or parsed["checksum"] != "0123456789abcdef":
        print("self-test: benchmark parser failed", file=sys.stderr)
        return 1
    ci = bootstrap_median_ci([1.0, 2.0, 3.0, 4.0, 5.0], 17, 1000)
    if not (1.0 <= ci[0] <= 3.0 <= ci[1] <= 5.0):
        print(f"self-test: bootstrap interval failed: {ci}", file=sys.stderr)
        return 1
    if deterministic_order(["a", "b", "c"], 2, 3) != deterministic_order(["a", "b", "c"], 2, 3):
        print("self-test: randomized order is not deterministic", file=sys.stderr)
        return 1
    print("bench_scoreboard self-test: PASS")
    return 0


# The original six kernels retain their order and seeds. Expanded cases are
# appended so old baseline/candidate JSON remains interpretable.
KERNELS = (
    "abs_ternary",
    "select_of_load",
    "ksel_ch",
    "conditional_store",
    "kcond_constant",
    "kcond_dynamic",
    "kcond_dynamic_and",
    "kcond_dynamic_or",
    "kcond_dynamic_mixed",
    "kcond_odd",
)
KERNEL_TRIPS = {
    "abs_ternary": 8192,
    "select_of_load": 8192,
    "ksel_ch": 4096,
    "conditional_store": 8192,
    "kcond_constant": 65536,
    "kcond_dynamic": 4096,
    "kcond_dynamic_and": 4096,
    "kcond_dynamic_or": 4096,
    "kcond_dynamic_mixed": 4096,
    "kcond_odd": 8193,
}


def build_arm_specs(args: argparse.Namespace) -> tuple[list[Arm], list[dict[str, str]]]:
    requested = [
        ("lccc-o2", args.lccc, "-O2", "lccc", True),
        ("lccc-o3", args.lccc, "-O3", "lccc", True),
        ("gcc-o3", args.gcc, "-O3", "gcc", True),
        ("clang-o3", args.clang, "-O3", "clang", False),
        ("icx-o3", args.icx, "-O3", "icx", False),
    ]
    arms: list[Arm] = []
    omitted: list[dict[str, str]] = []
    for name, raw_command, opt, family, required in requested:
        command = resolve_executable(raw_command)
        if command is None:
            if required:
                raise RuntimeError(f"required compiler is unavailable: {raw_command!r} ({name})")
            omitted.append({"arm": name, "requested": str(raw_command or ""), "reason": "compiler not found"})
            continue
        if family == "icx":
            first = compiler_version(command, family).lower()
            if "2026" not in first or "26.2" not in first and "2026.2" not in first:
                # Run an explicitly supplied but non-matching ICX only when the
                # caller opts in; otherwise do not silently label it 2026.2.
                if not args.allow_other_icx:
                    omitted.append({
                        "arm": name,
                        "requested": command,
                        "reason": f"not identified as ICX 2026.2: {first}",
                    })
                    continue
        arms.append(Arm(name=name, compiler=command, opt=opt, family=family))
    return arms, omitted


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lccc", default=os.environ.get("LCCC_BIN", str(DEFAULT_LCCC)))
    parser.add_argument("--gcc", default=DEFAULT_GCC)
    parser.add_argument("--clang", default=DEFAULT_CLANG)
    parser.add_argument("--icx", default=DEFAULT_ICX)
    parser.add_argument("--allow-other-icx", action="store_true",
                        help="include an ICX whose version string is not 2026.2")
    parser.add_argument("--linker", default=DEFAULT_GCC,
                        help="driver used to link every arm (default: GCC 16)")
    parser.add_argument("--output", type=Path,
                        default=Path("/tmp/VEC-MAP-SCOREBOARD-01-current.json"))
    parser.add_argument("--assembly-dir", type=Path,
                        help="where per-arm assembly is written (default: OUTPUT stem + -assembly)")
    parser.add_argument("--blocks", type=int, default=7)
    parser.add_argument("--target-ms", type=float, default=300.0)
    parser.add_argument("--minimum-ms", type=float, default=200.0)
    parser.add_argument("--check-seeds", type=int, default=3)
    parser.add_argument("--smoke", action="store_true",
                        help="one short block and one exact seed; intended only to test the harness")
    parser.add_argument("--force", action="store_true", help="allow replacing output and assembly files")
    parser.add_argument("--self-test", action="store_true", help="test parsers/statistics without compiling")
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()
    if args.blocks < 1 or args.check_seeds < 1:
        parser.error("--blocks and --check-seeds must be positive")
    if args.minimum_ms <= 0 or args.target_ms <= 0 or args.minimum_ms > args.target_ms:
        parser.error("require 0 < --minimum-ms <= --target-ms")
    if args.smoke:
        args.blocks = 1
        args.target_ms = 10.0
        args.minimum_ms = 1.0
        args.check_seeds = 1

    output = args.output.expanduser().resolve()
    assembly_dir = (
        args.assembly_dir.expanduser().resolve()
        if args.assembly_dir
        else output.with_suffix("").with_name(output.stem + "-assembly")
    )
    if output.exists() and not args.force:
        parser.error(f"output exists (choose a new path or use --force): {output}")
    if assembly_dir.exists() and any(assembly_dir.iterdir()) and not args.force:
        parser.error(f"assembly directory is not empty (choose a new path or use --force): {assembly_dir}")

    arms, omitted = build_arm_specs(args)
    linker = resolve_executable(args.linker)
    if linker is None:
        parser.error(f"linker is unavailable: {args.linker!r}")
    assembly_dir.mkdir(parents=True, exist_ok=True)
    target_ns = int(args.target_ms * 1_000_000)
    minimum_ns = int(args.minimum_ms * 1_000_000)
    seed_count = args.check_seeds
    seeds = CHECK_SEEDS[:seed_count] if seed_count <= len(CHECK_SEEDS) else tuple(
        CHECK_SEEDS[i % len(CHECK_SEEDS)] + i * 0x9E3779B1 for i in range(seed_count)
    )

    link_record = compiler_record(linker, "gcc")
    built: dict[str, BuiltArm] = {}
    try:
        with tempfile.TemporaryDirectory(prefix="vec-map-scoreboard-") as temp_name:
            temp_root = Path(temp_name)
            for spec in arms:
                built[spec.name] = compile_arm(spec, spec.compiler, linker, temp_root, assembly_dir)

            exact_checks = check_all_outputs(built, tuple(seeds))
            benchmark_results: dict[str, Any] = {}
            total = len(KERNELS)
            for index, kernel in enumerate(KERNELS):
                print(f"[{index + 1}/{total}] {kernel}", flush=True)
                benchmark_results[kernel] = measure_kernel(
                    kernel, index, built, args.blocks, target_ns, minimum_ns
                )

            compile_arms = {
                name: {
                    **arm.details,
                    "opt": arm.spec.opt,
                    "family": arm.spec.family,
                    "compiler_record": compiler_record(arm.spec.compiler, arm.spec.family),
                }
                for name, arm in built.items()
            }

            assembly_artifacts = {
                name: {
                    "path": arm.details["assembly_file"],
                    "bytes": arm.details["assembly_bytes"],
                    "sha256": arm.details["assembly_sha256"],
                }
                for name, arm in built.items()
            }
            result: dict[str, Any] = {
                "schema": "VEC-MAP-SCOREBOARD-01-current-v1",
                "task_id": "VEC-MAP-SCOREBOARD-01/current-expanded-maps",
                "status": "PASS",
                "repository": "ms178/lccc",
                "git_head": git_value("rev-parse", "HEAD"),
                "working_tree_clean": not bool(git_value("status", "--porcelain")),
                "measured_at_utc": datetime.now(timezone.utc).isoformat(),
                "cpu": cpu_identity(),
                "source_fixtures": fixture_hashes(),
                "toolchains": {
                    **{name: compiler_record(arm.spec.compiler, arm.spec.family)
                       for name, arm in built.items()},
                    "linker": link_record,
                },
                "omitted_toolchains": omitted,
                "build_binary": {
                    "path": str(Path(args.lccc).expanduser()),
                    "sha256": sha256_file(Path(args.lccc).expanduser().resolve()),
                },
                "compile_arms": compile_arms,
                "exact_output_checks": {
                    "seed_count_per_kernel": len(seeds),
                    "checks": exact_checks,
                    "exact_stdout_stderr_and_exit_match": True,
                    "driver_checks_each_float_bit_against_scalar_reference": True,
                },
                "measurement_protocol": {
                    "compiler_flags": {name: list(arm.spec.flags) for name, arm in built.items()},
                    "linker": str(linker),
                    "translation_units": "driver and kernels compiled separately; no LTO",
                    "timed_region": "repeated noinline external kernel calls only; driver initialization, reference checks, and checksums are outside the timed interval",
                    "clock": "clock_gettime(CLOCK_MONOTONIC_RAW)",
                    "warmup_calls_per_process": 5,
                    "calibration_calls_per_arm_and_kernel": CALIBRATION_REPS,
                    "paired_blocks": args.blocks,
                    "target_sample_ns": target_ns,
                    "minimum_accepted_arm_sample_ns": minimum_ns,
                    "per_block_seed_formula": "0xBADC0DE0 + block*0x9E3779B1 + kernel_index*0x10001",
                    "randomized_order_seed": hex(ORDER_SEED),
                    "paired_statistic": "paired per-call runtime ratio by shared seed/block; median and deterministic bootstrap percentile interval",
                    "ratio_interpretation": "ratio > 1 means the numerator is slower",
                    "historical_fixture_reconstruction_note": "The original /home/user/bench/perf4.c was unavailable; the six legacy kernels are reconstructions, with dynamic short-circuit and odd-trip rows added as separate fixtures.",
                    "harness_reconstruction_note": "The original ignored benchmark driver was missing from the checkout; this tracked implementation records its own source hash and writes separate output.",
                },
                "artifact_hashes": {"assembly": assembly_artifacts},
                "benchmarks": benchmark_results,
            }

            output.parent.mkdir(parents=True, exist_ok=True)
            temp_output = output.with_name(output.name + f".tmp.{os.getpid()}")
            temp_output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
            os.replace(temp_output, output)
    except (OSError, RuntimeError, ValueError) as error:
        print(f"bench_scoreboard: FAIL: {error}", file=sys.stderr)
        return 1

    print(f"exact-output checks: {len(exact_checks)} kernels/seeds, {len(built)} arms: PASS")
    print(f"measurements: {output}")
    print(f"assembly: {assembly_dir}")
    for kernel, result in benchmark_results.items():
        ratios = result["paired_comparisons"]
        summary = ", ".join(
            f"{name}={entry['median_ratio']:.3f}"
            for name, entry in ratios.items()
        )
        print(f"  {kernel}: {summary or 'no external oracle arm'}")
    for item in omitted:
        print(f"  omitted {item['arm']}: {item['reason']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
