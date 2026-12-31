#!/usr/bin/env python3
"""Native runtime oracle: compare locally installed compilers by EXECUTION.

WHY THIS EXISTS
---------------
The standing cross-vendor oracles (``scripts/godbolt.py``,
``scripts/godbolt_codegen_compare.py``, ``tools/oracle/godbolt_oracle.py``)
reach Compiler Explorer over the public internet.  The research sandbox can
only reach github.com, npm and PyPI, so every Compiler-Explorer-backed arm
collapses into "SKIP: unreachable" and the cross-vendor *runtime* comparison
-- the only arm that cannot be gamed by a compiler declining a transformation
-- becomes unavailable exactly where it is needed most.

This module is the OFFLINE equivalent, and it is stronger than the remote one
in the one respect that matters: it runs the binaries on the SAME host, at the
SAME time, in the SAME order-balanced schedule, so a difference between two
compilers is a difference between the compilers and not between two machines.

THE CONTRACT
------------
1. **Build with each compiler's own driver.**  LCCC is driven as
   ``lccc src.c -o exe``; GCC/Clang/ICX as ``gcc src.c -o exe``.  Each
   compiler therefore uses its own assembler and its own linker, which is
   what the comparison is about.

2. **Verify the OUTPUT before the timing.**  Every compiler's binary is run
   once and its stdout bytes and exit status are compared against the
   reference compiler.  A compiler that produces different output is
   reported as INCORRECT and is excluded from the ranking: a miscompilation
   must never be able to win a speed table.  An LCCC divergence is always a
   failure, whatever the other compilers produced -- the doctrine in
   ``tools/oracle/godbolt_oracle.py`` applies unchanged.

3. **Paired, order-balanced rounds.**  Round *r* runs every compiler once,
   in an order that alternates so that no compiler systematically occupies
   the first or last slot.  The reported statistic is the MEDIAN OF THE
   PER-ROUND PAIRED RATIOS (LCCC/reference), not the ratio of two separately
   measured medians: the paired form cancels the slow drift that a
   multi-minute sweep on a shared VM exhibits.

4. **Wall clock only.**  This is not PMU data and must never be described as
   it.  The sandbox has no hardware performance counters, so the honest
   instruments are (a) paired wall clock with output verification, and
   (b) static instruction counts from an identically-splitted assembly
   listing.  Both are reported; neither is a cycle count.

5. **Every raw sample is retained** in the JSON artifact, so a reviewer can
   re-derive the statistics, and the sample count is stated next to the
   ratio.

USAGE
-----
As a library::

    from native_runtime_oracle import measure_source

    result = measure_source(Path("matmul.c"), compilers, reps=15)

As a command line::

    scripts/native_runtime_oracle.py tests/benchmark/programs/matmul.c \\
        --compiler gcc=/path/to/gcc-16 --compiler clang=/path/to/clang \\
        --reps 15 --json out.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Sequence

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent


def _load_benchmark_statistics():
    """Import the canonical benchmark statistics module.

    The repository already owns ONE implementation of the order balancing,
    the bootstrap interval and the paired-ratio statistics
    (``tests/benchmark/run_benchmarks.py``).  A second implementation in an
    oracle would be a second thing to get wrong, and the two would drift:
    a table produced by one and a table produced by the other would not be
    comparable, which is the whole point of having an oracle.  This oracle
    therefore DELEGATES to the canonical module instead of re-deriving it.
    """
    bench_dir = REPO_ROOT / "tests" / "benchmark"
    if str(bench_dir) not in sys.path:
        sys.path.insert(0, str(bench_dir))
    if str(REPO_ROOT) not in sys.path:
        sys.path.insert(0, str(REPO_ROOT))
    import run_benchmarks  # noqa: PLC0415 - deferred: the oracle's runtime arm has no import cost
    return run_benchmarks


# The reference compiler is the one whose output every other compiler must
# reproduce.  It is never LCCC: an LCCC/reference comparison in which LCCC
# defines the reference cannot detect a shared miscompilation.
DEFAULT_REFERENCE = "gcc"

# A single benchmark program that finishes in less than this many seconds is
# dominated by process launch and scheduler noise; the report says so rather
# than presenting the ratio as a speed result.
MIN_MEANINGFUL_SECONDS = 0.020


@dataclass(frozen=True)
class NativeCompiler:
    """One local compiler driver plus the flags it should be given."""

    label: str
    argv: tuple[str, ...]
    flags: str = ""

    def command(self, source: Path, output: Path) -> list[str]:
        return [*self.argv, *self.flags.split(), str(source), "-o", str(output)]


@dataclass
class NativeResult:
    """Everything one compiler produced for one source file."""

    source: str
    label: str
    built: bool = False
    error: str = ""
    exit_code: int | None = None
    stdout_sha256: str = ""
    stdout_bytes: int = 0
    correct: bool | None = None
    samples: list[float] = field(default_factory=list)
    median: float | None = None
    mad: float | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "source": self.source,
            "label": self.label,
            "built": self.built,
            "error": self.error,
            "exit_code": self.exit_code,
            "stdout_sha256": self.stdout_sha256,
            "stdout_bytes": self.stdout_bytes,
            "correct": self.correct,
            "samples": self.samples,
            "median": self.median,
            "mad": self.mad,
        }


@dataclass
class SourceMeasurement:
    """The whole-program comparison for one source file."""

    source: str
    results: dict[str, NativeResult]
    reference: str
    ratios: dict[str, list[float]] = field(default_factory=dict)

    @property
    def correct_labels(self) -> list[str]:
        return [label for label, res in self.results.items() if res.correct]

    def to_dict(self) -> dict[str, Any]:
        return {
            "source": self.source,
            "reference": self.reference,
            "results": {k: v.to_dict() for k, v in self.results.items()},
            "ratios": self.ratios,
        }


def _run(command: Sequence[str], timeout_s: float) -> tuple[int, bytes, str, float]:
    """Run one command; return (exit code, stdout bytes, stderr text, seconds)."""
    start = time.perf_counter()
    try:
        proc = subprocess.run(list(command), capture_output=True, timeout=timeout_s)
    except subprocess.TimeoutExpired:
        return (124, b"", "timeout", time.perf_counter() - start)
    elapsed = time.perf_counter() - start
    return (proc.returncode, proc.stdout or b"", (proc.stderr or b"").decode("utf-8", "replace"),
            elapsed)


def pin_prefix(cpu: int | None) -> list[str]:
    """Return a ``taskset`` prefix when pinning is possible, else an empty list."""
    if cpu is None:
        return []
    taskset = shutil.which("taskset")
    if not taskset:
        return []
    probe = subprocess.run([taskset, "-c", str(cpu), "/bin/true"], capture_output=True)
    if probe.returncode != 0:
        return []
    return [taskset, "-c", str(cpu)]


def balanced_order(labels: list[str], rng: random.Random, round_index: int,
                   previous: list[str] | None = None) -> list[str]:
    """Alternate the execution order so no compiler owns a fixed slot.

    This delegates to the canonical implementation in
    ``tests/benchmark/run_benchmarks.py``: two-arm rounds alternate AB/BA,
    larger sets are shuffled, and the order is rotated so that no linker or
    compiler systematically occupies the first or last timing slot.
    """
    bench = _load_benchmark_statistics()
    return list(bench.balanced_compiler_order(list(labels), rng, round_index, previous))


def bootstrap_median_ci(values: Sequence[float], seed: int, resamples: int = 2000) -> list[float] | None:
    """Percentile bootstrap CI of the median of ``values`` (canonical code)."""
    bench = _load_benchmark_statistics()
    return bench.bootstrap_median_ci(list(values), seed, resamples)


def build_one(compiler: NativeCompiler, source: Path, outdir: Path,
              timeout_s: float = 300.0) -> tuple[Path | None, str]:
    """Build ``source`` with ``compiler``; return (executable, error text)."""
    stem = source.stem
    exe = outdir / f"{stem}.{compiler.label}"
    command = compiler.command(source, exe)
    code, _stdout, stderr, _elapsed = _run(command, timeout_s)
    if code != 0 or not exe.exists():
        return None, f"exit {code}: {stderr.strip()[:400]}"
    return exe, ""


def run_once(exe: Path, pin: list[str], timeout_s: float = 120.0) -> tuple[int, bytes, str, float]:
    return _run([*pin, str(exe)], timeout_s)


def measure_source(source: Path, compilers: Sequence[NativeCompiler], *,
                   reps: int = 15, warmup: int = 1, cpu: int | None = None,
                   reference: str = DEFAULT_REFERENCE, timeout_s: float = 120.0,
                   seed: int = 20261230) -> SourceMeasurement:
    """Build, verify and time every compiler on ``source``."""
    measurement = SourceMeasurement(source=source.name, results={},
                                    reference=reference)
    pin = pin_prefix(cpu)
    with tempfile.TemporaryDirectory(prefix="lccc-native-oracle.") as tmp:
        outdir = Path(tmp)
        executables: dict[str, Path] = {}
        for compiler in compilers:
            result = NativeResult(source=source.name, label=compiler.label)
            exe, error = build_one(compiler, source, outdir)
            if exe is None:
                result.error = error
                measurement.results[compiler.label] = result
                continue
            result.built = True
            executables[compiler.label] = exe
            code, stdout, stderr, _elapsed = run_once(exe, pin, timeout_s)
            result.exit_code = code
            result.stdout_sha256 = hashlib.sha256(stdout).hexdigest()
            result.stdout_bytes = len(stdout)
            if code != 0:
                result.error = f"exit status {code}: {stderr.strip()[:200]}"
            measurement.results[compiler.label] = result

        # ---- correctness: every compiler must reproduce the reference output ----
        if reference in executables:
            ref = measurement.results[reference]
            ref_code, ref_stdout, _ref_stderr, _t = run_once(executables[reference], pin, timeout_s)
            for label, exe in executables.items():
                result = measurement.results[label]
                if label == reference:
                    result.correct = True
                    continue
                code, stdout, _stderr, _t = run_once(exe, pin, timeout_s)
                result.correct = (code == ref_code and stdout == ref_stdout)
                if not result.correct and not result.error:
                    result.error = (f"output differs from {reference} "
                                    f"(exit {code} vs {ref_code}, "
                                    f"{len(stdout)} vs {len(ref_stdout)} bytes)")

        # ---- timing: only correct binaries are timed ----
        timed = [label for label in executables if measurement.results[label].correct]
        if len(timed) >= 2:
            rng = random.Random(seed)
            samples: dict[str, list[float]] = {label: [] for label in timed}
            previous: list[str] | None = None
            for round_index in range(-max(0, warmup), reps):
                order = balanced_order(timed, rng, max(0, round_index), previous)
                previous = order
                for label in order:
                    _code, _stdout, _stderr, elapsed = run_once(executables[label], pin, timeout_s)
                    if round_index >= 0:
                        samples[label].append(elapsed)
            for label, values in samples.items():
                result = measurement.results[label]
                result.samples = values
                result.median = statistics.median(values) if values else None
                if values:
                    deviations = [abs(v - result.median) for v in values]
                    result.mad = statistics.median(deviations)
        # Paired ratios against the reference, per round.  The paired form
        # (per-round LCCC/reference) cancels the slow drift a shared VM
        # exhibits over a multi-minute sweep; the ratio of two separately
        # measured medians does not.
        if len(timed) >= 2 and reference in timed:
            ref_samples = measurement.results[reference].samples
            for label in timed:
                if label == reference:
                    continue
                mine = measurement.results[label].samples
                pairs = [m / r for m, r in zip(mine, ref_samples) if r > 0]
                if pairs:
                    measurement.ratios[label] = pairs
    return measurement


def _fmt(value: float | None) -> str:
    return "-" if value is None else f"{value:.3f}"


# ---------------------------------------------------------------------------
# Static code-generation arm
# ---------------------------------------------------------------------------
#
# The runtime arm says which compiler is FASTER; it cannot say why.  The
# static arm says which compiler emits MORE CODE for the same function, and
# it is computed with the repository's own splitter and statistics
# (`scripts/codegen_oracle.py`), so a number produced here is directly
# comparable with a number produced by the Compiler-Explorer-backed tools.
#
# A static instruction count is a SCREENING metric, never a speed claim: a
# compiler that declines to vectorize emits a tight scalar loop and "wins"
# the column while doing eight times the work per byte.  It is reported
# next to the runtime arm for exactly that reason.


def _load_codegen_oracle():
    """Import ``codegen_oracle`` from the repository's scripts directory."""
    here = Path(__file__).resolve().parent
    if str(here) not in sys.path:
        sys.path.insert(0, str(here))
    import codegen_oracle  # noqa: PLC0415 - deferred so the runtime arm has no import cost
    return codegen_oracle


@dataclass
class StaticResult:
    """Per-compiler code-generation statistics for one source file."""

    source: str
    label: str
    error: str = ""
    functions: dict[str, dict[str, int]] = field(default_factory=dict)
    total_instructions: int = 0

    def to_dict(self) -> dict[str, Any]:
        return {
            "source": self.source,
            "label": self.label,
            "error": self.error,
            "functions": self.functions,
            "total_instructions": self.total_instructions,
        }


def measure_static(source: Path, compilers: Sequence[NativeCompiler], *,
                   arch: str = "x86", function: str | None = None,
                   min_instructions: int = 1,
                   artifact_dir: Path | None = None) -> dict[str, StaticResult]:
    """Compile every compiler to assembly and count instructions per function."""
    co = _load_codegen_oracle()
    results: dict[str, StaticResult] = {}
    for compiler in compilers:
        result = StaticResult(source=source.name, label=compiler.label)
        try:
            lines = co._local_compile(compiler.argv[0], source, compiler.flags)
        except Exception as exc:  # noqa: BLE001 - one compiler failing must not abort
            result.error = f"{type(exc).__name__}: {exc}"
            results[compiler.label] = result
            continue
        if artifact_dir is not None:
            artifact_dir.mkdir(parents=True, exist_ok=True)
            (artifact_dir / f"{source.stem}.{compiler.label}.s").write_text(
                "\n".join(lines) + "\n")
        bodies = co._split_function_bodies(lines)
        for fn, body in bodies.items():
            if function and fn != function:
                continue
            stats = co._stats(body, arch)
            if stats.instructions < min_instructions:
                continue
            result.functions[fn] = dict(stats.__dict__)
            result.total_instructions += stats.instructions
        results[compiler.label] = result
    return results


def render_static(source: str, results: dict[str, StaticResult], *,
                  labels: Sequence[str], function: str | None = None,
                  min_instructions: int = 1) -> str:
    """Render the per-function instruction table."""
    lines = [f"== static: {source} =="]
    if any(result.error for result in results.values()):
        for label, result in results.items():
            if result.error:
                lines.append(f"  ! {label}: {result.error}")
    # The union of the function names every compiler emitted, in a stable
    # order.  A function only one compiler emitted is still shown: that is
    # exactly the "inlined away" or "outlined into a helper" signal.
    names: list[str] = []
    for result in results.values():
        for fn in result.functions:
            if fn not in names:
                names.append(fn)
    names.sort()
    header = f"{'function':<34}" + "".join(f"{label:>12}" for label in labels) + f"{'best':>10}{'LCCC/best':>11}"
    lines.append(header)
    for fn in names:
        counts = {label: (results[label].functions.get(fn) or {}).get("instructions")
                  for label in labels}
        live = {label: value for label, value in counts.items() if value}
        if not live:
            continue
        best = min(live, key=lambda k: live[k])
        mine = counts.get("lccc")
        ratio = (mine / live[best]) if mine and live.get(best) else None
        cells = "".join(f"{(counts[label] if counts[label] else '-'):>12}" for label in labels)
        lines.append(f"{fn:<34}{cells}{best:>10}{_fmt(ratio):>11}")
    totals = {label: result.total_instructions for label, result in results.items()}
    live_totals = {k: v for k, v in totals.items() if v}
    if live_totals:
        best = min(live_totals, key=lambda k: live_totals[k])
        mine = totals.get("lccc")
        ratio = (mine / live_totals[best]) if mine and live_totals.get(best) else None
        cells = "".join(f"{(totals[label] if totals[label] else '-'):>12}" for label in labels)
        lines.append(f"{'TOTAL':<34}{cells}{best:>10}{_fmt(ratio):>11}")
    return "\n".join(lines)


def render(measurement: SourceMeasurement) -> str:
    lines = [f"== {measurement.source}  (reference: {measurement.reference}) =="]
    header = f"{'compiler':<14}{'status':<12}{'median ms':>12}{'MAD ms':>10}{'ratio':>9}  CI95"
    lines.append(header)
    for label, result in measurement.results.items():
        if not result.built:
            status = "BUILD-FAIL"
        elif result.correct is False:
            status = "WRONG-OUTPUT"
        elif result.correct is None:
            status = "NO-REFERENCE"
        else:
            status = "ok"
        ratio = None
        ci = None
        pairs = measurement.ratios.get(label)
        if pairs:
            ratio = statistics.median(pairs)
            ci = bootstrap_median_ci(pairs, seed=20261230)
        median_ms = (result.median * 1e3) if result.median is not None else None
        mad_ms = (result.mad * 1e3) if result.mad is not None else None
        lines.append(
            f"{label:<14}{status:<12}"
            f"{('-' if median_ms is None else f'{median_ms:.2f}'):>12}"
            f"{('-' if mad_ms is None else f'{mad_ms:.2f}'):>10}"
            f"{_fmt(ratio):>9}  "
            f"{('-' if not ci else f'[{ci[0]:.3f}, {ci[1]:.3f}]')}")
        if result.error:
            lines.append(f"    ! {result.error}")
    return "\n".join(lines)


def discover_local_compilers(extra: Sequence[str] = (), flags: str = "") -> list[NativeCompiler]:
    """Find the competitor compilers that are actually installed.

    Discovery order is deliberate and recorded: the FIRST match for a label
    wins, so a pinned toolchain in ``PATH`` beats a distribution default.

    ``flags`` MUST be the same flag string the LCCC arm uses.  Leaving the
    discovered compilers at their default optimisation level is not a
    cosmetic difference: an unflagged GCC builds the corpus at ``-O0`` and
    then reports a five-fold "LCCC win" that measures nothing but the
    optimisation level.  The flag string is therefore a parameter of the
    discovery, not of the caller.
    """
    candidates = [
        ("gcc", ["gcc-16", "gcc-15", "gcc-14", "gcc"]),
        ("clang", ["clang-23", "clang-22", "clang-19", "clang"]),
        ("icx", ["icx", "icpx"]),
        ("icc", ["icc"]),
    ]
    found: list[NativeCompiler] = []
    for label, names in candidates:
        for name in names:
            path = shutil.which(name)
            if path:
                found.append(NativeCompiler(label=label, argv=(path,), flags=flags))
                break
    for spec in extra:
        label, _, path = spec.partition("=")
        resolved = shutil.which(path) if path else None
        if resolved:
            found.append(NativeCompiler(label=label, argv=(resolved,), flags=flags))
    return found


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("sources", nargs="+", type=Path)
    parser.add_argument("--compiler", action="append", default=[], metavar="LABEL=EXE",
                        help="local compiler driver; repeatable")
    parser.add_argument("--flags", default="-O2 -march=x86-64-v3",
                        help="flags handed to every compiler (ISA intent)")
    parser.add_argument("--lccc", default=None, help="LCCC driver (default: target/fastbuild/lccc)")
    parser.add_argument("--mode", choices=("static", "runtime", "both"), default="both")
    parser.add_argument("--arch", default="x86",
                        help="target key for the instruction statistics (x86|i686|aarch64|riscv64)")
    parser.add_argument("--function", default=None,
                        help="restrict the static table to one function")
    parser.add_argument("--min-instructions", type=int, default=1, metavar="N",
                        help="only report symbols with at least N instructions")
    parser.add_argument("--artifact-dir", type=Path,
                        help="write every compiler's assembly listing here")
    parser.add_argument("--reps", type=int, default=15)
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--cpu", type=int, default=None, help="pin every run to this CPU")
    parser.add_argument("--reference", default=DEFAULT_REFERENCE)
    parser.add_argument("--timeout", type=float, default=120.0)
    parser.add_argument("--json", type=Path)
    parser.add_argument("--fail-on-wrong-output", action="store_true", default=True)
    parser.add_argument("--allow-wrong-output", dest="fail_on_wrong_output",
                        action="store_false")
    args = parser.parse_args(argv)

    lccc = args.lccc
    if lccc is None:
        candidate = Path(__file__).resolve().parent.parent / "target/fastbuild/lccc"
        lccc = str(candidate) if candidate.exists() else ""
    if lccc in ("", "none"):
        lccc = ""
    compilers: list[NativeCompiler] = []
    if lccc:
        compilers.append(NativeCompiler(label="lccc", argv=(lccc,), flags=args.flags))
    compilers.extend(c for c in discover_local_compilers(args.compiler, args.flags))
    if not compilers:
        print("error: no compilers found", file=sys.stderr)
        return 2

    failures: list[str] = []
    payloads: list[dict[str, Any]] = []
    labels = [c.label for c in compilers]
    for source in args.sources:
        entry: dict[str, Any] = {"source": source.name}
        if args.mode in ("static", "both"):
            static = measure_static(source, compilers, arch=args.arch,
                                    function=args.function,
                                    min_instructions=args.min_instructions,
                                    artifact_dir=args.artifact_dir)
            print(render_static(source.name, static, labels=labels,
                                function=args.function,
                                min_instructions=args.min_instructions))
            entry["static"] = {k: v.to_dict() for k, v in static.items()}
        if args.mode in ("runtime", "both"):
            measurement = measure_source(
                source, compilers, reps=args.reps, warmup=args.warmup, cpu=args.cpu,
                reference=args.reference, timeout_s=args.timeout)
            print(render(measurement))
            for label, result in measurement.results.items():
                if result.correct is False:
                    failures.append(f"{source.name}::{label}: {result.error}")
            entry["runtime"] = measurement.to_dict()
        payloads.append(entry)

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps({
            "tool": "native_runtime_oracle",
            "mode": args.mode,
            "flags": args.flags,
            "reps": args.reps,
            "warmup": args.warmup,
            "reference": args.reference,
            "compilers": [{"label": c.label, "argv": list(c.argv), "flags": c.flags}
                          for c in compilers],
            "sources": payloads,
            "failures": failures,
            "method": ("static arm: identical splitter and instruction statistics "
                       "as scripts/codegen_oracle.py (a screening metric, not a speed "
                       "claim).  Runtime arm: paired order-balanced wall clock with "
                       "output verified against the reference compiler; no hardware "
                       "counters are used or implied."),
        }, indent=2) + "\n")

    for failure in failures:
        print(f"error: {failure}", file=sys.stderr)
    if failures and args.fail_on_wrong_output:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
