#!/usr/bin/env python3
"""Focused lccc-ld benchmark for versioned-undefined-symbol matching.

The generated input has N distinct `name@VERS_1` imports and N matching
versioned exports in a shared object. `lccc-ld` must resolve every import.
This isolates the linker path where matching every DSO dynsym against every
versioned reference was O(N^2).

Example (compare two builds of the same linker):
  python3 scripts/ld_versioned_refs_bench.py \
      --linker before=/tmp/lccc-ld-before \
      --linker after=target/fastbuild/lccc-ld \
      --symbols 6000 --reps 7

The script builds the fixture with `as` and `ld.bfd`, warms every linker once,
pins to an available CPU when `taskset` exists, alternates linker order, and
reports child CPU time and wall time. All linkers must produce byte-identical
images; a faster but semantically different link is a failed measurement.
The output is a non-runnable PIE (`--no-dynamic-linker`); runtime and exact
version rejection are covered by `tests/linker/run_linker_tests.py`.
"""
from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import re
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time


def checked(cmd: list[str], cwd: pathlib.Path) -> None:
    result = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(cmd)}\n"
            f"{result.stderr[-2000:]}"
        )


def write_fixture(
    directory: pathlib.Path, count: int, assembler: str, bfd: str
) -> tuple[pathlib.Path, pathlib.Path]:
    """Create N versioned imports and matching exports, without a C frontend."""
    refs = [".text", ".globl _start", ".type _start,@function", "_start:"]
    for i in range(count):
        refs.append(f"    call vref_{i:06d}@PLT")
    refs.extend(("    mov $60,%eax", "    xor %edi,%edi", "    syscall",
                 ".size _start,.-_start"))
    for i in range(count):
        refs.extend((f".globl vref_{i:06d}",
                     f".symver vref_{i:06d},vfunc_{i:06d}@VERS_1"))
    refs.append('.section .note.GNU-stack,"",@progbits')
    (directory / "refs.s").write_text("\n".join(refs) + "\n")

    defs = [".text"]
    for i in range(count):
        name = f"vimpl_{i:06d}"
        defs.extend((f".globl {name}", f".type {name},@function", f"{name}:",
                     "    ret", f".size {name},.-{name}",
                     f".symver {name},vfunc_{i:06d}@@VERS_1"))
    defs.append('.section .note.GNU-stack,"",@progbits')
    (directory / "defs.s").write_text("\n".join(defs) + "\n")
    (directory / "versions.map").write_text(
        "VERS_1 { global: vfunc_*; local: *; };\n"
    )

    refs_obj = directory / "refs.o"
    defs_obj = directory / "defs.o"
    library = directory / "libvref.so"
    checked([assembler, "refs.s", "-o", str(refs_obj)], directory)
    checked([assembler, "defs.s", "-o", str(defs_obj)], directory)
    checked([bfd, "-shared", "--version-script=versions.map", "-soname", "libvref.so",
             "-o", str(library), str(defs_obj)], directory)
    return refs_obj, library


def pin_prefix() -> tuple[list[str], str | None]:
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
    return [taskset, "-c", str(cpu)], str(cpu)


def child_cpu_seconds() -> float:
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run_linker(prefix: list[str], linker: str, name: str, directory: pathlib.Path,
               refs_obj: pathlib.Path, library: pathlib.Path) -> tuple[float, float, str]:
    safe_name = re.sub(r"[^A-Za-z0-9_.-]", "_", name)
    output = directory / f"out.{safe_name}"
    cmd = [*prefix, linker, "-pie", "--no-dynamic-linker", "-e", "_start",
           "-o", str(output), str(refs_obj), str(library)]
    cpu_before = child_cpu_seconds()
    wall_before = time.perf_counter()
    result = subprocess.run(cmd, capture_output=True, text=True)
    wall = time.perf_counter() - wall_before
    cpu = child_cpu_seconds() - cpu_before
    if result.returncode:
        raise RuntimeError(
            f"linker {name!r} failed ({result.returncode}): {' '.join(cmd)}\n"
            f"{result.stderr[-3000:]}"
        )
    digest = hashlib.sha256(output.read_bytes()).hexdigest()
    return cpu, wall, digest


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--linker", action="append", required=True, metavar="NAME=PATH",
                        help="linker build to compare; repeat at least twice for A/B")
    parser.add_argument("--symbols", type=int, default=6000,
                        help="versioned imports/exports to generate (default: 6000)")
    parser.add_argument("--reps", type=int, default=7, help="timed rounds per linker")
    parser.add_argument("--assembler", default=shutil.which("as") or "as",
                        help="GNU assembler used to create the fixture")
    parser.add_argument("--bfd", default=shutil.which("ld.bfd") or "ld.bfd",
                        help="GNU BFD ld used to build the provider DSO")
    parser.add_argument("--work-dir", type=pathlib.Path,
                        help="parent directory for a temporary fixture (removed on exit)")
    args = parser.parse_args(argv)
    if args.symbols < 1 or args.reps < 1:
        parser.error("--symbols and --reps must be positive")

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

    work_parent = args.work_dir.resolve() if args.work_dir else None
    if work_parent:
        work_parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="ld-versioned-refs-", dir=work_parent) as tmp:
        directory = pathlib.Path(tmp)
        try:
            refs_obj, library = write_fixture(directory, args.symbols, args.assembler, args.bfd)
            prefix, cpu = pin_prefix()
            if cpu is None:
                print("pinning: unavailable")
            else:
                print(f"pinning: CPU {cpu}")
            print(f"fixture: {args.symbols} versioned imports, {args.symbols} exports; "
                  f"refs.o={refs_obj.stat().st_size} B, provider={library.stat().st_size} B")

            digests: dict[str, str] = {}
            samples: dict[str, tuple[list[float], list[float]]] = {
                name: ([], []) for name, _ in linkers
            }
            # Warm every build before measurement; then reverse order each round
            # so one fixed position does not get the same host-load bias.
            for name, path in linkers:
                _, _, digest = run_linker(prefix, path, name, directory, refs_obj, library)
                digests[name] = digest
            for rep in range(args.reps):
                order = linkers if rep % 2 == 0 else list(reversed(linkers))
                for name, path in order:
                    cpu_s, wall_s, digest = run_linker(
                        prefix, path, name, directory, refs_obj, library
                    )
                    if digest != digests[name]:
                        raise RuntimeError(f"linker {name!r} changed output between repetitions")
                    samples[name][0].append(cpu_s * 1000)
                    samples[name][1].append(wall_s * 1000)

            same_output = len(set(digests.values())) == 1
            print()
            print(f"{'build':<12} {'CPU min':>10} {'CPU med':>10} "
                  f"{'wall min':>10} {'wall med':>10}  image")
            for name, _ in linkers:
                cpu_samples, wall_samples = samples[name]
                cpu_min, cpu_med = min(cpu_samples), statistics.median(cpu_samples)
                wall_min, wall_med = min(wall_samples), statistics.median(wall_samples)
                print(f"{name:<12} {cpu_min:8.1f}ms {cpu_med:8.1f}ms "
                      f"{wall_min:8.1f}ms {wall_med:8.1f}ms  "
                      f"sha256={digests[name]}")
            if not same_output:
                print("FAIL: A/B outputs differ; do not attribute the timing to performance alone",
                      file=sys.stderr)
                return 1
            print("A/B images: byte-identical")
            return 0
        except (OSError, RuntimeError) as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
