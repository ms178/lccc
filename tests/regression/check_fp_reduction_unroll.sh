#!/usr/bin/env bash
# Strict-FP reduction: bit-exact results, and the accumulator chain stays legal.
#
# HISTORY, because this gate used to assert the opposite and was wrong.
#
# `float sum(const float *v, int n)` specialized to a constant trip used to be
# the corpus' worst callgrind row (`reduction_vecreg`: 3.28e9 vs GCC 16.2's
# 1.72e9, ratio 1.905) and this gate was written to force a 4x unroll of the
# serial accumulator chain.  That fixed the INSTRUCTION COUNT and not the
# runtime.  Measured on this exact shape (262144 `vaddss`, 2000 repetitions,
# best-of-11 on an idle 2-core host):
#
#     4x unroll   64.79 ms
#     rolled      64.76 ms
#     GCC 16.2    64.77 ms
#
# Identical to the hundredth of a millisecond.  The reason is in the disassembly:
# both forms issue exactly one `vaddss MEM, %xmm, %xmm` per element, so both are
# load-port bound at 3 loads/cycle.  The 4x body drops the per-element cost from
# 4 instructions to ~1.75, which is what callgrind counts -- but the loop was
# never front-end bound, so the count is not time.  `reduction_vecreg` itself
# then ran 628.4 -> 453.9 ms once the unroll was REMOVED (-27.8%), because the
# unrolled body's per-clone register shuffling (`vaddss -> %xmm4 -> %xmm4 ->
# %xmm2`) costs more than the latch it saves.
#
# So the shape contract is now the reverse: a serial FP accumulator must stay
# ROLLED (one `addss` per loop-closing branch), because every clone appends to
# the same register and the dependency chain is `trip` links whatever the factor
# is.  Integer accumulators are unaffected -- a 1-cycle integer add is not the
# bottleneck and their unroll repays itself through the load port.
#
# Two contracts:
#
#  1. SHAPE (asm): the serial FP accumulator is NOT unrolled -- at most one
#     `addss`/`addsd` per loop-closing conditional branch in the body.  A 4x
#     body has four accumulates per branch and is what this rejects now.
#  2. RESULTS (runtime): bit-identical answers against a sequential reference on
#     association-sensitive payloads (1.0 / 1e8 / -1e8), every trip residue
#     modulo 8 (the divisibility guard), empty and single-iteration runtime
#     trips, and the F32 dot chain.  A reassociating or vectorizing rewrite
#     changes these bits; an unroll that assumes `trip % k == 0` drops the tail.
#
# The `-O0`/`-O1` runs pin that the transform is optional: the same answers
# must come out of the configurations that do not unroll at all, and the
# `-mno-avx`/`-march=x86-64-v3` runs pin that neither ISA level may vectorize or
# reassociate the chain.
set -euo pipefail
CCC=${LCCC_BIN:-${CCC:-target/fastbuild/lccc}}
dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/lccc-fp-reduction.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

src="$dir/fp_reduction_unroll.c"

# ── 1. Runtime results across the configuration matrix ───────────────────────
run() {
    local tag=$1
    shift
    if ! "$CCC" "$@" -o "$tmp/$tag" "$src" 2>"$tmp/$tag.err"; then
        echo "FAIL: $tag did not compile:" >&2
        cat "$tmp/$tag.err" >&2
        exit 1
    fi
    if ! "$tmp/$tag" >"$tmp/$tag.out" 2>&1; then
        echo "FAIL: $tag produced the wrong results:" >&2
        cat "$tmp/$tag.out" >&2
        exit 1
    fi
    if ! grep -q '^ok$' "$tmp/$tag.out"; then
        echo "FAIL: $tag did not report ok:" >&2
        cat "$tmp/$tag.out" >&2
        exit 1
    fi
}

run O0 -O0
run O1 -O1
run O2 -O2
run O2-noopt-attr -O2 -fno-tree-vectorize
run O3 -O3
run O2-noavx -O2 -mno-avx
run O2-v3 -O2 -march=x86-64-v3

# Every optimisation level must agree with every other one: the bits are part
# of the contract, not an artefact of one build.
for tag in O0 O1 O2 O3 O2-noavx O2-v3; do
    if ! cmp -s "$tmp/O2.out" "$tmp/$tag.out"; then
        echo "FAIL: -O2 and $tag disagree:" >&2
        diff "$tmp/O2.out" "$tmp/$tag.out" >&2 || true
        exit 1
    fi
done

# ── 2. Codegen shape at -O2 (the level the benchmark corpus builds at) ───────
"$CCC" -O2 -S "$src" -o "$tmp/O2.s"

python3 - "$tmp/O2.s" <<'PY'
import re
import sys

text = open(sys.argv[1], encoding="utf-8").read()

# Object-file symbol markers delimit the bodies reliably across the .s layout
# the backend emits (`.type f, @function` … `.size f, .-f`).
def body(name):
    m = re.search(rf"(?ms)^{re.escape(name)}:\n(.*?)^\.size {re.escape(name)},", text)
    if not m:
        raise SystemExit(f"missing assembly body for {name}")
    return m.group(1)

CASES = {
    # name: accumulating mnemonic
    "sum_lit_f32": "addss",
    "sum_lit_f64": "addsd",
    "dot_lit": "addss",
    "sum_once_f32": "addss",
}
for name, acc in CASES.items():
    b = body(name)
    n_acc = len(re.findall(rf"\b{acc}\b", b))
    # Loop-closing conditional branches inside the body: a rolled serial chain
    # has one accumulate per branch; a 4x body has four and is rejected here.
    n_branch = len(re.findall(r"\bj[a-z]+\b", b))
    if n_acc == 0:
        raise SystemExit(f"{name}: no {acc} at all -- the reduction vanished")
    if n_acc > n_branch:
        raise SystemExit(
            f"{name}: {n_acc} {acc} against {n_branch} branches — the serial "
            f"accumulator must stay rolled (one accumulate per branch); "
            f"unrolling it measured identical to the rolled form and 27.8% "
            f"slower on reduction_vecreg"
        )
    # No packed FP operation: the transform must not vectorize the chain.
    if re.search(r"\b(?:addps|addpd|mulps|mulpd|vfmadd|haddps|haddpd)\b", b):
        raise SystemExit(f"{name}: reduction was reassociated into a packed add")
    # No multiply-add contraction snuck in either.
    if re.search(r"\bvfmadd\d*\b", b):
        raise SystemExit(f"{name}: FMA contraction in a strict-FP reduction")

print("fp reduction unroll shape OK")
PY

echo "fp reduction unroll: PASS"
