#!/usr/bin/env bash
# Lock in the MapExpr::FpNeg lowering contract: FP negation vectorizes as a
# packed bitwise xor against a broadcast -0.0 sign mask (xorps/xorpd), never
# as mul-by -1 (NaN payload) or sub-from-0 (signed zero).
#
# Contract under test (see src/passes/vectorize.rs, MapExpr::FpNeg):
#   * the map vectorizer parses UnaryOp::Neg on F32/F64 lanes and lowers it
#     to VecXor{F32,F64}xN against a hoisted -0.0 constant;
#   * the sign-mask constant carries the exact IEEE sign bit (0x80000000 /
#     0x8000000000000000) and reaches the xor either as a memory operand
#     (SSE form) or through a vbroadcasts[sd] hoist (AVX2 form);
#   * the abs kernels keep the packed select form (vblendvp[sd]); the pure
#     negation kernels are load/xor/store maps without a select;
#   * CCC_DISABLE_PASSES=vectorize keeps every kernel scalar: no packed
#     width step, no ymm registers, no sign-mask broadcast hoist (the
#     assertions are not vacuous).
set -euo pipefail
CCC=${CCC:-./target/fastbuild/fastbuild/lccc}
if [ ! -x "$CCC" ]; then CCC=./target/fastbuild/lccc; fi
tmp=$(mktemp -d "${TMPDIR:-/tmp}/lccc-map-fpneg.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/k.c" <<'EOF'
float fa32[8192], fb32[8192];
double fa64[8192], fb64[8192];
__attribute__((noinline)) void k_abs32(void) {
    for (int i = 0; i < 8192; i++)
        fa32[i] = fb32[i] > 0 ? fb32[i] : -fb32[i];
}
__attribute__((noinline)) void k_neg32(void) {
    for (int i = 0; i < 8192; i++)
        fa32[i] = -fb32[i];
}
__attribute__((noinline)) void k_abs64(void) {
    for (int i = 0; i < 8192; i++)
        fa64[i] = fb64[i] > 0 ? fb64[i] : -fb64[i];
}
__attribute__((noinline)) void k_neg64(void) {
    for (int i = 0; i < 8192; i++)
        fa64[i] = -fb64[i];
}
EOF

"$CCC" -O2 -march=x86-64-v3 -S "$tmp/k.c" -o "$tmp/avx2.s"
"$CCC" -O2 -S "$tmp/k.c" -o "$tmp/sse.s"
CCC_DISABLE_PASSES=vectorize "$CCC" -O2 -march=x86-64-v3 -S "$tmp/k.c" -o "$tmp/disabled.s"

python3 - "$tmp/avx2.s" "$tmp/sse.s" "$tmp/disabled.s" <<'PY'
import re, sys

avx2, sse, disabled = (open(p, encoding="utf-8").read() for p in sys.argv[1:4])


def body(text, name):
    m = re.search(rf"(?ms)^{name}:\n(.*?)^\.size {name},", text)
    if not m:
        raise SystemExit(f"missing assembly body for {name}")
    return m.group(1)


def sign_mask_labels(text):
    """Labels whose first data word is the IEEE sign bit at 32 or 64 bits."""
    out = set()
    for m in re.finditer(r"(?ms)^(\.LC\w+):\n\s*\.quad (-?\d+)", text):
        val = int(m.group(2)) & ((1 << 64) - 1)
        if val in (0x80000000, 0x8000000000000000):
            out.add(m.group(1))
    return out


def sign_flip_present(btext, labels):
    """True when the body xors with the -0.0 sign mask.

    Three legal spellings all pin the same contract (the sign-mask constant
    is what makes the flip IEEE-exact):
      1. the xor reads the constant directly  `xorps .LCFP_0(%rip), ...`
      2. a hoist broadcast/splat feeds the xor register
         (`vbroadcastss .LCFP_0(%rip), %ymm15` / `movss`+`shufps $0, %x, %x`)
      3. the splat is copied to another register (`movdqa %xmm0, %xmm15`).
    """
    seeded = set()
    label_ref = re.compile(r"(\.LC\w+)\(%rip\)")
    reg_ops = re.compile(r"%(\w+)")
    lines = btext.splitlines()
    for line in lines:
        if any(lab in label_ref.findall(line) for lab in labels):
            seeded.update(reg_ops.findall(line))
    # Propagate through register copies / splats until fixpoint.
    changed = True
    while changed:
        changed = False
        for line in lines:
            ops = reg_ops.findall(line)
            if not ops:
                continue
            if line.lstrip().startswith(("mov", "shufps", "punpck", "unpck")) and any(
                r in seeded for r in ops
            ):
                for r in ops:
                    if r not in seeded:
                        seeded.add(r)
                        changed = True
    for line in lines:
        if not re.search(r"\bv?xorp[sd]\b", line):
            continue
        ops = reg_ops.findall(line)
        # Self-zeroing `xorps %x, %x` / `vxorps %x, %x, %x` builds the zero
        # broadcast, not a sign flip.
        if len(ops) >= 2 and len(set(ops)) == 1:
            continue
        if any(lab + "(%rip)" in line for lab in labels):
            return True
        if any(r in seeded for r in ops):
            return True
    return False


def select_form_present(b, tag):
    """Packed select: blendv where ISA has it, and/andn/or on SSE2."""
    if re.search(r"vblendvp[sd]", b):
        return True
    return bool(
        re.search(r"\bandn?ps\b", b) and re.search(r"\borps\b", b)
    )


for text, tag in ((avx2, "avx2"), (sse, "sse")):
    labels = sign_mask_labels(text)
    if not labels:
        raise SystemExit(f"{tag}: no -0.0 sign-mask constant emitted")
    for name in ("k_abs32", "k_neg32", "k_abs64", "k_neg64"):
        b = body(text, name)
        if not sign_flip_present(b, labels):
            raise SystemExit(
                f"{tag}/{name}: FP neg does not lower to xor against the "
                f"-0.0 sign mask; body:\n{b}"
            )
    # The abs kernels keep a packed select; the pure negation kernels are
    # load/xor/store maps without one.
    for name in ("k_abs32", "k_abs64"):
        b = body(text, name)
        if not select_form_present(b, tag):
            raise SystemExit(f"{tag}/{name}: missing packed select form")
    b32 = body(text, "k_abs32")
    if tag == "avx2":
        if not re.search(r"vblendvps\s+%ymm", b32):
            raise SystemExit(f"avx2/k_abs32: expected ymm blend, body:\n{b32}")
        if not re.search(r"addq\s+\$32,", body(text, "k_neg32")):
            raise SystemExit(f"avx2/k_neg32: expected 32-byte packed step")
    else:
        if re.search(r"%ymm", b32):
            raise SystemExit(f"sse/k_abs32: unexpected ymm on the SSE path")
        if not re.search(r"addq\s+\$16,", body(text, "k_neg32")):
            raise SystemExit(f"sse/k_neg32: expected 16-byte packed step")

# Kill-switch control: with the vectorizer off every kernel is scalar —
# no packed width step, no ymm registers, no sign-mask broadcast hoist.
for name in ("k_abs32", "k_neg32", "k_abs64", "k_neg64"):
    b = body(disabled, name)
    if re.search(r"%ymm", b):
        raise SystemExit(f"disabled/{name}: ymm registers with vectorize off")
    if re.search(r"vbroadcasts[sd]", b):
        raise SystemExit(f"disabled/{name}: sign-mask hoist with vectorize off")
    if re.search(r"addq\s+\$(16|32),", b):
        raise SystemExit(f"disabled/{name}: packed step with vectorize off")
print("check_map_fpneg_codegen: OK")
PY
