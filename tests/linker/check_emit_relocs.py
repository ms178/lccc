#!/usr/bin/env python3
"""Oracle: welches Verhalten lccc-ld für `--emit-relocs` liefern muss,
gemessen an ld.bfd (GNU Binutils 2.40).

`--emit-relocs` behält die angewandten Relocations der Eingabedateien im
Output bei, auf die Output-Sektionen rebased (in `.rela.*`/`.rel.*`). Der
Linux-Kernel verbraucht diese via `arch/x86/tools/relocs` für die KASLR-
Relocation-Tabelle; sie zu verschlucken, liefert einen Kernel, der linkt,
aber nicht bootet (dokumentiert im Backlog unter MB-14).

Der Flag arbeitet im relocatablen Modus (`ld -r --emit-relocs`) und ist genau
daher Teil von MB-14 ("ELF32 `-r`" sowie "--emit-relocs auf dem regulären
Pfad").

Dieser Test baut ein Objekt, linkt es mit `ld.bfd -r --emit-relocs` und
prueft via `readelf -r`, dass Relocations erhalten bleiben. Er spezifiziert
das Verhalten, das lccc-ld auf dem regulären Layout-Pfad (x86-64 und i686)
nach MB-14 zeigen muss.

Er benötigt: gcc, ld.bfd, readelf.
"""

import os
import subprocess
import sys
import tempfile

SRC = r"""
extern int ext;
int g;
int foo(int x) { return x + ext + g; }
"""


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def main():
    failures = []
    tmp = tempfile.mkdtemp(prefix="lccc-emitrel-")
    src = os.path.join(tmp, "t.c")
    obj = os.path.join(tmp, "t.o")
    out = os.path.join(tmp, "t_r.o")
    with open(src, "w") as f:
        f.write(SRC)

    # Objekt erzeugen.
    if run(["gcc", "-O1", "-c", src, "-o", obj]).returncode != 0:
        print("FAIL: Objekt konnte nicht gebaut werden")
        return 1

    # ld.bfd -r --emit-relocs (relocatabler Link mit Relocation-Retention).
    if run(["ld.bfd", "-r", "--emit-relocs", obj, "-o", out]).returncode != 0:
        print("FAIL: ld.bfd -r --emit-relocs schlug fehl")
        return 1

    rel = run(["readelf", "-r", out]).stdout
    if not rel.strip():
        failures.append("-r --emit-relocs Output hat keine Relocations (readelf -r leer)")
    else:
        # Erwartet: mindestens eine R_X86_64-Relocation fuer den externen
        # Zugriff auf `ext` / `g`, rebased auf die Output-Sektionen.
        if "R_X86_64" not in rel:
            failures.append(f"keine R_X86_64-Relocation erhalten:\n{rel}")

    if failures:
        print("FAIL")
        for f in failures:
            print(f"  - {f}")
        print(f"\nreadelf -r -r --emit-relocs:\n{rel}")
        return 1

    print("PASS: ld.bfd -r --emit-relocs behält Relocations im Output (MB-14-Spezifikation)")
    print(f"\nreadelf -r -r --emit-relocs:\n{rel}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
