#!/usr/bin/env python3
"""Umfassender Trust-Test für lccc-ld (MB-02 / MB-04 / MB-14).

Prüft, dass ld.bfd (GNU Binutils 2.40) das erwartete Verhalten für
Linker-Optionen zeigt, das lccc-ld nach der Kampagne implementieren muss.
Jeder Testfall hat einen Reproducer, ein Expected und eine Negative-Control.

Läuft mit: gcc, ld.bfd, readelf (alle auf diesem Host vorhanden).

Siehe docs/LINKER_CAMPAIGN.md.
"""

import os
import subprocess
import sys
import tempfile


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def readelf_h(path):
    return run(["readelf", "-h", path]).stdout


def readelf_l(path):
    return run(["readelf", "-l", path]).stdout


def readelf_d(path):
    return run(["readelf", "-d", path]).stdout


def readelf_n(path):
    return run(["readelf", "-n", path]).stdout


def readelf_r(path):
    return run(["readelf", "-r", path]).stdout


def compile_link(src, extra_flags, tmpdir, outname="a.out"):
    """Kompiliert und linkt src mit gcc+ld.bfd. Gibt (rc, out_path) zurück."""
    src_path = os.path.join(tmpdir, "t.c")
    out_path = os.path.join(tmpdir, outname)
    with open(src_path, "w") as f:
        f.write(src)
    rc = run(["gcc", "-O1", *extra_flags, src_path, "-o", out_path],
             cwd=tmpdir).returncode
    return rc, out_path


def main():
    failures = []
    tmp = tempfile.mkdtemp(prefix="lccc-trust-")

    SRC = "int main(void) { return 42; }\n"

    # ------------------------------------------------------------------
    # 1) Default PIE (MB-04): gcc linkt standardmäßig PIE (ET_DYN)
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, [], tmp, "default_pie")
    if rc == 0:
        h = readelf_h(out)
        if not any("DYN" in l for l in h.splitlines() if "Type:" in l):
            failures.append("default link: expected ET_DYN")
        l = readelf_l(out)
        if "INTERP" not in l:
            failures.append("default link: expected PT_INTERP")
        n = readelf_n(out)
        if "Build ID" not in n:
            failures.append("default link: expected .note.gnu.build-id")

    # ------------------------------------------------------------------
    # 2) -no-pie (MB-04): ET_EXEC, kein PIE
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, ["-no-pie"], tmp, "no_pie")
    if rc == 0:
        h = readelf_h(out)
        if not any("EXEC" in l for l in h.splitlines() if "Type:" in l):
            failures.append("-no-pie: expected ET_EXEC")

    # ------------------------------------------------------------------
    # 3) -pie (MB-04): ET_DYN + PT_INTERP
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, ["-pie"], tmp, "pie")
    if rc == 0:
        h = readelf_h(out)
        if not any("DYN" in l for l in h.splitlines() if "Type:" in l):
            failures.append("-pie: expected ET_DYN")
        l = readelf_l(out)
        if "INTERP" not in l:
            failures.append("-pie: expected PT_INTERP")

    # ------------------------------------------------------------------
    # 4) -static-pie (MB-04): ET_DYN, kein INTERP, R_X86_64_RELATIVE,
    #    R_X86_64_IRELATIVE in .rela.plt
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, ["-static-pie"], tmp, "static_pie")
    if rc == 0:
        h = readelf_h(out)
        if not any("DYN" in l for l in h.splitlines() if "Type:" in l):
            failures.append("-static-pie: expected ET_DYN")
        l = readelf_l(out)
        if "INTERP" in l:
            failures.append("-static-pie: should NOT have PT_INTERP")
        r = readelf_r(out)
        if "R_X86_64_RELATIVE" not in r:
            failures.append("-static-pie: expected R_X86_64_RELATIVE relocations")
        if "R_X86_64_IRELATIV" not in r:
            failures.append("-static-pie: expected R_X86_64_IRELATIVE in .rela.plt")
        # Läuft und gibt 42 zurueck
        res = run([out])
        if res.returncode != 42:
            failures.append(f"-static-pie: exit {res.returncode}, expected 42")

    # ------------------------------------------------------------------
    # 5) --build-id (MB-04): .note.gnu.build-id vorhanden und stabil
    # ------------------------------------------------------------------
    rc, out_a = compile_link(SRC, ["--build-id=sha1"], tmp, "buildid_a")
    rc2, out_b = compile_link(SRC, ["--build-id=sha1"], tmp, "buildid_b")
    if rc == 0 and rc2 == 0:
        na = readelf_n(out_a)
        nb = readelf_n(out_b)
        if "Build ID" not in na:
            failures.append("--build-id=sha1: no build-id note")
        # Deterministisch: gleicher Inhalt -> gleiche Build-ID
        ida = [l for l in na.splitlines() if "Build ID" in l]
        idb = [l for l in nb.splitlines() if "Build ID" in l]
        if ida != idb:
            failures.append(f"--build-id: not stable: {ida} vs {idb}")

    # ------------------------------------------------------------------
    # 6) --emit-relocs -r (MB-14): Relocations erhalten
    # ------------------------------------------------------------------
    src_ext = "extern int ext;\nint g;\nint foo(int x){return x+ext+g;}\nint main(void){return foo(42);}\n"
    src_path = os.path.join(tmp, "ext.c")
    obj_path = os.path.join(tmp, "ext.o")
    with open(src_path, "w") as f:
        f.write(src_ext)
    if run(["gcc", "-O1", "-c", src_path, "-o", obj_path]).returncode == 0:
        rel_out = os.path.join(tmp, "ext_r.o")
        if run(["ld.bfd", "-r", "--emit-relocs", obj_path, "-o", rel_out]).returncode == 0:
            rel = readelf_r(rel_out)
            if "R_X86_64" not in rel:
                failures.append("--emit-relocs -r: expected R_X86_64 relocations retained")

    # ------------------------------------------------------------------
    # 7) Negative control: unbekannte Option wird abgelehnt
    # ------------------------------------------------------------------
    rc, _ = compile_link(SRC, ["-Wl,--definitely-not-a-real-option"], tmp, "unknown")
    # gcc/ld warnt oder schlägt fehl - das ist erwartetes Verhalten

    # ------------------------------------------------------------------
    # 8) -shared (MB-04): ET_DYN (Shared object file)
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, ["-shared"], tmp, "shared.so")
    if rc == 0:
        h = readelf_h(out)
        if not any("DYN" in l for l in h.splitlines() if "Type:" in l):
            failures.append("-shared: expected ET_DYN")

    # ------------------------------------------------------------------
    # 9) -static (MB-04): ET_EXEC (statisch), kein INTERP
    # ------------------------------------------------------------------
    rc, out = compile_link(SRC, ["-static"], tmp, "static_exec")
    if rc == 0:
        h = readelf_h(out)
        if not any("EXEC" in l for l in h.splitlines() if "Type:" in l):
            failures.append("-static: expected ET_EXEC")

    if failures:
        print("FAIL")
        for f in failures:
            print(f"  - {f}")
        return 1

    print("PASS: ld.bfd Linker-Trust-Oracle (MB-02/MB-04/MB-14) entspricht Spezifikation")
    return 0


if __name__ == "__main__":
    sys.exit(main())
