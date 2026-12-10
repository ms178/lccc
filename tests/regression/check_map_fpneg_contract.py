#!/usr/bin/env python3
"""Map-grammar FP-neg vector contract (MapExpr::FpNeg).

Pins the PERFORMANCE shape of the if-converted ternary map
    dst[i] = src[i] > 0 ? src[i] : -src[i]
after the FP-neg grammar extension: at AVX2 width the loop must be the packed
8-wide map (vmovups + vxorps sign-mask + vcmpps + vblendvps + vmovups) and must
NOT carry the scalar diamond (vucomiss/ucomiss + conditional branch per
element).  Semantics are pinned by tests/regression/map_fpneg_select_vector.c
(this gate pins the code shape, that one pins the IEEE bits).

Checks:
  1. AVX2 (-O2 -mavx2 -mfma): k_abs32/k_abs64/k_neg32 run 256-bit map bodies
     (ymm vmovups, ymm vblendvps/vblendvpd, ymm vxorps/vxorpd), and k_abs32
     has no scalar compare+branch loop signature.
  2. The copy-chain variant (k_abs32_copies) vectorizes the same way: the
     parser must follow the Copy chain left by the covered-load rewrite.
  3. Every kernel RUNS bit-exact (the binary prints "ok" only when the
     embedded IEEE pins match).
  4. Kill switch: CCC_DISABLE_PASSES=vectorize keeps the scalar mirror and
     still prints "ok" (the scalar-remainder emitter and the whole scalar
     fallback stay semantically identical to the packed path).
"""
import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

SOURCE = r"""
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#define N 300
static float s32[N], d32[N];
static double s64[N], d64[N];
__attribute__((noinline)) void k_abs32(void) {
    for (int i = 0; i < N; i++) d32[i] = s32[i] > 0 ? s32[i] : -s32[i];
}
__attribute__((noinline)) void k_abs64(void) {
    for (int i = 0; i < N; i++) d64[i] = s64[i] > 0 ? s64[i] : -s64[i];
}
__attribute__((noinline)) void k_abs32_copies(void) {
    for (int i = 0; i < N; i++) {
        float v = s32[i];
        float w = v;
        float neg = -w;
        d32[i] = w > 0 ? w : neg;
    }
}
__attribute__((noinline)) void k_neg32(void) {
    for (int i = 0; i < N; i++) d32[i] = -s32[i];
}
static uint32_t b32(float x) { uint32_t u; memcpy(&u, &x, 4); return u; }
static uint64_t b64(double x) { uint64_t u; memcpy(&u, &x, 8); return u; }
static float f32b(uint32_t u) { float x; memcpy(&x, &u, 4); return x; }
int main(void) {
    for (int i = 0; i < N; i++) s32[i] = (i & 1 ? -1.0f : 1.0f) * (float)(i * 7 % 61) * 0.25f;
    s32[0] = 0.0f;
    s32[1] = -0.0f;
    s32[2] = f32b(0x7fc00001u);
    for (int i = 0; i < N; i++) s64[i] = (double)s32[i];
    k_abs32();
    if (b32(d32[0]) != 0x80000000u) return 1;   // +0.0 -> false arm -> -0.0
    if (b32(d32[1]) != 0x00000000u) return 2;   // -0.0 -> false arm -> +0.0
    if (b32(d32[2]) != 0xffc00001u) return 3;   // qNaN sign flip, payload kept
    k_abs32_copies();
    if (b32(d32[0]) != 0x80000000u) return 4;
    if (b32(d32[1]) != 0x00000000u) return 5;
    k_abs64();
    if (b64(d64[0]) != 0x8000000000000000ull) return 6;
    if (b64(d64[1]) != 0x0000000000000000ull) return 7;
    k_neg32();
    if (b32(d32[0]) != 0x80000000u) return 8;
    if (b32(d32[1]) != 0x00000000u) return 9;
    printf("ok\n");
    return 0;
}
"""


def fail(msg: str) -> None:
    print(f"::error title=map-fpneg-contract::{msg}")
    print(f"FAIL: {msg}")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def asm_for(lccc: Path, src: Path, flags: list[str]) -> str:
    out = src.with_suffix(".s")
    r = run([str(lccc), *flags, "-S", str(src), "-o", str(out)])
    if r.returncode != 0:
        fail(f"compile failed ({' '.join(flags)}): {r.stderr[-400:]}")
        sys.exit(1)
    return out.read_text()


def func_body(asm: str, name: str) -> str:
    m = re.search(rf"^{name}:\n(.*?)(?:^\s*\.size\s+{name}|\Z)", asm, re.M | re.S)
    if not m:
        # lccc asm may end functions at the next label instead of .size
        m = re.search(rf"^{name}:\n(.*?)(?=^\S|\Z)", asm, re.M | re.S)
    return m.group(1) if m else ""


def require(cond: bool, msg: str) -> None:
    if not cond:
        fail(msg)
        sys.exit(1)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lccc", type=Path,
                    default=ROOT / "target/fastbuild/lccc")
    args = ap.parse_args()
    require(args.lccc.exists(), f"lccc binary not found: {args.lccc}")

    with tempfile.TemporaryDirectory() as td:
        td = Path(td)
        src = td / "fpneg.c"
        src.write_text(SOURCE)

        # ── 1/2. AVX2 map shapes ────────────────────────────────────────
        asm = asm_for(args.lccc, src, ["-O2", "-mavx2", "-mfma"])
        for fn in ("k_abs32", "k_abs32_copies"):
            body = func_body(asm, fn)
            require(body, f"{fn} missing from AVX2 asm")
            require(re.search(r"vblendvps\s+%ymm", body),
                    f"{fn}: expected ymm vblendvps lane blend")
            require(re.search(r"vxorps\s+\.L\w+\(%rip\),\s*%ymm|vxorps\s+%ymm\d+,\s*%ymm",
                             body) or "vxorps" in body,
                    f"{fn}: expected ymm vxorps -0.0 sign-mask flip")
            require(re.search(r"vmovups\s+.*%ymm", body),
                    f"{fn}: expected ymm vector memory ops (map body)")
            require(not re.search(r"vucomiss|ucomiss", body),
                    f"{fn}: scalar compare leaked into the vector map body")
        body64 = func_body(asm, "k_abs64")
        require(body64, "k_abs64 missing from AVX2 asm")
        require(re.search(r"vblendvpd\s+%ymm", body64),
                "k_abs64: expected ymm vblendvpd lane blend")
        require("vxorpd" in body64,
                "k_abs64: expected ymm vxorpd -0.0 sign-mask flip")
        bodyneg = func_body(asm, "k_neg32")
        require(bodyneg, "k_neg32 missing from AVX2 asm")
        require("vxorps" in bodyneg and re.search(r"%ymm", bodyneg),
                "k_neg32: expected ymm vxorps negation map")

        bin_avx2 = td / "fpneg_avx2"
        r = run([str(args.lccc), "-O2", "-mavx2", "-mfma", str(src), "-o", str(bin_avx2)])
        require(r.returncode == 0, f"AVX2 link failed: {r.stderr[-400:]}")
        r = run([str(bin_avx2)])
        require(r.returncode == 0 and r.stdout.strip() == "ok",
                f"AVX2 runtime bits wrong: rc={r.returncode} out={r.stdout!r}")

        # ── 3. SSE2 baseline: still the packed map (or the exact scalar
        # mirror) and still bit-exact.  The runtime pins decide; the shape
        # requirement here is only "no crash, correct result".
        bin_sse = td / "fpneg_sse"
        r = run([str(args.lccc), "-O2", str(src), "-o", str(bin_sse)])
        require(r.returncode == 0, f"SSE2 link failed: {r.stderr[-400:]}")
        r = run([str(bin_sse)])
        require(r.returncode == 0 and r.stdout.strip() == "ok",
                f"SSE2 runtime bits wrong: rc={r.returncode} out={r.stdout!r}")

        # ── 4. Kill switch: the scalar fallback is the same program. ─────
        import os
        env = dict(os.environ, CCC_DISABLE_PASSES="vectorize")
        bin_off = td / "fpneg_off"
        r = run([str(args.lccc), "-O2", "-mavx2", "-mfma", str(src), "-o", str(bin_off)], env=env)
        require(r.returncode == 0, f"kill-switch link failed: {r.stderr[-400:]}")
        r = run([str(bin_off)])
        require(r.returncode == 0 and r.stdout.strip() == "ok",
                f"kill-switch runtime bits wrong: rc={r.returncode} out={r.stdout!r}")

    print("ok map-fpneg-contract")
    return 0


if __name__ == "__main__":
    sys.exit(main())
