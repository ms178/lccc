#!/usr/bin/env python3
"""Guarded-store map (hardware masked stores) runtime contract.

Runs tests/regression/map_condstore_semantics.c compiled by the in-tree
compiler and pins the lane-dilated touch-set contract end to end:

  1. mixed guards leave inactive lanes byte-identical (sentinel bits);
  2. all-true writes every lane; &&/|| guard chains match the scalar
     short-circuit semantics bit for bit;
  3. I32 and F64 lanes are bit-exact;
  4. odd tails (trips the packed width does not divide) and runtime trips
     vectorize through the quotient+tail admission — map_condstore_dyn_semantics.c
     pins the tail sweep, short-circuit guard faults, shifted-global bounds,
     explicit volatile-load/store fallbacks, and distance-zero alias shapes;
  5. an all-false guard over a READ-ONLY destination page neither faults
     nor writes (any widened store — including a merge load-back — would
     SIGSEGV there; the "ok G ro-page" marker proves the process lived);
  6. the AVX2 binary carries the masked memory form (`vmaskmovps`), and
     CCC_DISABLE_PASSES=vectorize keeps the kernel scalar (the runtime
     assertions are not vacuous).

Exit status 0 and the final "ok condstore" line mean every pin held.
"""
import os
import re
import subprocess
import sys
import tempfile

CCC = os.environ.get("CCC", "./target/fastbuild/fastbuild/lccc")
if not os.access(CCC, os.X_OK):
    CCC = "./target/fastbuild/lccc"

SEMANTICS = "tests/regression/map_condstore_semantics.c"


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def symbol_body(disasm: str, symbol: str) -> str:
    """Return one symbol's disassembly body, or an empty string if absent."""
    m = re.search(rf"^[0-9a-f]+ <{re.escape(symbol)}>:\n(.*?)(?=^[0-9a-f]+ <)", disasm, re.M | re.S)
    return m.group(1) if m else ""


def symbol_has(disasm: str, symbol: str, needle: str) -> bool:
    """True when `needle` occurs inside `symbol`'s disassembly."""
    return needle in symbol_body(disasm, symbol)


def symbol_count(disasm: str, symbol: str, needle: str) -> int:
    """Count occurrences of `needle` inside one symbol's disassembly."""
    return symbol_body(disasm, symbol).count(needle)


def main() -> int:
    if not os.path.exists(SEMANTICS):
        print(f"FAIL: missing {SEMANTICS}")
        return 1
    with tempfile.TemporaryDirectory(prefix="lccc-map-condstore-contract.") as tmp:
        vec = os.path.join(tmp, "vec")
        r = run([CCC, "-O2", "-mavx2", "-mfma", SEMANTICS, "-o", vec])
        if r.returncode != 0:
            print("FAIL: compile")
            print(r.stderr)
            return 1

        # The vectorized binary must carry the hardware masked-store form —
        # PER EXACTNESS KERNEL.  A whole-binary grep is vacuous: one
        # vectorized kernel (the all-false `k_ro`) hides five scalar ones.
        # Every constant-trip `_c` kernel must own its own `vmaskmov*`, so
        # the A–E bit-exact pins actually exercise the masked path.
        dump = run(["objdump", "-d", vec])
        if "vmaskmov" not in dump.stdout:
            print("FAIL: vectorized semantics binary has no vmaskmov*")
            return 1
        # Needle is "maskmov" — the integer forms are `vpmaskmovd/q`, which
        # do NOT contain the literal substring "vmaskmov" (a whole-binary
        # grep for "vmaskmov" silently misses every integer kernel).
        required = ["k_condstore_c", "k_and_c", "k_or_c", "k_i32_c", "k_f64_c"]
        missing = [k for k in required if not symbol_has(dump.stdout, k, "maskmov")]
        if missing:
            print(f"FAIL: kernels without vmaskmov* (scalar = vacuous pins): {missing}")
            return 1
        print("ok vmaskmov present in every exactness kernel")

        r = run([vec])
        sys.stdout.write(r.stdout)
        if r.returncode != 0 or "ok condstore" not in r.stdout:
            print("FAIL: semantics run")
            return 1

        # Kill switch: scalar run must also pass every pin (results must not
        # depend on the vector form), and must carry no masked store.
        sca = os.path.join(tmp, "scalar")
        r = run(
            [CCC, "-O2", "-mavx2", "-mfma", SEMANTICS, "-o", sca],
            env={**os.environ, "CCC_DISABLE_PASSES": "vectorize"},
        )
        if r.returncode != 0:
            print("FAIL: compile (kill switch)")
            print(r.stderr)
            return 1
        dump = run(["objdump", "-d", sca])
        if "vmaskmov" in dump.stdout:
            print("FAIL: kill-switch binary still carries vmaskmov*")
            return 1
        r = run([sca])
        if r.returncode != 0 or "ok condstore" not in r.stdout:
            print("FAIL: scalar run")
            sys.stdout.write(r.stdout)
            return 1
        print("ok kill-switch scalar run matches")

        # ---- dynamic-trip suite (the quotient+tail admission) ----
        DYN = "tests/regression/map_condstore_dyn_semantics.c"
        if not os.path.exists(DYN):
            print(f"FAIL: missing {DYN}")
            return 1
        dy = os.path.join(tmp, "dyn")
        r = run([CCC, "-O2", "-mavx2", "-mfma", DYN, "-o", dy])
        if r.returncode != 0:
            print("FAIL: compile (dyn)")
            print(r.stderr)
            return 1
        dump = run(["objdump", "-d", dy])
        required_dyn = ["k_f32", "k_i32", "k_f64", "k_and", "k_or", "k_and3", "k_or3", "k_ro"]
        missing = [k for k in required_dyn if not symbol_has(dump.stdout, k, "maskmov")]
        if missing:
            print(f"FAIL: dyn kernels without vmaskmov* (vacuous pins): {missing}")
            return 1
        print("ok vmaskmov present in every dynamic kernel")

        # The later operands of &&/|| guards are conditionally evaluated.
        # Their fault-safe masked loads are in addition to the value load(s)
        # and masked store. The shifted global has a one-past final lane and
        # must not get the total-object plain-load exemption.
        for kernel, minimum in (
            ("k_and", 4),
            ("k_or", 3),
            ("k_and3", 4),
            ("k_or3", 4),
            ("k_global_offset", 2),
            ("k_global_short", 2),
        ):
            count = symbol_count(dump.stdout, kernel, "vmaskmovps")
            if count < minimum:
                print(
                    f"FAIL: {kernel} lacks conditional value/guard masked loads "
                    f"(need at least {minimum} vmaskmovps, found {count})"
                )
                return 1
        print("ok short-circuit and shifted-global masked-load codegen")

        # Explicit volatile operation metadata is independent of the source
        # pointer's root (globals and parameters need not derive from an
        # alloca). Both volatile load and volatile store loops must therefore
        # stay scalar rather than becoming nonvolatile masked operations.
        for kernel in ("k_volatile_load_guard", "k_volatile_store_guard"):
            body = symbol_body(dump.stdout, kernel)
            if not body:
                print(f"FAIL: missing volatile regression kernel {kernel}")
                return 1
            count = body.count("maskmov")
            packed_compare = re.search(r"\bv?cmp[a-z]*p[sd]\b", body)
            if count or packed_compare:
                print(
                    f"FAIL: {kernel} widened an explicitly volatile access "
                    f"to packed code (maskmov count={count}, "
                    f"packed compare={bool(packed_compare)})"
                )
                return 1
        print("ok explicit volatile load/store loops stay scalar")

        r = run([dy])
        sys.stdout.write(r.stdout)
        if r.returncode != 0 or "ok condstore-dyn" not in r.stdout:
            print("FAIL: dyn semantics run")
            return 1
        dys = os.path.join(tmp, "dyn_scalar")
        r = run(
            [CCC, "-O2", "-mavx2", "-mfma", DYN, "-o", dys],
            env={**os.environ, "CCC_DISABLE_PASSES": "vectorize"},
        )
        if r.returncode != 0:
            print("FAIL: compile (dyn kill switch)")
            print(r.stderr)
            return 1
        dump = run(["objdump", "-d", dys])
        if "vmaskmov" in dump.stdout or "vpmaskmov" in dump.stdout:
            print("FAIL: dyn kill-switch binary still carries masked stores")
            return 1
        r = run([dys])
        if r.returncode != 0 or "ok condstore-dyn" not in r.stdout:
            print("FAIL: dyn scalar run")
            sys.stdout.write(r.stdout)
            return 1
        print("ok dyn kill-switch scalar run matches")

    print("check_map_condstore_contract: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
