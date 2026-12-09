#!/usr/bin/env python3
"""Codegen-shape contract for constant-size memcpy expansion.

Pins the measured copy-strategy policy (docs: X86Tune::memcpy_strategy,
cpu_model.rs `memcpy_unroll_cutoff_is_the_measured_sixteen_store_boundary`):

  * a 208-byte copy (13 x 16 B, the ParticleGroup shape) must be
    straight-line movdqu pairs - NO counted loop, NO rep movsb;
  * a 300-byte copy must use the 8-pair counted loop (.Lmcpy_loop);
  * a 4096-byte copy must use `rep movsb` on ERMS parts.

Self-test first (the fixture's helper shapes must be distinguishable), then
the lccc codegen check. Usage:
  check_memcpy_midsize_unroll.py [--lccc PATH]
"""
import subprocess, sys, tempfile, os, re, shutil

FIXTURE = r"""
typedef struct { char b[208]; } Big;
void c208(Big *d, const Big *s) { *d = *s; }
typedef struct { char b[300]; } Bigger;
void c300(Bigger *d, const Bigger *s) { *d = *s; }
typedef struct { char b[4096]; } Huge;
void c4096(Huge *d, const Huge *s) { *d = *s; }
"""

def disassemble(lccc, src, func, extra_flags=()):
    with tempfile.TemporaryDirectory() as td:
        obj = os.path.join(td, "t.o")
        subprocess.run([lccc, "-O2", *extra_flags, "-c", src, "-o", obj], check=True,
                       capture_output=True, text=True)
        out = subprocess.run(["objdump", "-d", obj], check=True,
                             capture_output=True, text=True).stdout
    m = re.search(rf"<{func}>:\n(.*?)(\n\n|\Z)", out, re.S)
    return m.group(1) if m else ""

def self_test():
    # The parser must find each function and no other.  Any available
    # compiler builds the fixture (the parse is what is under test).
    cc = None
    for cand in (os.environ.get("CC"), "gcc-16", "gcc", "cc", "clang"):
        if cand and shutil.which(cand):
            cc = cand
            break
    if cc is None:
        print("self-test FAILED: no C compiler on PATH")
        return False
    with tempfile.TemporaryDirectory() as td:
        src = os.path.join(td, "f.c")
        open(src, "w").write(FIXTURE)
        with tempfile.TemporaryDirectory() as td2:
            obj = os.path.join(td2, "t.o")
            subprocess.run([cc, "-O2", "-c", src, "-o", obj], check=True,
                           capture_output=True, text=True)
            out = subprocess.run(["objdump", "-d", obj], check=True,
                                 capture_output=True, text=True).stdout
    for fn in ("c208", "c300", "c4096"):
        if f"<{fn}>:" not in out:
            print(f"self-test FAILED: {fn} missing from fixture build")
            return False
    body = out.split("<c208>:")[1].split("\n\n")[0]
    if "<c300>" in body:
        print("self-test FAILED: c208 body swallowed c300")
        return False
    print("self-test ok")
    return True

def main():
    lccc = "/home/user/lccc/target/fastbuild/lccc"
    self_test_only = False
    args = sys.argv[1:]
    while args:
        if args[0] == "--lccc":
            lccc = args[1]; args = args[2:]
        elif args[0] == "--self-test":
            self_test_only = True; args = args[1:]
        else:
            args = args[1:]
    if not self_test():
        return 1
    if self_test_only:
        return 0
    with tempfile.TemporaryDirectory() as td:
        src = os.path.join(td, "f.c")
        open(src, "w").write(FIXTURE)
        b208 = disassemble(lccc, src, "c208")
        b300 = disassemble(lccc, src, "c300")
        host_erms = "erms" in open("/proc/cpuinfo").read()
        b4096 = disassemble(lccc, src, "c4096", extra_flags=("-mtune=native",))
    fails = []
    if not b208:
        fails.append("c208 not found")
    if not re.search(r"decq?\s+%rcx", b208) is None:
        fails.append("c208 must be straight-line (no loop, no rep movsb)")
    loads = len(re.findall(r"movdqu", b208))
    stores = len(re.findall(r"movups|movdqu", b208)) - loads
    if loads < 13 or stores < 13:
        fails.append(f"c208 expected >= 13 movdqu loads + 13 stores, saw {loads} loads {stores} stores")
    # objdump does not render local .L labels; the counted-loop signature is
    # the %rcx countdown plus its backedge.
    if not re.search(r"decq?\s+%rcx", b300) or not re.search(r"jne\s", b300):
        fails.append("c300 must use the 8-pair counted loop (dec %rcx + jne)")
    if host_erms:
        if "rep movsb" not in b4096:
            fails.append("c4096 (-mtune=native on an ERMS host) must use rep movsb")
    else:
        print("note: host lacks erms; skipping the rep-movsb leg")
    if fails:
        print("FAIL check_memcpy_midsize_unroll:")
        for f in fails:
            print("  " + f)
        return 1
    print("check_memcpy_midsize_unroll: all shape contracts hold")
    return 0

if __name__ == "__main__":
    sys.exit(main())
