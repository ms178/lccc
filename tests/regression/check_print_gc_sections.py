#!/usr/bin/env python3
"""Observe actual GC events, not accepted flags (backlog delivery item 24).

Native/script/direct/driver paths; ELF32 scripts and AArch64 when built;
retention/KEEP, archives, deterministic order, stderr, disable precedence and
unsupported paths. GNU ld is the native oracle. No runtime/cycle claim.
"""
from __future__ import annotations
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = """
__attribute__((noinline)) int live(void) { return 7; }
__attribute__((noinline)) int dead(void) { return 9; }
__attribute__((noinline)) int kept_by_script(void) { return 11; }
__attribute__((used,retain)) int retained = 13;
int dead_data = 17;
void _start(void) { (void)live(); for (;;) {} }
"""
SCRIPT = """ENTRY(_start)
SECTIONS {
  . = 0x100000;
  .text : { KEEP(*(.text.kept_by_script)) *(.text .text.*) }
  .rodata : { *(.rodata .rodata.*) }
  .data : { *(.data .data.*) }
  .bss : { *(.bss .bss.*) *(COMMON) }
  /DISCARD/ : { *(.eh_frame) *(.note.GNU-stack) }
}
"""


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--lccc", default=str(ROOT / "target/fastbuild/lccc"))
    p.add_argument("--ld", default=str(ROOT / "target/fastbuild/lccc-ld"))
    p.add_argument("--gcc", default="gcc-16")
    p.add_argument("--oracle-ld", default="ld")
    p.add_argument("--json", type=Path)
    p.add_argument("--require-cross", action="store_true")
    args = p.parse_args()
    cc, ld = str(Path(args.lccc).resolve()), str(Path(args.ld).resolve())
    env = dict(os.environ, LC_ALL="C")
    rows = []

    def run(command, **kw):
        return subprocess.run(command, capture_output=True, text=True, env=env, timeout=30, **kw)

    def removed(text):
        return re.findall(r"removing unused section ['`]([^'`]+)['`]", text)

    def record(name, ok, result):
        rows.append(dict(item=24, name=name, passed=bool(ok), exit=result.returncode,
                         stdout=result.stdout, stderr=result.stderr))

    with tempfile.TemporaryDirectory(prefix="lccc-print-gc-") as td:
        td = Path(td)
        src, obj, out, script = (td / n for n in ("p.c", "p.o", "out", "layout.ld"))
        src.write_text(SOURCE)
        script.write_text(SCRIPT)
        built = run([args.gcc, "-ffunction-sections", "-fdata-sections", "-fno-asynchronous-unwind-tables",
                     "-O0", "-c", str(src), "-o", str(obj)])
        if built.returncode:
            raise SystemExit(built.stderr)
        oracle = run([args.oracle_ld, "--gc-sections", "--print-gc-sections", str(obj), "-o", str(out)])
        expected = {".text.dead", ".text.kept_by_script", ".data.dead_data"}
        if oracle.returncode or not expected <= set(removed(oracle.stderr)):
            raise SystemExit(f"GNU ld oracle failed: {oracle}")
        previous = None
        for repeat in range(3):
            result = run([ld, "--gc-sections", "--print-gc-sections", "--fatal-warnings",
                          str(obj), "-o", str(out)])
            symbols = run(["readelf", "-sW", str(out)]) if result.returncode == 0 else None
            ok = result.returncode == 0 and not result.stdout
            ok &= set(removed(result.stderr)) == expected
            ok &= symbols is not None and symbols.returncode == 0
            if symbols is not None:
                ok &= bool(re.search(r"\blive$", symbols.stdout, re.M))
                ok &= bool(re.search(r"\bretained$", symbols.stdout, re.M))
                ok &= not re.search(r"\b(?:dead|dead_data|kept_by_script)$", symbols.stdout, re.M)
            if previous is not None:
                ok &= result.stderr == previous
            previous = result.stderr
            record("native-repeat-" + str(repeat), ok, result)

        for name, flags in (
            ("gc-off", ["--print-gc-sections"]),
            ("report-disabled", ["--gc-sections", "--print-gc-sections", "--no-print-gc-sections"]),
            ("gc-disabled", ["--gc-sections", "--print-gc-sections", "--no-gc-sections"]),
        ):
            result = run([ld, *flags, str(obj), "-o", str(out)])
            record(name, result.returncode == 0 and not result.stderr and not result.stdout, result)
        result = run([cc, "-nostdlib", "-no-pie", "-Wl,--gc-sections,--print-gc-sections",
                      str(obj), "-o", str(out)])
        record("compiler-driver", result.returncode == 0 and set(removed(result.stderr)) == expected, result)
        result = run([ld, "-shared", "--gc-sections", "--print-gc-sections", str(obj), "-o", str(out)])
        record("unsupported-shared-is-refused", result.returncode != 0
               and "--print-gc-sections" in result.stderr and "not supported" in result.stderr, result)

        # Force an archive member in, then prove the report names that member
        # rather than the archive file or a manufactured list of all sections.
        other = td / "archive.c"
        other.write_text("int archive_dead(void){return 23;}\n")
        other_obj, archive = td / "archive.o", td / "libprobe.a"
        r = run([args.gcc, "-ffunction-sections", "-fno-asynchronous-unwind-tables", "-c",
                 str(other), "-o", str(other_obj)])
        if r.returncode:
            raise SystemExit(r.stderr)
        r = run(["ar", "rcs", str(archive), str(other_obj)])
        if r.returncode:
            raise SystemExit(r.stderr)
        r = run([ld, "--gc-sections", "--print-gc-sections", str(obj), "--whole-archive",
                 str(archive), "--no-whole-archive", "-o", str(out)])
        record("archive-member-provenance", r.returncode == 0
               and ".text.archive_dead" in removed(r.stderr)
               and "libprobe.a(archive.o)" in r.stderr, r)

        for arch, flags in (("x86_64", []), ("i686", ["-m32"])):
            r = run([args.gcc, *flags, "-ffunction-sections", "-fdata-sections",
                     "-fno-asynchronous-unwind-tables", "-O0", "-c", str(src), "-o", str(obj)])
            if r.returncode:
                raise SystemExit(r.stderr)
            ldflags = ["-m", "elf_i386"] if arch == "i686" else []
            r = run([ld, *ldflags, "-T", str(script), "--gc-sections", "--print-gc-sections",
                     str(obj), "-o", str(out)])
            record(arch + "-script-KEEP", r.returncode == 0
                   and set(removed(r.stderr)) == expected - {".text.kept_by_script"}, r)
            if arch == "i686":
                r = run([ld, *ldflags, "--gc-sections", "--print-gc-sections", str(obj), "-o", str(out)])
                record("unsupported-elf32-userspace-is-refused", r.returncode != 0
                       and "--print-gc-sections" in r.stderr and "not supported" in r.stderr, r)

        missing = []
        for arch, binary, supported in (("aarch64", "lccc-arm", True), ("riscv64", "lccc-riscv", False)):
            cross = Path(cc).with_name(binary)
            if not cross.is_file():
                missing.append(arch)
                continue
            r = run([str(cross), "-nostdlib", "-O0", "-ffunction-sections", "-fdata-sections",
                     "-fno-asynchronous-unwind-tables", "-Wl,--gc-sections,--print-gc-sections",
                     str(src), "-o", str(out)])
            ok = (r.returncode == 0 and set(removed(r.stderr)) == expected) if supported else (
                r.returncode != 0 and "--print-gc-sections" in r.stderr and "not supported" in r.stderr)
            record(arch + ("-actual-GC" if supported else "-explicit-refusal"), ok, r)
        if args.require_cross and missing:
            raise SystemExit(f"missing required cross compilers: {missing}")
    failed = [r for r in rows if not r["passed"]]
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(dict(rows=rows, failures=len(failed), missing_targets=missing), indent=2) + "\n")
    for row in failed:
        print("FAIL", row)
    print(f"print-gc-sections: {len(rows)-len(failed)}/{len(rows)} passed; missing targets={missing}")
    return bool(failed)


if __name__ == "__main__":
    raise SystemExit(main())
