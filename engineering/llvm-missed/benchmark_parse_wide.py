#!/usr/bin/env python3
"""Paired LCCC CVP-on/off timing for reduced U16/U32 parse_wide kernels.

This is a local microbenchmark, not a CI gate or an application-runtime
claim. The workload selects its matching checked-in kernel source unless
--source explicitly overrides it. The runner uses CCC_DISABLE_PASSES=cvp as a
causal control, times both binaries in randomized order on a pinned CPU, and
records raw paired samples and matching checksums in the JSON receipt.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = Path(__file__).with_name("parse-wide-bench.c")
U32_SOURCE = Path(__file__).with_name("parse-wide-u32-bench.c")
DEFAULT_FLAGS = ["-O2", "-march=x86-64-v3", "-fwrapv"]
MODES = {"ascii-mixed": 0, "u16-random": 1, "prefix-boundary": 2}
U32_MODES = {"u32-ascii-mixed": 0, "u32-random": 1, "u32-prefix-boundary": 2}


def command_output(argv: list[str]) -> str:
    return subprocess.check_output(argv, text=True, stderr=subprocess.STDOUT).strip()


def percentile(values: list[float], p: float) -> float:
    ordered = sorted(values)
    pos = (len(ordered) - 1) * p
    lo = int(pos)
    hi = min(lo + 1, len(ordered) - 1)
    weight = pos - lo
    return ordered[lo] * (1 - weight) + ordered[hi] * weight


def bootstrap_median_ci(values: list[float], seed: int, iterations: int = 20_000) -> list[float]:
    rng = random.Random(seed)
    n = len(values)
    boot = [statistics.median(values[rng.randrange(n)] for _ in range(n)) for _ in range(iterations)]
    return [percentile(boot, 0.025), percentile(boot, 0.975)]


def run_sample(binary: Path, calls: int, mode: int, cpu: int) -> tuple[int, str]:
    output = command_output([
        "taskset", "-c", str(cpu), str(binary), str(calls), str(mode),
    ])
    fields = output.split()
    if len(fields) != 2 or not fields[0].isdigit():
        raise RuntimeError(f"unexpected benchmark output from {binary}: {output!r}")
    return int(fields[0]), fields[1]


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", type=Path, default=ROOT / "target/fastbuild/lccc")
    ap.add_argument("--source", type=Path, help="override the workload's pinned C kernel source")
    ap.add_argument(
        "--workload",
        choices=("u16", "u32"),
        default="u16",
        help="select U16/U32 kernel, source and input-mode labels",
    )
    ap.add_argument("--gcc", default="gcc-16", help="GCC 16.2 include-path provider")
    ap.add_argument("--calls", type=int, default=120_000_000)
    ap.add_argument("--warmup-calls", type=int, default=12_000_000)
    ap.add_argument("--rounds", type=int, default=30)
    ap.add_argument("--cpu", type=int, default=0)
    ap.add_argument("--seed", type=int, default=20261208)
    ap.add_argument("--output", type=Path)
    args = ap.parse_args()

    if not args.lccc.is_file() or not os.access(args.lccc, os.X_OK):
        ap.error(f"LCCC binary is not executable: {args.lccc}")
    default_source = SOURCE if args.workload == "u16" else U32_SOURCE
    source_path = (args.source or default_source).resolve()
    if not source_path.is_file():
        ap.error(f"benchmark source is not a file: {source_path}")
    modes = MODES if args.workload == "u16" else U32_MODES
    if args.calls <= 0 or args.calls % 4 or args.warmup_calls <= 0 or args.warmup_calls % 4:
        ap.error("--calls and --warmup-calls must be positive multiples of four")
    if args.rounds < 5:
        ap.error("--rounds must be at least five paired repetitions")
    if shutil.which("taskset") is None:
        ap.error("taskset is required for pinned measurements")
    gcc_path = shutil.which(args.gcc)
    if gcc_path is None:
        ap.error(f"GCC include-path provider not found: {args.gcc}")
    gcc_version = command_output([gcc_path, "-dumpfullversion"])
    if gcc_version != "16.2.0":
        ap.error(f"GCC 16.2.0 is required, got {gcc_version}")
    lccc_path = args.lccc.resolve()
    version_line = command_output([str(lccc_path), "--version"]).splitlines()[0]
    match = re.search(r"\b(\d+\.\d+\.\d+)\b", version_line)
    lccc_version = match.group(1) if match else "unparsed"
    gcc_include = command_output([gcc_path, "-print-file-name=include"])
    flags = [*DEFAULT_FLAGS, f"-I{gcc_include}"]
    reported_flags = [*DEFAULT_FLAGS, "-I<GCC 16.2.0 include directory>"]

    rng = random.Random(args.seed)
    records: dict[str, list[dict[str, int]]] = {name: [] for name in modes}
    checksums: dict[str, str] = {}
    with tempfile.TemporaryDirectory(prefix="lccc-parse-wide-bench-") as temp:
        tmp = Path(temp)
        binaries = {"cvp-on": tmp / "cvp-on", "cvp-off": tmp / "cvp-off"}
        for name, binary in binaries.items():
            env = os.environ.copy()
            if name == "cvp-off":
                env["CCC_DISABLE_PASSES"] = "cvp"
            subprocess.run(
                [str(lccc_path), *flags, str(source_path), "-o", str(binary)],
                check=True,
                env=env,
                text=True,
                capture_output=True,
            )

        # Warm both candidates on every workload. Warm-up call counts may
        # differ from the measured count, so compare their checksums only with
        # each other; the first timed pair establishes the measurement checksum.
        for mode_name, mode_id in modes.items():
            warm_checksums = {
                name: run_sample(binary, args.warmup_calls, mode_id, args.cpu)[1]
                for name, binary in binaries.items()
            }
            if len(set(warm_checksums.values())) != 1:
                raise SystemExit(f"warm-up checksum mismatch for {mode_name}: {warm_checksums}")

        for mode_name, mode_id in modes.items():
            for _ in range(args.rounds):
                order = list(binaries)
                rng.shuffle(order)
                pair: dict[str, int] = {}
                pair_checksums: dict[str, str] = {}
                for name in order:
                    elapsed, checksum = run_sample(binaries[name], args.calls, mode_id, args.cpu)
                    pair[name] = elapsed
                    pair_checksums[name] = checksum
                if pair_checksums["cvp-on"] != pair_checksums["cvp-off"]:
                    raise SystemExit(
                        f"timed checksum mismatch for {mode_name}: {pair_checksums}"
                    )
                if mode_name not in checksums:
                    checksums[mode_name] = pair_checksums["cvp-on"]
                elif pair_checksums["cvp-on"] != checksums[mode_name]:
                    raise SystemExit(
                        f"checksum changed during timing for {mode_name}: "
                        f"{pair_checksums['cvp-on']} != {checksums[mode_name]}"
                    )
                records[mode_name].append(pair)

    summary: dict[str, dict[str, object]] = {}
    for mode_name, pairs in records.items():
        on = [pair["cvp-on"] for pair in pairs]
        off = [pair["cvp-off"] for pair in pairs]
        ratios = [a / b for a, b in zip(on, off)]
        summary[mode_name] = {
            "cvp_on_median_ns": statistics.median(on),
            "cvp_on_range_ns": [min(on), max(on)],
            "cvp_off_median_ns": statistics.median(off),
            "cvp_off_range_ns": [min(off), max(off)],
            "paired_on_over_off_median_ratio": statistics.median(ratios),
            "paired_ratio_bootstrap_95pct": bootstrap_median_ci(
                ratios, args.seed + modes[mode_name]
            ),
            "pairs_on_slower": sum(a > b for a, b in zip(on, off)),
            "checksum": checksums[mode_name],
        }

    cpu = "unknown"
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.exists():
        for line in cpuinfo.read_text(errors="replace").splitlines():
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    result = {
        "scope": "synthetic parse_wide microbenchmark; not an application-wide runtime claim",
        "workload": args.workload,
        "source_file": source_path.name,
        "cpu": cpu,
        "os": platform.platform(),
        "affinity": f"taskset -c {args.cpu}",
        "calls_per_sample": args.calls,
        "warmup_calls_per_candidate_mode": args.warmup_calls,
        "paired_repetitions_per_input_mode": args.rounds,
        "random_seed": args.seed,
        "flags": reported_flags,
        "lccc_version": lccc_version,
        "lccc_sha256": sha256(lccc_path),
        "gcc_version": gcc_version,
        "source_sha256": sha256(source_path),
        "input_modes": modes,
        "checksums": checksums,
        "summary": summary,
        "raw_paired_timings_ns": records,
    }
    text = json.dumps(result, indent=2, sort_keys=True) + "\n"
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text)
    print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
