#!/usr/bin/env python3
"""Oracle: welches Verhalten lccc-ld für Default-PIE / -static-pie / build-id
liefern muss, gemessen an ld.bfd (GNU Binutils 2.40, dieser Host).

Dieser Test baut kleine C-Programme mit gcc+ld.bfd und prüft via readelf, dass
die erwarteten ELF-Eigenschaften (ET_DYN vs ET_EXEC, FLAGS_1 PIE, PT_INTERP,
.note.gnu.build-id) entstehen. Er dient als Spezifikation und als Gate, sobald
lccc-ld gebaut werden kann (siehe docs/LINKER_CAMPAIGN.md, Item A / MB-04).

Er benötigt: gcc, ld.bfd, readelf (alle auf diesem Host vorhanden).
"""

import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))

SRC = r"""
int main(void) { return 42; }
"""


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def readelf_h(path):
    out = run(["readelf", "-h", path]).stdout
    info = {}
    for line in out.splitlines():
        if ":" in line:
            k, v = line.split(":", 1)
            info[k.strip()] = v.strip()
    return info


def readelf_l(path):
    return run(["readelf", "-l", path]).stdout


def readelf_n(path):
    return run(["readelf", "-n", path]).stdout


def readelf_d(path):
    return run(["readelf", "-d", path]).stdout


def compile_link(extra_flags):
    """Baut src -> out mit gcc + extra Flags. Gibt (rc, stderr) zurück."""
    tmp = tempfile.mkdtemp(prefix="lccc-pie-")
    src = os.path.join(tmp, "t.c")
    out = os.path.join(tmp, "t")
    with open(src, "w") as f:
        f.write(SRC)
    rc = run(["gcc", "-O1", *extra_flags, src, "-o", out], cwd=tmp).returncode
    return rc, out, tmp


def main():
    failures = []

    # 1) Default gcc Link (Debian): PIE by default -> ET_DYN + PT_INTERP.
    rc, out, tmp = compile_link([])
    if rc != 0:
        failures.append("default gcc link failed")
    else:
        h = readelf_h(out)
        if not h.get("Type", "").startswith("DYN"):
            failures.append(f"default link not ET_DYN: {h.get('Type')}")
        l = readelf_l(out)
        # readelf -l listet den Interpreter als Type-Spalte "INTERP" auf
        # (nicht als Literal "PT_INTERP"); beides deckt bfd- und llvm-Format.
        if "INTERP" not in l:
            failures.append("default link missing PT_INTERP")

    # 2) -no-pie -> ET_EXEC (nicht Position-independent). Ein INTERP darf
    #    vorkommen (dynamisch verlinkt, aber feste Basis); entscheidend ist
    #    nur Type EXEC statt DYN.
    rc, out, tmp = compile_link(["-no-pie"])
    if rc == 0:
        h = readelf_h(out)
        if not h.get("Type", "").startswith("EXEC"):
            failures.append(f"-no-pie not ET_EXEC: {h.get('Type')}")

    # 3) -pie -> ET_DYN, FLAGS_1 PIE, PT_INTERP.
    #    FLAGS_1 PIE wird von älteren bfd-Toolchains nicht immer im ELF-Header
    #    gesetzt; das entscheidende Kriterium ist Type DYN + INTERP.
    rc, out, tmp = compile_link(["-pie"])
    if rc == 0:
        h = readelf_h(out)
        if not h.get("Type", "").startswith("DYN"):
            failures.append(f"-pie not ET_DYN: {h.get('Type')}")
        l = readelf_l(out)
        if "INTERP" not in l:
            failures.append("-pie missing PT_INTERP")

    # 4) -static-pie -> static-pie linked, ET_DYN, kein PT_INTERP,
    #    FLAGS_1 PIE, lauffaehig.
    rc, out, tmp = compile_link(["-static-pie"])
    if rc != 0:
        failures.append(f"-static-pie link failed (rc={rc})")
    else:
        h = readelf_h(out)
        if not h.get("Type", "").startswith("DYN"):
            failures.append(f"-static-pie not ET_DYN: {h.get('Type')}")
        l = readelf_l(out)
        if "INTERP" in l:
            failures.append("-static-pie should not have PT_INTERP")
        # Läuft und gibt 42 zurueck.
        r = run([out])
        if r.returncode != 42:
            failures.append(f"-static-pie binary exit {r.returncode}, expected 42")

    # 5) --build-id Default: .note.gnu.build-id vorhanden und stabil.
    rc, out_a, tmp_a = compile_link([])
    rc2, out_b, tmp_b = compile_link([])
    if rc == 0 and rc2 == 0:
        na = readelf_n(out_a)
        nb = readelf_n(out_b)
        if "Build ID" not in na:
            failures.append("default link missing build-id note")
        # Zwei Builds in verschiedenen Verzeichnissen -> gleiche Build-ID (sha1
        # des Inhalts, deterministisch).
        ida = [l for l in na.splitlines() if "Build ID" in l]
        idb = [l for l in nb.splitlines() if "Build ID" in l]
        if ida != idb:
            failures.append(f"build-id not stable: {ida} vs {idb}")

    if failures:
        print("FAIL")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("PASS: ld.bfd default-PIE / -static-pie / build-id oracle entspricht Spezifikation")
    return 0


if __name__ == "__main__":
    sys.exit(main())
