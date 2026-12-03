#!/usr/bin/env python3
"""Count observations: independent native oracle, ablation and IR mechanisms."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from check_llvm_missed_zero_choice import body, run

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "tests/regression/count_observations.c"


def ir_functions(text):
    parts = re.split(r"^=== IR (\w+) ===$", text, flags=re.M)
    return dict(zip(parts[1::2], parts[2::2]))


# `(x ^ (x - 1)) >_u / <=_u (x - 1)`: what `lower_surviving_popcount_predicates`
# leaves of a `Popcount(x) == 1` / `!= 1` predicate on a target without a scalar
# GP POPCNT.  The count is gone by design there; `-mpopcnt` keeps it.
EXACT_ONE_BIT_TEST = re.compile(
    r"BinOp \{ dest: Value\((\d+)\), op: Sub, lhs: Value\(Value\((\d+)\)\), rhs: Const\(I64\(1\)\), ty: [IU](?:32|64) \}\s*"
    r"BinOp \{ dest: Value\((\d+)\), op: Xor, lhs: Value\(Value\(\2\)\), rhs: Value\(Value\(\1\)\), ty: [IU](?:32|64) \}\s*"
    r"Cmp \{ dest: Value\(\d+\), op: U(?:gt|le), lhs: Value\(Value\(\3\)\), rhs: Value\(Value\(\1\)\), ty: [IU](?:32|64) \}"
)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--compiler", default=os.environ.get("CCC", str(ROOT / "target/fastbuild/lccc")))
    ap.add_argument("--gcc", default=os.environ.get("GCC", "gcc-16"))
    ap.add_argument("--clang", help="exact Clang 23.1.6 oracle")
    ap.add_argument("--icx", help="authenticated Intel ICX 2026.2 oracle")
    ap.add_argument("--baseline")
    ap.add_argument("--report", type=Path)
    args = ap.parse_args()
    versions = {}
    for compiler, version in [(args.gcc, r"\b16\.2(?:\.0)?\b")] + ([(args.clang, r"\b23\.1\.6\b")] if args.clang else []) + ([(args.icx, r"\b2026\.2(?:\.\d+)?\b")] if args.icx else []):
        versions[compiler] = run([compiler, "--version"]).decode().splitlines()[0]
        if not re.search(version, versions[compiler]):
            raise ValueError(f"unexpected oracle version: {versions[compiler]}")
    env = os.environ | {"CCC_VERIFY_IR": "abort", "CCC_VERIFY_REGALLOC": "1", "CCC_VALIDATE_SSA": "1"}
    env.pop("CCC_DISABLE_PASSES", None)
    off = env | {"CCC_DISABLE_PASSES": "bit_idioms"}
    report = {"oracle_versions": versions, "instruction_counts": {}, "modes": []}
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp)
        expected = None
        oracle_asm = {}
        for compiler in versions:
            run([compiler, "-O2", "-Wall", "-Wextra", "-Werror", str(SOURCE), "-o", str(p / "oracle")])
            got = run([str(p / "oracle")])
            if expected is not None and got != expected:
                raise ValueError("vendor disagreement")
            expected = got
            run([compiler, "-O2", "-Wall", "-Wextra", "-Werror", "-S", str(SOURCE), "-o", str(p / "oracle.s")])
            oracle_asm[compiler] = re.sub(r"#[^\n]*", "", (p / "oracle.s").read_text())
        report["checksum_and_volatile_reads"] = expected.decode().strip()
        modes = [[o] for o in ("-O0", "-O1", "-O2", "-O3", "-Os")] + [["-O2", "-g"], ["-O2", "-mpopcnt"]]
        for flags, settings in [(f, env) for f in modes] + [(["-O2"], off)]:
            run([args.compiler, *flags, "-Wall", "-Wextra", "-Werror", str(SOURCE), "-o", str(p / "native")], env=settings)
            if run([str(p / "native")]) != expected:
                raise ValueError(f"native mismatch: {flags}, disabled={settings is off}")
            report["modes"].append({"flags": flags, "disabled": settings is off})
        asm = {}
        ir = {}
        for label, compiler, settings in [("on", args.compiler, env), ("off", args.compiler, off)] + ([("before", args.baseline, env)] if args.baseline else []):
            result = subprocess.run([compiler, "-O2", "-S", str(SOURCE), "-o", str(p / f"{label}.s")], env=settings | {"LCCC_DUMP_IR": "1"}, capture_output=True, timeout=60)
            if result.returncode or re.search(rb"\bwarning:", result.stderr, re.I):
                raise RuntimeError(result.stderr.decode())
            asm[label] = (p / f"{label}.s").read_text()
            ir[label] = ir_functions(result.stderr.decode())
        # The same predicates with a scalar GP POPCNT: the count stays a count.
        result = subprocess.run([args.compiler, "-O2", "-mpopcnt", "-S", str(SOURCE), "-o", str(p / "popcnt.s")],
                                env=env | {"LCCC_DUMP_IR": "1"}, capture_output=True, timeout=60)
        if result.returncode or re.search(rb"\bwarning:", result.stderr, re.I):
            raise RuntimeError(result.stderr.decode())
        ir_popcnt = ir_functions(result.stderr.decode())
        for width in (32, 64):
            for stem in ("div", "rem", "nonzero"):
                name = f"co_{stem}{width}"
                if "op: Popcount" not in ir_popcnt[name]:
                    raise ValueError(f"count predicate lost with -mpopcnt: {name}")
        for width in (32, 64):
            for stem in ("cap", "inverse", "swapped", "leading", "trailing"):
                name = f"co_{stem}{width}"
                current = body(asm["on"], name)
                if current != ["movl $1, %eax", "ret"]:
                    raise ValueError(f"constant count observation survived: {name}: {current}")
                report["instruction_counts"][name] = {label: len(body(text, name)) for label, text in asm.items()}
                for label in asm.keys() - {"on"}:
                    if len(body(asm[label], name)) <= len(current):
                        raise ValueError(f"missing ablation/baseline mechanism: {name}: {label}")
            for stem in ("div", "rem", "nonzero"):
                name = f"co_{stem}{width}"
                current_ir = ir["on"][name]
                # The default x86-64 target has no scalar GP POPCNT, so
                # `lower_surviving_popcount_predicates` rewrites the `== 1` /
                # `!= 1` predicate to the canonical bit test; `-mpopcnt` keeps
                # the count and is asserted below.
                if "op: Popcount" not in current_ir and not EXACT_ONE_BIT_TEST.search(current_ir):
                    raise ValueError(f"count predicate lost: {name}")
                if stem == "nonzero":
                    zero_cmp = r"Cmp .*rhs: Const\([IU](?:32|64)\(0\)\)"
                    if re.search(zero_cmp, current_ir):
                        raise ValueError(f"redundant source-zero comparison: {name}")
                    if not all(re.search(zero_cmp, ir[label][name]) for label in ir.keys() - {"on"}):
                        raise ValueError(f"missing source-zero ablation: {name}")
                else:
                    if current_ir.count("term: CondBranch") != 1:
                        raise ValueError(f"redundant zero-divisor branch: {name}")
                    if not all(ir[label][name].count("term: CondBranch") == 2 for label in ir.keys() - {"on"}):
                        raise ValueError(f"missing zero-divisor ablation: {name}")
            for stem in ("zero", "full", "total_leading", "total_trailing"):
                name = f"co_{stem}{width}"
                if re.search(r"op: (?:Popcount|Clz|Ctz)\b", ir["on"][name]):
                    raise ValueError(f"exact count observation survived: {name}")
            for stem in ("near_cap", "near_signed", "near_other", "near_leading", "near_nonzero"):
                name = f"co_{stem}{width}"
                if body(asm["on"], name) == ["movl $1, %eax", "ret"]:
                    raise ValueError(f"refusal control became constant: {name}")
            name = f"co_shared{width}"
            if "op: Popcount" not in ir["on"][name]:
                raise ValueError(f"shared count producer lost: {name}")
        names = re.findall(r"^co_\w+(?=:)" , asm["on"], re.M)
        for name in names:
            report["instruction_counts"][name] = {label: len(body(text, name)) for label, text in asm.items()}
        for name in names:
            report["instruction_counts"][name].update({cc: len(body(text, name)) for cc, text in oracle_asm.items()})
        report["native_forms"] = len(names)
        report["timing_claim"] = False
        # Native volatile counters and the independent custom-zero sentinel
        # oracle also guard effects and the explicitly deferred split-scan case.
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    print("PASS count observations: " + report["checksum_and_volatile_reads"])
    if os.environ.get("GITHUB_ACTIONS") == "true":
        summary = {"oracles": versions, "native_forms": report["native_forms"],
                   "runtime_modes": len(report["modes"]), "checksum": report["checksum_and_volatile_reads"],
                   "representative_counts": {name: report["instruction_counts"][name]
                                             for name in ("co_cap64", "co_inverse64", "co_div64", "co_nonzero64")},
                   "timing_claim": False}
        message = json.dumps(summary, separators=(",", ":")).replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
        print(f"::notice title=Count observation evidence::{message}")


if __name__ == "__main__":
    main()
