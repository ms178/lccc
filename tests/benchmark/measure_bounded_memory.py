#!/usr/bin/env python3
"""Price bounded-memory rules against baseline and exact GCC/Clang/ICX.

Identical source and GCC-built driver, randomized paired native rounds,
independent value/checksum checks before timings. QEMU is never a timer.
The hand-written pre-change alternatives remain separate arms, not gains
attributed to the candidate. Hosted runs require the exact ICX comparator.
"""

import argparse
import hashlib
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import time

from measure_bounded_scan import measurement_env, saved_record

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
    "equality128",
    "literal-head",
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
    rng = random.Random(20261203)
    medians = sorted(
        statistics.median(rng.choices(samples, k=len(samples))) for _ in range(2000)
    )
    return {
        "median": m,
        "min": min(samples),
        "max": max(samples),
        "median_ci95": [medians[49], medians[1949]],
        "relative_mad": statistics.median(abs(x - m) for x in samples) / m,
        "samples": samples,
    }


def checksum_for(case, mode, passes):
    """Independent integer model of the driver's 64 rows (including wrap)."""
    if not 0 <= case < len(CASES) or not 0 <= mode < 4 or passes <= 0:
        raise ValueError("invalid case, distribution or work count")
    total = 0
    for row in range(64):
        n = [0, 17, (1 << 64) - 1, (row * 11) % 24][mode]
        if case == 0:
            byte = (row * 19) & 127
            mixed = [byte + 256, 128, -1, (37 * 37 + row * 19) & 127][row % 4]
            c = [byte, 128, 0x1FF, mixed][mode]
            value = int(byte == c & 255)
        elif case in (1, 2, 3, 7, 8, 9):
            limit = {1: 8, 2: 32, 3: 15, 7: 64, 8: 31, 9: 128}[case]
            at = [0, limit - 1, limit, (row * 7) % (limit + 1)][mode]
            if case == 1:
                byte = (at * 37 + row * 19) & 255
                other = byte ^ (1 << (row % 8))
                value = (int(byte > other) - int(byte < other)) if at < limit else 0
            else:
                value = int(at >= limit)
        elif case == 4:
            value = min(n, 17)
        elif case == 5:
            value = 6 if n > 5 else 0
        else:
            needles = [97, 98, 99, 128, 122, 0, -128, 0x161]
            c = [97, 128, 122, needles[row % 8]][mode] & 255
            value = int(c == 97) if case == 10 else b"abac\x80".find(bytes([c])) + 1
        total += value + row
    return (total * passes) & ((1 << 64) - 1)


def parse_sample(text, case, mode, passes):
    elapsed, calls, checksum = map(int, text.split())
    if (
        elapsed <= 0
        or calls != passes * 64
        or checksum != checksum_for(case, mode, passes)
    ):
        raise ValueError("invalid timer accounting or independent checksum")
    return elapsed / calls


def sample(command, case, mode, passes, env):
    return parse_sample(checked([*command, mode, passes], env), case, mode, passes)


def require_mechanism(asm, case, arm, m32):
    """Make a timing arm prove it took the intended path, not just its name."""
    if arm not in ("candidate", "disabled", "size", "o3", "scalar"):
        return
    callee = "strnlen" if case == 4 else "memchr" if case in (0, 5, 6, 10) else "memcmp"
    # Calls may be tail jumps, so match the symbol rather than an opcode.
    present = re.search(r"(?<![\w.])" + callee + r"(?![\w.])", asm) is not None
    keep = arm == "disabled" or case in (0, 9)
    keep |= arm == "size" and case in (1, 2, 3, 6, 7, 8)
    keep |= m32 and case in (1, 2, 7, 8)
    keep |= arm == "scalar" and case == 7
    if case == 0 and arm not in ("disabled", "size"):
        if not re.search(r"\b(?:movzbl|cmpb|movb)\b[^\n]*\(", asm) or not re.search(
            r"\bj(?:e|ne|z|nz)\b", asm
        ):
            raise ValueError(
                f"{arm}: missing explicit nonzero guard or one-byte fast path"
            )
    if present != keep:
        raise ValueError(
            f"{CASES[case]}/{arm}/m32={m32}: expected {callee} call={keep}"
        )


def unchanged_control(case, m32, objects):
    if case != 9 and not (m32 and case in (1, 2, 3, 7, 8)):
        return None
    if objects["candidate"]["text_sha256"] != objects["baseline"]["text_sha256"]:
        raise ValueError(
            f"{CASES[case]}: unchanged-text control changed; reprice and relabel it"
        )
    return True


def ratio_range(cells, arm):
    rows = [row[arm] for row in cells.values()]
    return [
        round(value, 4)
        for value in (
            min(row["median"] for row in rows),
            max(row["median"] for row in rows),
            min(row["median_ci95"][0] for row in rows),
            max(row["median_ci95"][1] for row in rows),
        )
    ]


def ci_summaries(data, profile):
    """Keep both profiles and all vendor gaps visible within Actions' notice
    budget. Raw per-round samples stay in the artifact; arrays name columns.
    """
    if not data.get("complete"):
        raise ValueError("cannot publish incomplete measurements")
    arms = [
        arm for arm in ("baseline", "gcc", "clang", "icx") if arm in data["compilers"]
    ]
    compact = {
        "profile": profile,
        "cpu": data["cpu_model"],
        "rounds": data["rounds"],
        "passes": data["passes"],
        "arms": arms,
        "byte_columns": ["candidate", *arms],
        "ratio_columns": ["min_median", "max_median", "min_ci95_low", "max_ci95_high"],
        "cases": {},
    }
    alternatives = []
    for case, row in data["cases"].items():
        cells = row["paired_candidate_ratios"]
        if {str(mode) for mode in cells} != {"0", "1", "2", "3"}:
            raise ValueError("cannot publish missing distributions")
        compact["cases"][case] = {
            "bytes": [
                row["objects"][arm]["symbol_bytes"] for arm in ["candidate", *arms]
            ],
            "ratios": [ratio_range(cells, arm) for arm in arms],
            "unchanged_text": row.get("unchanged_text", False),
        }
        extra = [
            arm for arm in row["objects"] if arm.startswith(("packed-wide", "xor-test"))
        ]
        if extra:
            alternatives.append(
                (
                    "Bounded memory alternatives",
                    {
                        "profile": profile,
                        "case": case,
                        "cpu": data["cpu_model"],
                        "rounds": data["rounds"],
                        "bytes": {
                            arm: row["objects"][arm]["symbol_bytes"]
                            for arm in ["candidate", *extra]
                        },
                        "candidate_ratios": {
                            str(mode): {
                                arm: [
                                    round(r[arm]["median"], 4),
                                    *[round(x, 4) for x in r[arm]["median_ci95"]],
                                ]
                                for arm in extra
                            }
                            for mode, r in cells.items()
                        },
                    },
                )
            )
    return [("Bounded memory budgets", compact), *alternatives]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--lccc", required=True)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--gcc", default="gcc-16")
    ap.add_argument("--clang", required=True)
    ap.add_argument("--icx")
    ap.add_argument(
        "--cases", help="comma-separated targeted subset; default: all eleven cases"
    )
    ap.add_argument("--m32", action="store_true")
    ap.add_argument("--native", action="store_true")
    ap.add_argument("--rounds", type=int, default=11)
    ap.add_argument("--passes", type=int, default=65536)
    ap.add_argument("--json", required=True)
    a = ap.parse_args()
    selected = a.cases.split(",") if a.cases else CASES
    if (
        len(selected) != len(set(selected))
        or not selected
        or not set(selected) <= set(CASES)
    ):
        raise ValueError("unknown or duplicate benchmark case")
    if a.rounds < 9 or not 1 <= a.passes <= 10000000:
        raise ValueError("invalid sampling budget")
    env = measurement_env(os.environ)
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
    flags = ["-std=gnu17", "-Wall", "-Wextra", "-Werror", "-fno-pie", "-fno-pic"]
    if a.m32:
        flags += ["-m32"]
    if a.native:
        flags += ["-march=native"]
    cpu_rows = [
        dict(line.split(":", 1) for line in block.splitlines() if ":" in line)
        for block in Path("/proc/cpuinfo").read_text().split("\n\n")
    ]
    cpu_rows = [{k.strip(): v.strip() for k, v in row.items()} for row in cpu_rows]
    cpu_avx2 = any(
        row.get("processor") == str(cpu) and "avx2" in row.get("flags", "").split()
        for row in cpu_rows
    )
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
        "selected_cases": selected,
        "cases": {},
    }
    output = Path(a.json)
    artifacts = output.with_suffix("")
    artifacts.mkdir(parents=True, exist_ok=True)
    rng = random.Random(20261203)
    with saved_record(output, receipt):
        for case, name in enumerate(CASES):
            if name not in selected:
                continue
            print("case", name, flush=True)
            driver = artifacts / f"{case}-driver.o"
            checked(
                [
                    cc["gcc"],
                    *flags,
                    "-O2",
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
                (
                    "disabled",
                    cc["candidate"],
                    0,
                    "-O2",
                    {"CCC_DISABLE_PASSES": "library_fold"},
                ),
                ("size", cc["candidate"], 0, "-Os", {}),
                ("o3", cc["candidate"], 0, "-O3", {}),
            ]
            if case != 9:
                arms.append(("proposed", cc["baseline"], 1, "-O2", {}))
            if not a.m32:
                arms.append(("scalar", cc["candidate"], 0, "-O2", {}))
            if case in [0, 1, 2, 3, 6, 7, 8]:
                arms.append(("alternative", cc["baseline"], 2, "-O2", {}))
            if not a.m32 and case in [2, 6, 7, 8]:
                arms.append(("packed", cc["baseline"], 3, "-O2", {}))
                arms.append(("packed-gcc", cc["gcc"], 3, "-O2", {}))
            if a.native and not a.m32 and cpu_avx2 and case in (2, 7, 9):
                arms.append(("packed-wide", cc["baseline"], 4, "-O2", {}))
                arms.append(("xor-test", cc["candidate"], 5, "-O2", {}))
                arms.append(("xor-test-before", cc["baseline"], 5, "-O2", {}))
                for vendor in ("gcc", "clang", "icx"):
                    if vendor in cc:
                        arms.append((f"packed-wide-{vendor}", cc[vendor], 4, "-O2", {}))
                        arms.append((f"xor-test-{vendor}", cc[vendor], 5, "-O2", {}))
            data = {
                "distribution_names": (
                    ["first", "tail-1023", "absent", "mixed-0-1023-absent-37"]
                    if case == 0
                    else ["mode-0", "mode-1", "mode-2", "mode-3"]
                ),
                "objects": {},
                "ns_per_call": {},
                "paired_candidate_ratios": {},
                "order": [],
            }
            receipt["cases"][name] = data
            executables = {}
            for label, compiler, variant, opt, extra in arms:
                receipt["active_arm"] = f"{name}/{label}"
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
                if label == "scalar":
                    common.append("-mno-sse2")
                checked(
                    [*common, "-c", HERE / "bounded_memory_kernels.c", "-o", obj],
                    env | extra,
                )
                checked(
                    [*common, "-S", HERE / "bounded_memory_kernels.c", "-o", asm],
                    env | extra,
                )
                require_mechanism(asm.read_text(), case, label, a.m32)
                text = obj.with_suffix(".text")
                checked(["objcopy", "--dump-section", f".text={text}", obj], env)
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
                    "assembly_sha256": digest(asm),
                    "text_sha256": digest(text),
                    "driver_sha256": digest(driver),
                    "symbol_bytes": int(symbol.split()[1], 16),
                    "flags": common[1:],
                    "env": extra,
                    "link_driver": link,
                }
                executables[label] = exe
            # Do not turn process-timing noise into a gain for an unchanged
            # retained call, or the deliberately restored i686 scalar path.
            control = unchanged_control(case, a.m32, data["objects"])
            if control is not None:
                data["unchanged_text"] = control
            samples = {mode: {label: [] for label in executables} for mode in range(4)}
            for mode in range(4):
                for exe in executables.values():
                    sample([exe], case, mode, 4096, env)
            for _ in range(a.rounds):
                order = [(m, k) for m in range(4) for k in executables]
                rng.shuffle(order)
                data["order"].append(order)
                for mode, label in order:
                    samples[mode][label].append(
                        sample([executables[label]], case, mode, a.passes, env)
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
        receipt.pop("active_arm")
        receipt["complete"] = True
    print("PASS checked bounded-memory comparisons", output, flush=True)


if __name__ == "__main__":
    main()
