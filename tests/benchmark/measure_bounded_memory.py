#!/usr/bin/env python3
"""Price bounded-memory rules against baseline and exact GCC/Clang/ICX.

Identical source and GCC-built driver, randomized paired native rounds,
independent value/checksum checks before timings. QEMU is never a timer.
The hand-written pre-change alternatives remain separate arms, not gains
attributed to the candidate. Hosted runs require the exact ICX comparator.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import time

HERE = Path(__file__).resolve().parent / "fixtures"
CASES = [
    "head-observation",
    "ordering8",
    "equality32",
    "equality15",
    "literal-length",
    "literal-bound",
    "literal-needle",
    "equality64",
    "equality31",
]


def checked(command, env):
    r = subprocess.run(
        [str(x) for x in command], env=env, capture_output=True, timeout=90
    )
    if r.returncode or r.stderr:
        raise RuntimeError(
            f"{command}: rc={r.returncode}, stderr={r.stderr.decode(errors='replace')}"
        )
    return r.stdout.decode()


def digest(p):
    return hashlib.sha256(Path(p).read_bytes()).hexdigest()


def summary(samples):
    m = statistics.median(samples)
    return {
        "median": m,
        "relative_mad": statistics.median(abs(x - m) for x in samples) / m,
        "samples": samples,
    }


def sample(command, passes, env):
    elapsed, calls, checksum = map(int, checked([*command, passes], env).split())
    if elapsed <= 0 or calls != passes * 64:
        raise ValueError("invalid timer accounting")
    return elapsed / calls


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", required=True)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--clang", required=True)
    ap.add_argument("--icx")
    ap.add_argument("--m32", action="store_true")
    ap.add_argument("--native", action="store_true")
    ap.add_argument("--rounds", type=int, default=11)
    ap.add_argument("--passes", type=int, default=65536)
    ap.add_argument("--json", required=True)
    a = ap.parse_args()
    if a.rounds < 9 or not 1 <= a.passes <= 10000000:
        raise ValueError("invalid sampling budget")
    env = {
        k: v
        for k, v in os.environ.items()
        if k == "LCCC_SYSROOT" or not k.startswith(("CCC_", "LCCC_"))
    }
    env.update(CCC_VERIFY_IR="abort", CCC_VERIFY_REGALLOC="1")
    cc = {"candidate": a.lccc, "baseline": a.baseline, "gcc": a.gcc, "clang": a.clang}
    if a.icx:
        cc["icx"] = a.icx
    cc = {k: str(Path(shutil.which(v) or v).resolve()) for k, v in cc.items()}
    if checked([cc["gcc"], "-dumpfullversion"], env).strip() != "16.2.0":
        raise ValueError("GCC must be 16.2.0")
    if not re.search(
        r"clang version 23\.1\.7\b", checked([cc["clang"], "--version"], env)
    ):
        raise ValueError("Clang must be 23.1.7")
    if a.icx and not re.search(
        r"Compiler 2026\.2(?:\.\d+)?\b", checked([cc["icx"], "--version"], env)
    ):
        raise ValueError("ICX must be Intel PPA 2026.2")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    flags = ["-O2", "-std=gnu17", "-Wall", "-Wextra", "-Werror", "-fno-pie", "-fno-pic"]
    if a.m32:
        flags += ["-m32"]
    if a.native:
        flags += ["-march=native"]
    receipt = {
        "complete": False,
        "scope": "same-source bounded kernels, not whole-application or cross-ISA performance",
        "start": time.time(),
        "cpu": cpu,
        "cpu_model": next(
            x.split(":", 1)[1].strip()
            for x in Path("/proc/cpuinfo").read_text().splitlines()
            if x.startswith("model name")
        ),
        "flags": flags,
        "rounds": a.rounds,
        "passes": a.passes,
        "compilers": {
            k: {
                "path": v,
                "sha256": digest(v),
                "version": checked([v, "--version"], env).splitlines()[0],
            }
            for k, v in cc.items()
        },
        "sources": {
            n: digest(HERE / n)
            for n in ["bounded_memory_kernels.c", "bounded_memory_driver.c"]
        },
        "cases": {},
    }
    output = Path(a.json)
    artifacts = output.with_suffix("")
    artifacts.mkdir(parents=True, exist_ok=True)
    rng = random.Random(20261203)
    try:
        for case, name in enumerate(CASES):
            print("case", name, flush=True)
            driver = artifacts / f"{case}-driver.o"
            checked(
                [
                    cc["gcc"],
                    *flags,
                    f"-DCASE={case}",
                    "-c",
                    HERE / "bounded_memory_driver.c",
                    "-o",
                    driver,
                ],
                env,
            )
            arms = [(k, v, 0, "-O2", {}) for k, v in cc.items()]
            arms += [
                ("proposed", cc["baseline"], 1, "-O2", {}),
                (
                    "disabled",
                    cc["candidate"],
                    0,
                    "-O2",
                    {"CCC_DISABLE_PASSES": "library_fold"},
                ),
                ("size", cc["candidate"], 0, "-Os", {}),
            ]
            if case in [1, 2, 3, 6, 7, 8]:
                arms.append(("alternative", cc["baseline"], 2, "-O2", {}))
            data = {
                "objects": {},
                "ns_per_call": {},
                "paired_candidate_ratios": {},
                "order": [],
            }
            receipt["cases"][name] = data
            executables = {}
            for label, compiler, variant, opt, extra in arms:
                obj = artifacts / f"{case}-{label}.o"
                asm = obj.with_suffix(".s")
                exe = obj.with_suffix("")
                common = [
                    compiler,
                    *flags,
                    opt,
                    f"-DCASE={case}",
                    f"-DVARIANT={variant}",
                ]
                checked(
                    [*common, "-c", HERE / "bounded_memory_kernels.c", "-o", obj],
                    env | extra,
                )
                checked(
                    [*common, "-S", HERE / "bounded_memory_kernels.c", "-o", asm],
                    env | extra,
                )
                link = cc["icx"] if label == "icx" else cc["gcc"]
                checked(
                    [
                        link,
                        *(["-m32"] if a.m32 else []),
                        "-no-pie",
                        driver,
                        obj,
                        "-o",
                        exe,
                    ],
                    env,
                )
                symbol = next(
                    x
                    for x in checked(["nm", "-S", obj], env).splitlines()
                    if x.endswith(" query")
                )
                data["objects"][label] = {
                    "sha256": digest(obj),
                    "symbol_bytes": int(symbol.split()[1], 16),
                }
                executables[label] = exe
            samples = {mode: {label: [] for label in executables} for mode in range(4)}
            for mode in range(4):
                for exe in executables.values():
                    sample([exe, mode], 4096, env)
            for _ in range(a.rounds):
                order = [(m, k) for m in range(4) for k in executables]
                rng.shuffle(order)
                data["order"].append(order)
                for mode, label in order:
                    samples[mode][label].append(
                        sample([executables[label], mode], a.passes, env)
                    )
            for mode in range(4):
                data["ns_per_call"][mode] = {
                    k: summary(v) for k, v in samples[mode].items()
                }
                data["paired_candidate_ratios"][mode] = {
                    k: summary([x / y for x, y in zip(samples[mode]["candidate"], v)])
                    for k, v in samples[mode].items()
                    if k != "candidate"
                }
                print(
                    " ",
                    mode,
                    " ".join(
                        f"{k}={statistics.median(v):.3f}"
                        for k, v in samples[mode].items()
                    ),
                    flush=True,
                )
        receipt["complete"] = True
    except Exception as error:
        receipt["failure"] = f"{type(error).__name__}: {error}"
        raise
    finally:
        output.write_text(json.dumps(receipt, indent=2) + "\n")
    print("PASS checked bounded-memory comparisons", output, flush=True)


if __name__ == "__main__":
    main()
