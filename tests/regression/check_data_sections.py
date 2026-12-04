#!/usr/bin/env python3
"""-fdata-sections must reach the shared emitter on every supported target.

Found while validating real GC reports: the driver copied the bit into backend
state, but no emitter read it. Check ELF section names/types/flags for ordinary,
readonly, TLS, COMMON, retained and explicitly placed objects, including PIC.
"""
from __future__ import annotations
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]
SOURCE = """
int data_value = 1;
int bss_value;
const int readonly_value = 3;
__thread int tls_value = 5;
__thread int tls_zero;
__attribute__((section(".user"))) int custom_value = 7;
__attribute__((used,retain)) int retained_value = 9;
int *const pointer_value = &data_value;
"""


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--lccc", default=str(ROOT / "target/fastbuild/lccc"))
    p.add_argument("--gcc", default="gcc-16")
    p.add_argument("--require-cross", action="store_true")
    a = p.parse_args()
    cc = Path(a.lccc).resolve()
    targets = [("x86_64", str(cc), []), ("i686", str(cc), ["-m32"])]
    for name, binary in (("aarch64", "lccc-arm"), ("riscv64", "lccc-riscv")):
        cross = cc.with_name(binary)
        if cross.is_file():
            targets.append((name, str(cross), []))
        elif a.require_cross:
            raise SystemExit(f"missing {binary}")
    failures, checks = [], 0
    env = dict(os.environ, LC_ALL="C")
    with tempfile.TemporaryDirectory(prefix="lccc-data-sections-") as td:
        src, obj = Path(td)/"p.c", Path(td)/"p.o"
        src.write_text(SOURCE)
        for name, compiler, target_flags in targets + [("gcc64", a.gcc, []), ("gcc32", a.gcc, ["-m32"])]:
            for split in (False, True):
                for pic in (False, True):
                    for common in (False, True):
                        flags = ["-O0", "-fdata-sections" if split else "-fno-data-sections",
                                 "-fPIC" if pic else "-fno-pic", "-fcommon" if common else "-fno-common"]
                        r = subprocess.run([compiler, *target_flags, *flags, "-c", str(src), "-o", str(obj)],
                                           capture_output=True, text=True, env=env, timeout=20)
                        if r.returncode or r.stderr:
                            failures.append((name, flags, r.returncode, r.stderr))
                            continue
                        sections = subprocess.check_output(["readelf", "-SW", str(obj)], text=True)
                        symbols = subprocess.check_output(["readelf", "-sW", str(obj)], text=True)
                        section_map = {}
                        for m in re.finditer(r"^\s*\[\s*(\d+)\]\s+(\S+)\s+(\S+)\s+\S+\s+\S+\s+\S+\s+\S+\s+(\S+)", sections, re.M):
                            section_map[m[1]] = (m[2], m[3], m[4])
                        symbol_sections = {}
                        for line in symbols.splitlines():
                            parts = line.split()
                            if len(parts) >= 8:
                                symbol_sections[parts[-1]] = parts[-2]
                        bases = dict(data_value=".data", bss_value=".bss", readonly_value=".rodata",
                                     tls_value=".tdata", tls_zero=".tbss", custom_value=".user",
                                     retained_value=".data", pointer_value=".data.rel.ro" if pic else ".rodata")
                        for symbol, base in bases.items():
                            checks += 1
                            index = symbol_sections.get(symbol)
                            if symbol == "bss_value" and common:
                                ok = index == "COM"
                            else:
                                expected = base + ("."+symbol if symbol == "retained_value" or (split and symbol != "custom_value") else "")
                                section = section_map.get(index, ())
                                expected_type = "NOBITS" if base in (".bss", ".tbss") else "PROGBITS"
                                ok = len(section) == 3 and section[:2] == (expected, expected_type)
                                if ok:
                                    ok &= ("T" in section[2]) == symbol.startswith("tls_")
                                    ok &= ("R" in section[2]) == (symbol == "retained_value")
                            if not ok:
                                failures.append((name, flags, symbol, index, section_map.get(index)))
    for failure in failures:
        print("FAIL", failure)
    print(f"data sections: {checks} ELF checks; {len(failures)} failures")
    return bool(failures)


if __name__ == "__main__":
    raise SystemExit(main())
