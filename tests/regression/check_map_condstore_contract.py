#!/usr/bin/env python3
"""Guarded-store map (hardware masked stores) runtime contract.

Runs tests/regression/map_condstore_semantics.c compiled by the in-tree
compiler and pins the lane-dilated touch-set contract end to end:

  1. mixed guards leave inactive lanes byte-identical (sentinel bits);
  2. all-true writes every lane; &&/|| guard chains match the scalar
     short-circuit semantics bit for bit;
  3. I32 and F64 lanes are bit-exact;
  4. odd tails (trips the packed width does not divide) stay exact — v1
     declines those loops to scalar and the results must not move;
  5. an all-false guard over a READ-ONLY destination page neither faults
     nor writes (any widened store — including a merge load-back — would
     SIGSEGV there; the "ok G ro-page" marker proves the process lived);
  6. the AVX2 binary carries the masked memory form (`vmaskmovps`), and
     CCC_DISABLE_PASSES=vectorize keeps the kernel scalar (the runtime
     assertions are not vacuous).

Exit status 0 and the final "ok condstore" line mean every pin held.
"""
import os
import subprocess
import sys
import tempfile

CCC = os.environ.get("CCC", "./target/fastbuild/fastbuild/lccc")
if not os.access(CCC, os.X_OK):
    CCC = "./target/fastbuild/lccc"

SEMANTICS = "tests/regression/map_condstore_semantics.c"


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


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

        # The vectorized binary must carry the hardware masked-store form.
        dump = run(["objdump", "-d", vec])
        if "vmaskmov" not in dump.stdout:
            print("FAIL: vectorized semantics binary has no vmaskmov*")
            return 1
        print("ok vmaskmov present")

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

    print("check_map_condstore_contract: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
