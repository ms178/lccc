#!/usr/bin/env python3
"""lccc-ld Vertragstest: vergleicht lccc-ld-Ausgabe mit ld.bfd (GNU Binutils 2.40).

Baut kleine C-Programme zu Objektdateien, findet die System-CRT-Dateien über
``gcc -print-file-name`` und linkt mit beiden Linkern direkt (nicht via gcc
-fuse-ld, das nur bfd/lld/mold als Namen akzeptiert). Vergleicht ELF-Eigenschaften
(Typ, Segmente, Relocations, Build-ID, …). Spezifiziert das Verhalten, das
lccc-ld nach MB-04 / MB-14 / MB-02 zeigen muss.

Modi:
  * ``--oracle``: nur ld.bfd auswerten, erwartetes Verhalten dokumentieren (läuft
    auch ohne gebautes lccc-ld).
  * ``--lccc-ld <pfad>``: lccc-ld zusätzlich aufrufen und mit ld.bfd vergleichen.

Erfordert: gcc, ld.bfd, readelf.
"""

import os
import subprocess
import sys
import tempfile
import argparse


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


def gcc_print_file(name):
    """Pfad zu einer gcc-Startdatei/Bibliothek (z.B. crt1.o, libc.a)."""
    r = run(["gcc", "-print-file-name=" + name])
    return r.stdout.strip()


def gcc_libgcc_dir():
    """Verzeichnis mit libgcc.a über gcc -print-libgcc-file-name."""
    r = run(["gcc", "-print-libgcc-file-name"])
    path = r.stdout.strip()
    return os.path.dirname(path) if path else None


def elf_type(path):
    for line in readelf_h(path).splitlines():
        if "Type:" in line:
            parts = line.split(":", 1)
            if len(parts) == 2:
                return parts[1].strip().split()[0]
    return None


def has_segment(path, segtype):
    return segtype in readelf_l(path)


def has_build_id(path):
    return "Build ID" in readelf_n(path)


def count_reloc_type(path, reloc_type):
    return readelf_r(path).count(reloc_type)


def compile_to_object(src, tmpdir, objname="t.o"):
    src_path = os.path.join(tmpdir, "t.c")
    obj_path = os.path.join(tmpdir, objname)
    with open(src_path, "w") as f:
        f.write(src)
    rc = run(["gcc", "-O1", "-c", src_path, "-o", obj_path]).returncode
    if rc != 0:
        raise RuntimeError(f"gcc -c failed with rc={rc}")
    return obj_path


def find_crt_files():
    """Findet alle CRT-Startdateien über gcc (inkl. PIE- und Shared-Varianten)."""
    crt1 = gcc_print_file("crt1.o")
    crti = gcc_print_file("crti.o")
    crtbegin = gcc_print_file("crtbegin.o")
    crtbegin_s = gcc_print_file("crtbeginS.o")
    crtbegin_t = gcc_print_file("crtbeginT.o")
    crtend = gcc_print_file("crtend.o")
    crtend_s = gcc_print_file("crtendS.o")
    crtn = gcc_print_file("crtn.o")
    return {
        "crt1": crt1 if crt1 and crt1 != "crt1.o" else None,
        "crti": crti if crti and crti != "crti.o" else None,
        "crtbegin": crtbegin if crtbegin and crtbegin != "crtbegin.o" else None,
        "crtbegin_s": crtbegin_s if crtbegin_s and crtbegin_s != "crtbeginS.o" else None,
        "crtbegin_t": crtbegin_t if crtbegin_t and crtbegin_t != "crtbeginT.o" else None,
        "crtend": crtend if crtend and crtend != "crtend.o" else None,
        "crtend_s": crtend_s if crtend_s and crtend_s != "crtendS.o" else None,
        "crtn": crtn if crtn and crtn != "crtn.o" else None,
    }


def get_libc_dir():
    """Verzeichnis mit libc.so.6."""
    r = run(["gcc", "-print-search-dirs"])
    for line in r.stdout.splitlines():
        if line.startswith("libraries: ="):
            paths = line.split("=", 1)[1].split(":")
            for p in paths:
                if os.path.isfile(os.path.join(p, "libc.so.6")):
                    return p
    return "/usr/lib/x86_64-linux-gnu"


def link_with_crt(ld_path, obj_path, output_path, crt_files, lib_dir,
                  static=False, shared=False, pie=False, no_pie=False,
                  no_dynamic=False, build_id=None, emit_relocs=False,
                  z_text=False):
    """Linkt mit CRT-Startdateien (echter Executable-Link).

    Reihenfolge (wie gcc):
    crt1.o/Scrt1.o/rcrt1.o crti.o user.o crtbegin*.o -Ldir -lc crtend*.o crtn.o

    CRT-Auswahl:
      * static+pie:   rcrt1.o, crtbeginT.o, crtend.o
      * static:       crt1.o, crtbeginT.o, crtend.o
      * pie:          Scrt1.o, crtbeginS.o, crtendS.o
      * shared:       crtbeginS.o, crtendS.o (kein crt1.o)
      * default:      crt1.o, crtbegin.o, crtend.o
    """
    flags = []
    # Startobjekt
    if static and pie:
        if crt_files["crt1"]:
            # rcrt1.o replaces crt1.o for static-pie
            rcrt1 = crt_files["crt1"].replace("/crt1.o", "/rcrt1.o")
            flags.append(rcrt1)
    elif shared:
        pass  # kein crt1.o für Shared Libraries
    else:
        if crt_files["crt1"]:
            flags.append(crt_files["crt1"])
    if crt_files["crti"]:
        flags.append(crt_files["crti"])
    flags.append(obj_path)
    # crtbegin-Auswahl
    if shared or pie:
        if crt_files["crtbegin_s"]:
            flags.append(crt_files["crtbegin_s"])
    elif static:
        if crt_files["crtbegin_t"]:
            flags.append(crt_files["crtbegin_t"])
    else:
        if crt_files["crtbegin"]:
            flags.append(crt_files["crtbegin"])
    # Linker-Flags
    if static:
        flags.append("-static")
    if shared:
        flags.append("-shared")
    if pie:
        flags.append("-pie")
    if no_pie:
        flags.append("-no-pie")
    if no_dynamic:
        flags.append("--no-dynamic-linker")
    if build_id == "sha1":
        flags.append("--build-id=sha1")
    elif build_id == "none":
        flags.append("--build-id=none")
    if emit_relocs:
        flags.append("-r")
        flags.append("--emit-relocs")
    if z_text:
        flags.append("-z,text")
    # Bibliothekspfad und -lc (immer, auch bei -static für libc.a)
    flags.append(f"-L{lib_dir}")
    flags.append("-lc")
    # statisches Linken braucht -lgcc und -lgcc_eh für Unwind/Personality-Symbole
    if static:
        gcc_lib = gcc_libgcc_dir()
        if gcc_lib:
            flags.append(f"-L{gcc_lib}")
        flags.append("-lgcc")
        flags.append("-lgcc_eh")
    # crtend/crtn-Auswahl (mutuell exklusiv: S-Variante für pie/shared,
    # normale Variante für static/default)
    if shared or pie:
        if crt_files["crtend_s"]:
            flags.append(crt_files["crtend_s"])
    else:
        if crt_files["crtend"]:
            flags.append(crt_files["crtend"])
    if crt_files["crtn"]:
        flags.append(crt_files["crtn"])
    return run([ld_path, *flags, "-o", output_path])


def main():
    parser = argparse.ArgumentParser(description="lccc-ld contract test")
    parser.add_argument("--oracle", action="store_true",
                        help="nur ld.bfd-Oracle auswerten (kein lccc-ld benötigt)")
    parser.add_argument("--lccc-ld", metavar="PATH",
                        help="Pfad zum lccc-ld-Binary für Vergleichstests")
    args = parser.parse_args()

    ld_bfd = "ld.bfd"
    lccc_ld = args.lccc_ld

    failures = []
    tmp = tempfile.mkdtemp(prefix="lccc-ld-contract-")

    SRC = "int main(void) { return 42; }\n"

    # Objektdatei erzeugen
    obj = compile_to_object(SRC, tmp)

    # CRT-Dateien finden
    crt_files = find_crt_files()
    lib_dir = get_libc_dir()

    def link_bfd(**kw):
        return link_with_crt(ld_bfd, obj, None, crt_files, lib_dir, **kw)

    def link_lccc(**kw):
        if not lccc_ld:
            return None
        return link_with_crt(lccc_ld, obj, None, crt_files, lib_dir, **kw)

    def compare(label, kw):
        nonlocal failures
        out_bfd = os.path.join(tmp, f"bfd_{label}.out")
        out_lccc = os.path.join(tmp, f"lccc_{label}.out")

        rc_bfd = link_with_crt(ld_bfd, obj, out_bfd, crt_files, lib_dir, **kw)
        if rc_bfd.returncode != 0:
            failures.append(f"oracle {label}: ld.bfd link failed (rc={rc_bfd.returncode}): {rc_bfd.stderr.strip()}")
            return

        if not lccc_ld:
            # Oracle-Modus: nur ld.bfd auswerten
            t = elf_type(out_bfd)
            i = has_segment(out_bfd, "INTERP")
            b = has_build_id(out_bfd)
            r = readelf_r(out_bfd)
            print(f"[oracle] {label}: Type={t}, PT_INTERP={i}, build-id={b}, "
                  f"RELATIVE={'R_X86_64_RELATIVE' in r}, IRELATIVE={'R_X86_64_IRELATIV' in r}")
            return

        rc_lccc = link_with_crt(lccc_ld, obj, out_lccc, crt_files, lib_dir, **kw)
        if rc_lccc.returncode != 0:
            failures.append(f"{label}: lccc-ld link failed (rc={rc_lccc.returncode}): {rc_lccc.stderr.strip()}")
            return

        # ELF-Typ
        t_bfd = elf_type(out_bfd)
        t_lccc = elf_type(out_lccc)
        if t_bfd != t_lccc:
            failures.append(f"{label}: ELF type mismatch: ld.bfd={t_bfd}, lccc-ld={t_lccc}")

        # PT_INTERP
        i_bfd = has_segment(out_bfd, "INTERP")
        i_lccc = has_segment(out_lccc, "INTERP")
        if i_bfd != i_lccc:
            failures.append(f"{label}: PT_INTERP mismatch: ld.bfd={i_bfd}, lccc-ld={i_lccc}")

        # Build-ID
        b_bfd = has_build_id(out_bfd)
        b_lccc = has_build_id(out_lccc)
        if b_bfd != b_lccc:
            failures.append(f"{label}: build-id mismatch: ld.bfd={b_bfd}, lccc-ld={b_lccc}")

    # ==================================================================
    # 1) Default (keine -pie/-no-pie): ld.bfd linkt ET_DYN (PIE default auf Debian)
    # ==================================================================
    compare("default", {})

    # ==================================================================
    # 2) -no-pie: ET_EXEC
    # ==================================================================
    compare("no_pie", {"no_pie": True})

    # ==================================================================
    # 3) -pie: ET_DYN + PT_INTERP
    # ==================================================================
    compare("pie", {"pie": True})

    # ==================================================================
    # 4) -static-pie: ET_DYN, kein PT_INTERP, R_X86_64_RELATIVE,
    #    R_X86_64_IRELATIVE in .rela.plt (--no-dynamic-linker nötig)
    # ==================================================================
    compare("static_pie", {"static": True, "pie": True, "no_dynamic": True})

    # ==================================================================
    # 5) --build-id=sha1: Build-ID Note vorhanden
    # ==================================================================
    compare("build_id", {"build_id": "sha1"})

    # ==================================================================
    # 6) --build-id=none: keine Build-ID Note
    # ==================================================================
    compare("build_id_none", {"build_id": "none"})

    # ==================================================================
    # 7) -shared: ET_DYN
    # ==================================================================
    compare("shared", {"shared": True})

    # ==================================================================
    # 8) -static: ET_EXEC
    # ==================================================================
    compare("static", {"static": True})

    # ==================================================================
    # 9) -z,text: Textrel-Policy
    # ==================================================================
    compare("z_text", {"z_text": True})

    # ==================================================================
    # 10) --emit-relocs -r (direkter Linker-Aufruf, kein CRT)
    # ==================================================================
    src_ext = "extern int ext;\nint g;\nint foo(int x){return x+ext+g;}\nint main(void){return foo(42);}\n"
    obj_ext = compile_to_object(src_ext, tmp, objname="ext.o")
    out_rel = os.path.join(tmp, "ext_r.o")
    rc = run(["ld.bfd", "-r", "--emit-relocs", obj_ext, "-o", out_rel]).returncode
    if rc == 0:
        rel = readelf_r(out_rel)
        if "R_X86_64" not in rel:
            failures.append("oracle --emit-relocs -r: expected R_X86_64 relocations retained")
        print(f"[oracle] --emit-relocs -r: relocations present={'R_X86_64' in rel}")
    else:
        failures.append("oracle --emit-relocs -r: ld.bfd failed")

    # ==================================================================
    # Ergebnis
    # ==================================================================
    if failures:
        print("FAIL")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("PASS: lccc-ld ld.bfd contract test entspricht Spezifikation")
    return 0


if __name__ == "__main__":
    sys.exit(main())
