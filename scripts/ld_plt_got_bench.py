#!/usr/bin/env python3
"""Cross-backend benchmark for ordered PLT/GOT name collection.

Each fixture has ``symbols`` distinct imported functions and ``references``
call relocations.  The x86-64, i386, and AArch64 executable cases are linked
as fixed-base dynamic executables against a generated provider DSO; RISC-V and
optional AArch64 shared-library cases use unresolved imports.  The script
checks the ELF machine, output type, PLT relocation count, and imported-name
set against both LCCC builds and LLD.  Before/after LCCC images must also be
byte-identical.

Example:
  python3 scripts/ld_plt_got_bench.py \
      --linker before=/tmp/lccc-ld-before \
      --linker after=target/fastbuild/lccc-ld \
      --arch aarch64 --case unique=10000:10000 \
      --case repeated=1:10000 --case small=1:1 --reps 31

Use ``--arch all`` to run x86-64, i386, AArch64 executables, and RISC-V
sequentially; ``--arch aarch64_shared`` targets AArch64 shared-library
emission.  Linkers are warmed once, CPU-pinned when taskset is available, and
run in alternating order.  The JSON report contains the raw per-round CPU/wall
samples, hashes, oracle identity, and paired bootstrap intervals.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import platform
import random
import re
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from typing import Any


ARCHES: dict[str, dict[str, Any]] = {
    "x86_64": {
        "triple": "x86_64-linux-gnu",
        "clang_args": [],
        "emulation": "elf_x86_64",
        "lld_emulation": "elf_x86_64",
        "machine": "Advanced Micro Devices X86-64",
        "elf_type": "EXEC",
        "jump_slot": "R_X86_64_JUMP_SLOT",
        "call": "call {name}",
        "type": "@function",
        "mode": "exec",
    },
    "i386": {
        "triple": "i386-linux-gnu",
        "clang_args": [],
        "emulation": "elf_i386",
        "lld_emulation": "elf_i386",
        "machine": "Intel 80386",
        "elf_type": "EXEC",
        "jump_slot": "R_386_JUMP_SLOT",
        "call": "call {name}",
        "type": "@function",
        "mode": "exec",
    },
    "aarch64": {
        "triple": "aarch64-linux-gnu",
        "clang_args": [],
        "emulation": "aarch64linux",
        "lld_emulation": "aarch64elf",
        "machine": "AArch64",
        "elf_type": "EXEC",
        "jump_slot": "R_AARCH64_JUMP_SLOT",
        "call": "bl {name}",
        "type": "%function",
        "mode": "exec",
    },
    "aarch64_shared": {
        "triple": "aarch64-linux-gnu",
        "clang_args": [],
        "emulation": "aarch64linux",
        "lld_emulation": "aarch64elf",
        "machine": "AArch64",
        "elf_type": "DYN",
        "jump_slot": "R_AARCH64_JUMP_SLOT",
        "call": "bl {name}",
        "type": "%function",
        "mode": "shared",
        "soname": "libpltgot-aarch64.so",
    },
    "riscv64": {
        "triple": "riscv64-linux-gnu",
        "clang_args": ["-march=rv64gc"],
        "emulation": "elf64lriscv",
        "lld_emulation": "elf64lriscv",
        "machine": "RISC-V",
        "elf_type": "DYN",
        "jump_slot": "R_RISCV_JUMP_SLOT",
        "call": "call {name}",
        "type": "@function",
        "mode": "shared",
        "soname": "libpltgot-riscv.so",
    },
}
ALL_ARCHES = ("x86_64", "i386", "aarch64", "riscv64")
DEFAULT_CASES = ("unique=10000:10000", "repeated=1:10000", "small=1:1")


def checked(cmd: list[str], cwd: pathlib.Path | None = None) -> str:
    result = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(cmd)}\n"
            f"{result.stderr[-3000:]}"
        )
    return result.stdout


def sha256(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def write_fixture(
    directory: pathlib.Path,
    arch: str,
    distinct_symbols: int,
    references: int,
    clang: str,
    lld: str,
) -> tuple[pathlib.Path, pathlib.Path | None, list[str]]:
    config = ARCHES[arch]
    names = [f"ext_{i:06d}" for i in range(distinct_symbols)]
    used_names = list(dict.fromkeys(names[i % distinct_symbols] for i in range(references)))

    refs = [
        ".text",
        ".globl entry",
        f".type entry, {config['type']}",
        "entry:",
    ]
    refs.extend(config["call"].format(name=names[i % distinct_symbols]) for i in range(references))
    refs.extend(("ret", ".size entry, .-entry"))
    refs_path = directory / "imports.s"
    refs_path.write_text("\n".join(refs) + "\n")

    refs_obj = directory / "imports.o"
    checked(
        [
            clang,
            f"--target={config['triple']}",
            *config["clang_args"],
            "-fPIC",
            "-c",
            str(refs_path),
            "-o",
            str(refs_obj),
        ]
    )

    provider: pathlib.Path | None = None
    if config["mode"] == "exec":
        defs = [".text"]
        for name in names:
            defs.extend(
                (
                    f".globl {name}",
                    f".type {name}, {config['type']}",
                    f"{name}:",
                    "ret",
                    f".size {name}, .-{name}",
                )
            )
        defs_path = directory / "provider.s"
        defs_path.write_text("\n".join(defs) + "\n")
        defs_obj = directory / "provider.o"
        checked(
            [
                clang,
                f"--target={config['triple']}",
                *config["clang_args"],
                "-fPIC",
                "-c",
                str(defs_path),
                "-o",
                str(defs_obj),
            ]
        )
        provider = directory / "libprovider.so"
        checked(
            [
                lld,
                "-m",
                config["lld_emulation"],
                "-shared",
                "-soname",
                "libpltgot-provider.so",
                "-o",
                str(provider),
                str(defs_obj),
            ]
        )
    return refs_obj, provider, used_names


def pin_prefix() -> tuple[list[str], int | None]:
    taskset = shutil.which("taskset")
    if not taskset:
        return [], None
    try:
        cpus = os.sched_getaffinity(0)
    except (AttributeError, OSError):
        cpus = set(range(os.cpu_count() or 1))
    if not cpus:
        return [], None
    cpu = min(cpus)
    return [taskset, "-c", str(cpu)], cpu


def child_cpu_seconds() -> float:
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def link_command(
    config: dict[str, Any],
    linker: str,
    output: pathlib.Path,
    object_file: pathlib.Path,
    provider: pathlib.Path | None,
    *,
    lccc: bool,
) -> list[str]:
    command = [linker, "-m", config["emulation"] if lccc else config["lld_emulation"]]
    if config["mode"] == "shared":
        command.extend(("-shared", "-soname", config["soname"]))
    else:
        command.extend(("-no-pie", "-e", "entry"))
    command.extend(("-o", str(output), str(object_file)))
    if provider is not None:
        command.append(str(provider))
    return command


def output_shape(
    path: pathlib.Path,
    arch: str,
    expected_names: list[str],
    readelf: str,
) -> dict[str, Any]:
    config = ARCHES[arch]
    header = checked([readelf, "-h", str(path)])
    machine_match = re.search(r"^\s*Machine:\s*(.+)$", header, re.MULTILINE)
    type_match = re.search(r"^\s*Type:\s*([^ (]+)", header, re.MULTILINE)
    if not machine_match or machine_match.group(1).strip() != config["machine"]:
        raise RuntimeError(f"{path}: unexpected ELF machine in readelf output")
    if not type_match or type_match.group(1) != config["elf_type"]:
        raise RuntimeError(f"{path}: expected ELF type {config['elf_type']}")

    relocations = checked([readelf, "-rW", str(path)])
    in_plt = False
    plt_names: list[str] = []
    for line in relocations.splitlines():
        if line.startswith("Relocation section '"):
            in_plt = line.startswith("Relocation section '.rel.plt'") or line.startswith(
                "Relocation section '.rela.plt'"
            )
            continue
        if in_plt and config["jump_slot"] in line:
            fields = line.split()
            try:
                type_index = fields.index(config["jump_slot"])
                # ELF32 REL rows have no trailing addend; ELF64 RELA rows do.
                plt_names.append(fields[type_index + 2])
            except (ValueError, IndexError) as exc:
                raise RuntimeError(f"{path}: malformed PLT relocation line: {line}") from exc
    if len(plt_names) != len(expected_names):
        raise RuntimeError(
            f"{path}: expected {len(expected_names)} {config['jump_slot']} relocations, "
            f"found {len(plt_names)}"
        )
    if len(set(plt_names)) != len(plt_names) or set(plt_names) != set(expected_names):
        raise RuntimeError(f"{path}: PLT relocation symbol set differs from fixture")
    return {
        "machine": machine_match.group(1).strip(),
        "type": type_match.group(1),
        "jump_slot_relocations": len(plt_names),
        "plt_names_sha256": hashlib.sha256("\n".join(plt_names).encode()).hexdigest(),
    }


def bootstrap_median(values: list[float], seed: int) -> tuple[float, float, float]:
    rng = random.Random(seed)
    count = len(values)
    samples = sorted(statistics.median(rng.choices(values, k=count)) for _ in range(10_000))
    return statistics.median(samples), samples[249], samples[9749]


def run_one(
    prefix: list[str],
    linker: str,
    config: dict[str, Any],
    name: str,
    directory: pathlib.Path,
    object_file: pathlib.Path,
    provider: pathlib.Path | None,
    *,
    lccc: bool,
) -> tuple[float, float, str, pathlib.Path]:
    safe_name = re.sub(r"[^A-Za-z0-9_.-]", "_", name)
    output = directory / f"out.{safe_name}"
    command = [
        *prefix,
        *link_command(config, linker, output, object_file, provider, lccc=lccc),
    ]
    cpu_before = child_cpu_seconds()
    wall_before = time.perf_counter()
    result = subprocess.run(command, capture_output=True, text=True)
    wall = time.perf_counter() - wall_before
    cpu = child_cpu_seconds() - cpu_before
    if result.returncode:
        raise RuntimeError(
            f"linker {name!r} failed ({result.returncode}): {' '.join(command)}\n"
            f"{result.stderr[-3000:]}"
        )
    return cpu * 1000, wall * 1000, sha256(output), output


def parse_case(spec: str) -> tuple[str, int, int]:
    name, sep, values = spec.partition("=")
    distinct, colon, references = values.partition(":")
    if not sep or not colon or not name:
        raise ValueError(f"case must be NAME=DISTINCT_SYMBOLS:REFERENCES, got {spec!r}")
    try:
        distinct_symbols, reference_count = int(distinct), int(references)
    except ValueError as exc:
        raise ValueError(f"non-integer count in --case {spec!r}") from exc
    if distinct_symbols < 1 or reference_count < 1:
        raise ValueError("--case counts must both be positive")
    if distinct_symbols > 1_000_000 or reference_count > 1_000_000:
        raise ValueError("--case counts are capped at 1,000,000")
    return name, distinct_symbols, reference_count


def binary_identity(path: str) -> dict[str, str]:
    resolved = pathlib.Path(path).resolve()
    return {"path": str(resolved), "sha256": sha256(resolved)}


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linker", action="append", required=True, metavar="NAME=PATH",
                        help="LCCC linker build to compare; repeat at least twice")
    parser.add_argument("--arch", choices=["all", *ARCHES], default="all")
    parser.add_argument("--case", action="append", metavar="NAME=DISTINCT:REFERENCES",
                        help="fixture; defaults to unique=10000:10000, repeated=1:10000, small=1:1")
    parser.add_argument("--reps", type=int, default=21, help="timed paired rounds per case")
    parser.add_argument("--clang", default=shutil.which("clang-23") or shutil.which("clang") or "clang")
    parser.add_argument("--lld", default=shutil.which("ld.lld") or "ld.lld")
    parser.add_argument("--readelf", default=shutil.which("readelf") or "readelf")
    parser.add_argument("--work-dir", type=pathlib.Path,
                        help="parent directory for temporary fixtures (removed on exit)")
    parser.add_argument("--json", type=pathlib.Path, help="write raw samples and identities as JSON")
    args = parser.parse_args(argv)
    if args.reps < 1:
        parser.error("--reps must be positive")

    linkers: list[tuple[str, str]] = []
    for spec in args.linker:
        name, sep, path = spec.partition("=")
        if not sep or not name or not path:
            parser.error(f"--linker expects NAME=PATH, got {spec!r}")
        if not os.path.isfile(path) or not os.access(path, os.X_OK):
            parser.error(f"linker {name!r} is not executable: {path}")
        if any(existing == name for existing, _ in linkers):
            parser.error(f"duplicate linker name: {name}")
        linkers.append((name, path))
    if len(linkers) < 2:
        parser.error("pass at least two --linker values for a before/after comparison")

    try:
        cases = [parse_case(spec) for spec in (args.case or DEFAULT_CASES)]
    except ValueError as exc:
        parser.error(str(exc))
    if len({name for name, _, _ in cases}) != len(cases):
        parser.error("case names must be unique")
    architectures = list(ALL_ARCHES) if args.arch == "all" else [args.arch]
    work_parent = args.work_dir.resolve() if args.work_dir else None
    if work_parent:
        work_parent.mkdir(parents=True, exist_ok=True)

    prefix, cpu = pin_prefix()
    if cpu is None:
        print("pinning: unavailable")
    else:
        print(f"pinning: CPU {cpu}")
    report: dict[str, Any] = {
        "schema": 1,
        "date_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "platform": platform.platform(),
        "cpu": cpu,
        "clang": {"path": shutil.which(args.clang) or args.clang,
                  "version": checked([args.clang, "--version"]).splitlines()[0]},
        "lld": {"path": shutil.which(args.lld) or args.lld,
                "version": checked([args.lld, "--version"]).splitlines()[0]},
        "readelf": {"path": shutil.which(args.readelf) or args.readelf,
                    "version": checked([args.readelf, "--version"]).splitlines()[0]},
        "linkers": {name: binary_identity(path) for name, path in linkers},
        "architectures": {},
    }

    try:
        with tempfile.TemporaryDirectory(prefix="ld-plt-got-", dir=work_parent) as tmp:
            root = pathlib.Path(tmp)
            for arch in architectures:
                config = ARCHES[arch]
                arch_result: dict[str, Any] = {"cases": {}}
                for case_name, distinct, references in cases:
                    directory = root / arch / case_name
                    directory.mkdir(parents=True)
                    obj, provider, expected_names = write_fixture(
                        directory, arch, distinct, references, args.clang, args.lld
                    )
                    oracle_output = directory / "out.lld"
                    oracle_command = link_command(
                        config, args.lld, oracle_output, obj, provider, lccc=False
                    )
                    checked(oracle_command)
                    oracle_shape = output_shape(oracle_output, arch, expected_names, args.readelf)
                    print(
                        f"{arch}/{case_name}: {references} references, "
                        f"{len(expected_names)} unique imports; oracle={oracle_shape['jump_slot_relocations']} PLT slots"
                    )

                    digests: dict[str, str] = {}
                    shapes: dict[str, dict[str, Any]] = {}
                    samples: dict[str, dict[str, list[float]]] = {
                        name: {"cpu_ms": [], "wall_ms": []} for name, _ in linkers
                    }
                    for name, path in linkers:
                        _, _, digest, output = run_one(
                            prefix, path, config, name, directory, obj, provider, lccc=True
                        )
                        digests[name] = digest
                        shapes[name] = output_shape(output, arch, expected_names, args.readelf)
                    if len(set(digests.values())) != 1:
                        raise RuntimeError(
                            f"{arch}/{case_name}: LCCC images differ: {digests}"
                        )
                    if len({shape["plt_names_sha256"] for shape in shapes.values()} | {
                        oracle_shape["plt_names_sha256"]
                    }) != 1:
                        raise RuntimeError(f"{arch}/{case_name}: PLT order differs from LLD")

                    paired: dict[str, dict[str, list[float]]] = {
                        name: {"cpu_improvement_pct": [], "wall_improvement_pct": []}
                        for name, _ in linkers[1:]
                    }
                    # Warm each linker before collecting paired samples.
                    for name, path in linkers:
                        run_one(prefix, path, config, name, directory, obj, provider, lccc=True)
                    for rep in range(args.reps):
                        order = linkers if rep % 2 == 0 else list(reversed(linkers))
                        round_values: dict[str, tuple[float, float]] = {}
                        for name, path in order:
                            cpu_ms, wall_ms, digest, _ = run_one(
                                prefix, path, config, name, directory, obj, provider, lccc=True
                            )
                            if digest != digests[name]:
                                raise RuntimeError(
                                    f"{arch}/{case_name}: linker {name!r} changed image bytes"
                                )
                            samples[name]["cpu_ms"].append(cpu_ms)
                            samples[name]["wall_ms"].append(wall_ms)
                            round_values[name] = (cpu_ms, wall_ms)
                        base = round_values[linkers[0][0]]
                        for name, _ in linkers[1:]:
                            current = round_values[name]
                            paired[name]["cpu_improvement_pct"].append(
                                (base[0] - current[0]) / base[0] * 100
                            )
                            paired[name]["wall_improvement_pct"].append(
                                (base[1] - current[1]) / base[1] * 100
                            )

                    summaries: dict[str, Any] = {}
                    for name, _ in linkers:
                        summaries[name] = {
                            metric: statistics.median(values)
                            for metric, values in samples[name].items()
                        }
                    intervals: dict[str, Any] = {}
                    for index, (name, _) in enumerate(linkers[1:]):
                        intervals[name] = {}
                        for metric, values in paired[name].items():
                            median, low, high = bootstrap_median(values, 20261211 + index)
                            intervals[name][metric] = {"median": median, "ci95": [low, high]}
                    case_result = {
                        "distinct_symbols": distinct,
                        "references": references,
                        "expected_imports": len(expected_names),
                        "oracle": {"sha256": sha256(oracle_output), **oracle_shape},
                        "lccc": {
                            name: {"sha256": digests[name], **shapes[name]}
                            for name, _ in linkers
                        },
                        "median_samples": summaries,
                        "paired_improvement": intervals,
                        "raw_samples": samples,
                    }
                    arch_result["cases"][case_name] = case_result
                    for name, _ in linkers[1:]:
                        cpu_gain = intervals[name]["cpu_improvement_pct"]
                        wall_gain = intervals[name]["wall_improvement_pct"]
                        print(
                            f"  {linkers[0][0]} -> {name}: CPU "
                            f"{summaries[linkers[0][0]]['cpu_ms']:.3f} -> "
                            f"{summaries[name]['cpu_ms']:.3f} ms, paired "
                            f"{cpu_gain['median']:.2f}% (95% CI "
                            f"{cpu_gain['ci95'][0]:.2f}..{cpu_gain['ci95'][1]:.2f}%); wall "
                            f"{summaries[linkers[0][0]]['wall_ms']:.3f} -> "
                            f"{summaries[name]['wall_ms']:.3f} ms, paired "
                            f"{wall_gain['median']:.2f}% (95% CI "
                            f"{wall_gain['ci95'][0]:.2f}..{wall_gain['ci95'][1]:.2f}%); "
                            f"identical SHA-256 {digests[name]}"
                        )
                report["architectures"][arch] = arch_result
    except (OSError, RuntimeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
        print(f"wrote measurement report: {args.json}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
