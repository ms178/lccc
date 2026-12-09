#!/usr/bin/env python3
"""Cross-architecture .eh_frame pruning through duplicate COMDAT groups.

Each target gets a root object and two objects defining the same COMDAT
function.  The linker must keep one copy of the function and its FDE, not the
FDE belonging to the discarded group.  On x86-64 this also exercises the
common .eh_frame CIE/relocation compaction path; AArch64 and RISC-V exercise
their ELF64 object readers, and i386 covers its separate ELF32 compactor.

COMDAT coverage runs on all four targets. The separate --gc-sections check
runs on x86-64 and AArch64, whose backends implement section GC; the i686
backend documents GC as unsupported, and RISC-V has no section-GC sweep.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


TARGETS = (
    ("x86_64", "x86_64-linux-gnu", "elf_x86_64", "%rsp", 8, (), "X86-64"),
    ("i386", "i686-linux-gnu", "elf_i386", "%esp", 4, (), "80386"),
    ("aarch64", "aarch64-linux-gnu", "aarch64linux", "sp", 0, (), "AArch64"),
    (
        "riscv64",
        "riscv64-linux-gnu",
        "elf64lriscv",
        "sp",
        0,
        ("-march=rv64gc", "-mabi=lp64d"),
        "RISC-V",
    ),
)


def run(command: list[str]) -> str:
    try:
        result = subprocess.run(
            command,
            check=False,
            capture_output=True,
            text=True,
            timeout=120,
        )
    except (OSError, subprocess.TimeoutExpired) as error:
        raise RuntimeError(f"could not run {command[0]}: {error}") from error
    if result.returncode:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(command)}\n"
            f"stdout:\n{result.stdout[-2000:]}\n"
            f"stderr:\n{result.stderr[-2000:]}"
        )
    return result.stdout


def assembly(stack_pointer: str, cfa_offset: int, *, root: bool) -> str:
    if root:
        body = [".text", ".globl _start", "_start:"]
    else:
        body = [
            '.section .text.duplicate,"axG",@progbits,duplicate,comdat',
            ".globl duplicate",
            ".weak duplicate",
            "duplicate:",
        ]
    body.extend(
        [
            ".cfi_startproc",
            f".cfi_def_cfa {stack_pointer}, {cfa_offset}",
            "ret",
            ".cfi_endproc",
            '.section .note.GNU-stack,"",@progbits',
            "",
        ]
    )
    return "\n".join(body)


def frame_records(readelf: str, path: Path) -> tuple[set[int], list[tuple[int, int, int]]]:
    text = run([readelf, "--debug-dump=frames", str(path)])
    cie_starts = {
        int(match.group(1), 16)
        for match in re.finditer(
            r"^\s*([0-9a-f]+)\s+\S+\s+\S+\s+CIE\s*$", text, re.MULTILINE | re.IGNORECASE
        )
    }
    records = [
        (int(match.group(1), 16), int(match.group(2), 16), int(match.group(3), 16))
        for match in re.finditer(
            r"^\s*[0-9a-f]+\s+\S+\s+\S+\s+FDE\s+cie=([0-9a-f]+)\s+pc=([0-9a-f]+)\.\.([0-9a-f]+)",
            text,
            re.MULTILINE | re.IGNORECASE,
        )
    ]
    if any(end <= start or cie not in cie_starts for cie, start, end in records):
        raise RuntimeError(f"invalid FDE range or CIE reference in {path}:\n{text}")
    return cie_starts, records


def check_target(
    root: Path,
    clang: str,
    linker: str,
    readelf: str,
    target: tuple[str, str, str, str, int, tuple[str, ...], str],
) -> None:
    name, triple, emulation, sp, cfa_offset, extra_flags, expected_machine = target
    objects: list[Path] = []
    for stem, is_root in (("root", True), ("winner", False), ("loser", False)):
        source = root / f"{name}-{stem}.s"
        obj = root / f"{name}-{stem}.o"
        source.write_text(assembly(sp, cfa_offset, root=is_root), encoding="utf-8")
        run(
            [
                clang,
                f"--target={triple}",
                *extra_flags,
                "-c",
                str(source),
                "-o",
                str(obj),
            ]
        )
        _cies, fdes = frame_records(readelf, obj)
        if len(fdes) != 1:
            raise RuntimeError(f"{name} {stem}: expected one input FDE, found {len(fdes)}")
        objects.append(obj)

    output = root / f"{name}.out"
    run(
        [
            linker,
            "-m",
            emulation,
            "-e",
            "_start",
            "-o",
            str(output),
            *(str(obj) for obj in objects),
        ]
    )
    header = run([readelf, "-h", str(output)])
    machine = next(
        (
            line.split(":", 1)[1].strip()
            for line in header.splitlines()
            if "Machine:" in line
        ),
        "",
    )
    if expected_machine.lower() not in machine.lower():
        raise RuntimeError(f"{name}: wrong output machine {machine!r}")

    _cies, fdes = frame_records(readelf, output)
    if len(fdes) != 2:
        raise RuntimeError(
            f"{name}: duplicate COMDAT emitted {len(fdes)} FDEs, expected the root plus one winner"
        )
    print(f"PASS {name}: COMDAT FDE pruning, 3 input FDEs -> 2 output FDEs ({machine})")


def check_gc_target(
    root: Path,
    clang: str,
    linker: str,
    readelf: str,
    target: tuple[str, str, str, str, int, tuple[str, ...], str],
) -> None:
    name, triple, emulation, sp, cfa_offset, extra_flags, expected_machine = target
    call = {"x86_64": "call kept", "aarch64": "bl kept"}.get(name)
    if call is None:
        return

    source = root / f"{name}-gc.s"
    obj = root / f"{name}-gc.o"
    output = root / f"{name}-gc.out"
    source.write_text(
        "\n".join(
            [
                '.section .text.start,"ax",@progbits',
                ".globl _start",
                "_start:",
                ".cfi_startproc",
                f".cfi_def_cfa {sp}, {cfa_offset}",
                call,
                "ret",
                ".cfi_endproc",
                '.section .text.kept,"ax",@progbits',
                ".globl kept",
                "kept:",
                ".cfi_startproc",
                f".cfi_def_cfa {sp}, {cfa_offset}",
                "ret",
                ".cfi_endproc",
                '.section .text.dead,"ax",@progbits',
                ".globl dead",
                "dead:",
                ".cfi_startproc",
                f".cfi_def_cfa {sp}, {cfa_offset}",
                "ret",
                ".cfi_endproc",
                '.section .note.GNU-stack,"",@progbits',
                "",
            ]
        ),
        encoding="utf-8",
    )
    run(
        [
            clang,
            f"--target={triple}",
            *extra_flags,
            "-c",
            str(source),
            "-o",
            str(obj),
        ]
    )
    _cies, input_fdes = frame_records(readelf, obj)
    if len(input_fdes) != 3:
        raise RuntimeError(f"{name} GC fixture: expected three input FDEs")

    run(
        [
            linker,
            "-m",
            emulation,
            "-e",
            "_start",
            "--gc-sections",
            "-o",
            str(output),
            str(obj),
        ]
    )
    header = run([readelf, "-h", str(output)])
    machine = next(
        (
            line.split(":", 1)[1].strip()
            for line in header.splitlines()
            if "Machine:" in line
        ),
        "",
    )
    if expected_machine.lower() not in machine.lower():
        raise RuntimeError(f"{name} GC: wrong output machine {machine!r}")
    _cies, output_fdes = frame_records(readelf, output)
    if len(output_fdes) != 2:
        raise RuntimeError(
            f"{name}: --gc-sections emitted {len(output_fdes)} FDEs, expected only _start and kept"
        )
    print(f"PASS {name}: --gc-sections FDE pruning, 3 input FDEs -> 2 output FDEs")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clang", default=os.environ.get("CLANG", "clang-23"))
    parser.add_argument("--ld", default=os.environ.get("LCCC_LD", "target/fastbuild/lccc-ld"))
    parser.add_argument("--readelf", default=os.environ.get("READELF", "readelf"))
    args = parser.parse_args()

    try:
        with tempfile.TemporaryDirectory(prefix="lccc-eh-frame-arches-") as temp:
            root = Path(temp)
            for target in TARGETS:
                check_target(root, args.clang, args.ld, args.readelf, target)
                check_gc_target(root, args.clang, args.ld, args.readelf, target)
    except RuntimeError as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
