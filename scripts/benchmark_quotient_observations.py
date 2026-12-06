#!/usr/bin/env python3
"""Native paired pricing for LLVM #238952/#244101, with immutable baseline.

All kernels share one GCC-built driver. Three object orders and an independent
baseline-compiler control expose call/layout noise. Raw samples are TSV, and
byte hashes identify every input/compiler. These are NOT application timings.
"""
import argparse
import csv
import hashlib
import os
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests/benchmark/fixtures"
LABELS = ("baseline", "candidate", "control", "gcc", "clang")
CASES = ("quotient-zext32", "quotient-full64", "one-hot-or32", "unchanged-control")


def run(command, env):
    result = subprocess.run(command, env=env, check=True, capture_output=True, timeout=180)
    if b"warning:" in result.stderr.lower():
        raise RuntimeError(result.stderr.decode())
    return result.stdout.decode()


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def parse_samples(text, pairs):
    samples = {label: {} for label in LABELS}
    for line in text.splitlines():
        round_text, label, ns_text = line.split("\t")
        round_id, ns = int(round_text), int(ns_text)
        if label not in samples or round_id in samples[label] or ns <= 0:
            raise ValueError(f"invalid timing row: {line}")
        samples[label][round_id] = ns
    if any(set(values) != set(range(pairs)) for values in samples.values()):
        raise ValueError("missing paired measurements")
    return samples


def price(args, env, compilers, raw, summary):
    writer = csv.writer(raw, delimiter="\t", lineterminator="\n")
    writer.writerow(("case", "mode", "layout", "pattern", "round", "compiler", "ns"))
    with tempfile.TemporaryDirectory(prefix="lccc-quotient-pricing-") as tmp:
        work = Path(tmp)
        for case, name in enumerate(CASES):
            for batch in (0, 1):
                mode = "batch" if batch else "scalar"
                defines = [f"-DBENCH_CASE={case}", f"-DBATCH_MODE={batch}"]
                objects = {}
                for label, compiler in compilers.items():
                    obj = work / f"{label}.o"
                    run([compiler, "-O2", "-fno-pic", "-fno-pie", "-Wall", "-Wextra", "-Werror",
                         *defines, f"-Dkernel=kernel_{label}", "-c",
                         str(FIXTURES / "quotient_observation_kernels.c"), "-o", str(obj)], env)
                    objects[label] = str(obj)
                driver = work / "driver.o"
                run([args.gcc, "-O2", "-fno-pic", "-fno-pie", "-Wall", "-Wextra", "-Werror",
                     *defines, "-c", str(FIXTURES / "quotient_observation_driver.c"), "-o", str(driver)], env)
                layouts = (LABELS, tuple(reversed(LABELS)), ("gcc", "baseline", "clang", "candidate", "control"))
                for layout, order in enumerate(layouts):
                    binary = work / f"benchmark-{layout}"
                    run([args.gcc, "-no-pie", str(driver), *(objects[label] for label in order), "-o", str(binary)], env)
                    symbols = run(["nm", "-n", str(binary)], env)
                    summary.append(f"{name}/{mode}/{layout} kernel addresses: " + ", ".join(
                        line.strip() for line in symbols.splitlines() if " kernel_" in line))
                    for pattern in range(4):
                        text = run([str(binary), str(args.pairs), str(args.repetitions), str(pattern)], env)
                        samples = parse_samples(text, args.pairs)
                        for label in LABELS:
                            for round_id, ns in samples[label].items():
                                writer.writerow((name, mode, layout, pattern, round_id, label, ns))
                        raw.flush()
                        base = samples["baseline"]
                        ratios = {label: statistics.median(samples[label][i] / base[i] for i in base)
                                  for label in LABELS if label != "baseline"}
                        minimum = min(min(values.values()) for values in samples.values()) / 1e6
                        result = (f"{name}/{mode}/{layout}/{pattern}: candidate/base={ratios['candidate']:.5f}; "
                                  f"control/base={ratios['control']:.5f}; gcc/base={ratios['gcc']:.5f}; "
                                  f"clang/base={ratios['clang']:.5f}; shortest_ms={minimum:.3f}")
                        print(result, flush=True)
                        summary.append(result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--baseline", required=True, help="immutable pre-change compiler, not whole-pass disable")
    parser.add_argument("--gcc", default="gcc-16")
    parser.add_argument("--clang", required=True)
    parser.add_argument("--pairs", type=int, default=21)
    parser.add_argument("--repetitions", type=int, default=1024, help="4096 scalar calls/elements per repetition")
    parser.add_argument("--cpu", type=int)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.pairs < 3 or args.repetitions < 1:
        parser.error("at least three pairs and positive repetitions required")
    cpus = os.sched_getaffinity(0)
    cpu = min(cpus) if args.cpu is None else args.cpu
    if cpu not in cpus:
        parser.error("requested CPU is outside allowed affinity")
    os.sched_setaffinity(0, {cpu})
    env = os.environ.copy()
    env.pop("CCC_DISABLE_PASSES", None)
    env.update(CCC_VERIFY_IR="abort", CCC_VALIDATE_SSA="1", CCC_VERIFY_REGALLOC="1")
    if run([args.gcc, "-dumpfullversion"], env).strip() != "16.2.0":
        raise ValueError("exact GCC 16.2.0 is required")
    if run([args.clang, "-dumpversion"], env).strip() != "23.1.7":
        raise ValueError("exact Clang 23.1.7 is required")
    compilers = dict(zip(LABELS, (args.baseline, args.candidate, args.baseline, args.gcc, args.clang)))
    summary = [f"Native synthetic kernel pricing; affinity={cpu}; pairs={args.pairs}; repetitions={args.repetitions}.",
               "Clock: CLOCK_MONOTONIC_RAW; one full warmup; all elements checked before timing.",
               "ICX is not measured by this local script; hosted ICX correctness is a separate result.",
               "Lower candidate/base is better; ratios are median paired ratios, not ratios of medians."]
    for label, compiler in compilers.items():
        resolved = shutil.which(compiler) or compiler
        summary.append(f"{label}: {resolved}; sha256={digest(resolved)}; {run([compiler, '--version'], env).splitlines()[0]}")
    for name in ("quotient_observation_kernels.c", "quotient_observation_driver.c"):
        summary.append(f"source {name}: sha256={digest(FIXTURES / name)}")
    cpuinfo = Path("/proc/cpuinfo").read_text()
    summary.extend(line for line in cpuinfo.splitlines()[:40] if line.startswith(("model name", "cpu family", "model\t", "microcode")))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    report_path = args.output.with_suffix(".txt")
    report_path.write_text("\n".join(summary) + "\nINCOMPLETE: timings have not finished\n")
    with args.output.open("w") as raw:
        price(args, env, compilers, raw, summary)
    report_path.write_text("\n".join(summary) + "\nCOMPLETE\n")


if __name__ == "__main__":
    main()
