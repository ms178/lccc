#!/usr/bin/env bash
# Gate: select-map (`out[i] = c ? x[i] : y[i]`) codegen + semantics.
# Item #2 of docs/FOLLOWUP-2026-12-10-PR1265.md (select-of-pointer loads).
#
# Contracts enforced:
#   1. semantics: map_select_semantics.c asserts bit-exact lane behavior
#      (blend polarity, masked-load masks, nested path conjunctions).
#   2. globals/total-stream fast path: pure vblendvps merge, zero masked
#      loads, zero scalarization.
#   3. parameter arms: exactly two vmaskmovps loads + one vblendvps per
#      select-map kernel (the mask-home masked path).
#   4. min/max idiom: `a<b ? a : b` folds to vminps, `a>b ? a : b` to vmaxps.
#   5. chained select: every arm load is a masked load with its own mask.
#   6. kill switch (CCC_NO_MAP_VEC=1) keeps every kernel scalar.
set -euo pipefail

cd "$(dirname "$0")/../.."
CCC=${CCC:-$PWD/target/fastbuild/lccc-x86}
[ -x "$CCC" ] || { echo "SKIP: $CCC not built"; exit 0; }
[ "$(uname -m)" = x86_64 ] || { echo "SKIP: x86_64-only gate"; exit 0; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

fail() { echo "FAIL: $*"; exit 1; }

# ---- 1. semantics (bit-exact asserts + checksum) -------------------------
"$CCC" -O3 -march=native tests/regression/map_select_semantics.c -o "$tmp/sem" \
    2> "$tmp/cc.err" || { cat "$tmp/cc.err"; fail "compile semantics"; }
out=$("$tmp/sem") || fail "semantics asserts"
grep -q "map_select_semantics: ok" <<<"$out" || fail "semantics: $out"
echo "ok semantics bit-exact"

# ---- needle kernels -----------------------------------------------------
cat > "$tmp/k.c" << 'EOF'
float a[262144], b[262144], x[262144], y[262144], z[262144], out[262144];
__attribute__((noinline))
void k_global(void)
{
    for (int i = 0; i < 262144; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
}
__attribute__((noinline))
void k_param(const float *pa, const float *pb, const float *px,
             const float *py, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : py[i];
}
__attribute__((noinline))
void kshare_a(const float *pa, const float *pb, const float *px,
              const float *py, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? ((pa[i] > 0.0f) ? px[i] : py[i]) : py[i];
}
__attribute__((noinline))
void kshare_b(const float *pa, const float *pb, const float *px,
              const float *py, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? ((pa[i] > 0.0f) ? px[i] : py[i]) : px[i];
}
__attribute__((noinline))
void kshare_c(const float *pa, const float *pb, const float *px,
              const float *py, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : ((pa[i] > 0.0f) ? px[i] : py[i]);
}
__attribute__((noinline))
void kshare_d(const float *pa, const float *pb, const float *px,
              const float *py, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : ((pa[i] > 0.0f) ? py[i] : px[i]);
}
__attribute__((noinline))
void k_min(void)
{
    for (int i = 0; i < 262144; i++)
        out[i] = (a[i] < b[i]) ? a[i] : b[i];
}
__attribute__((noinline))
void k_max(void)
{
    for (int i = 0; i < 262144; i++)
        out[i] = (a[i] > b[i]) ? a[i] : b[i];
}
__attribute__((noinline))
void k_chain(const float *pa, const float *pb, const float *px,
             const float *py, const float *pz, float *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? ((pa[i] > 0.0f) ? px[i] : py[i]) : pz[i];
}
int main(void) { k_global(); return 0; }
EOF

"$CCC" -O3 -march=native "$tmp/k.c" -o "$tmp/k" 2> "$tmp/cc.err" \
    || { cat "$tmp/cc.err"; fail "compile kernels"; }
asm=$(objdump -d "$tmp/k")

count_op() { printf '%s\n' "$asm" | awk -v fn="<$1>:" -v op="$2" '
    /^[0-9a-f]+ / && index($0, fn) { inside = 1; next }
    inside && /^[0-9a-f]+ </ { inside = 0 }
    inside && index($0, op) { n++ }
    END { print n + 0 }'; }

# ---- 2. globals fast path: blend merge only -----------------------------
g_blend=$(count_op k_global vblendvps)
g_mask=$(count_op k_global vmaskmovps)
[ "$g_blend" -ge 1 ] || fail "k_global: missing vblendvps"
[ "$g_mask" -eq 0 ] || fail "k_global: masked loads in total-stream fast path ($g_mask vmaskmovps)"
echo "ok globals fast path (vblendvps x$g_blend, 0 masked loads)"

# ---- 3. parameter arms: two masked loads + one blend --------------------
p_mask=$(count_op k_param vmaskmovps)
p_blend=$(count_op k_param vblendvps)
[ "$p_mask" -eq 2 ] || fail "k_param: expected 2 vmaskmovps arm loads, got $p_mask"
[ "$p_blend" -ge 1 ] || fail "k_param: missing vblendvps merge"
echo "ok param arms (vmaskmovps x$p_mask + vblendvps x$p_blend)"

# ---- 4. min/max idiom folds --------------------------------------------
[ "$(count_op k_min vminps)" -ge 1 ] || fail "k_min: a<b?a:b must fold to vminps"
[ "$(count_op k_max vmaxps)" -ge 1 ] || fail "k_max: a>b?a:b must fold to vmaxps"
echo "ok min/max idiom (vminps/vmaxps)"

# ---- 5. chained select -------------------------------------------------
c_mask=$(count_op k_chain vmaskmovps)
[ "$c_mask" -ge 3 ] || fail "k_chain: expected >=3 masked arm loads, got $c_mask"
echo "ok chained select (vmaskmovps x$c_mask)"

# ---- 5b. shared-arm folds: one masked load per arm, one blendv --------
for k in kshare_a kshare_b kshare_c kshare_d; do
    n_mask=$(count_op "$k" vmaskmovps)
    n_blend=$(count_op "$k" vblendvps)
    [ "$n_mask" -eq 2 ] \
        || fail "$k: shared-arm fold must load two arms once each (got $n_mask masked loads)"
    [ "$n_blend" -eq 1 ] \
        || fail "$k: shared-arm fold must be one blendv (got $n_blend)"
done
echo "ok shared-arm folds (2 masked loads + 1 blendv each)"

# ---- 5d. fused select-mask-load: zero stack round trips ---------------
# The SelMaskLoad family keeps every intermediate in registers: the
# standalone MaskLoad,MaskLoad,Blendv triple made the first load's result
# survive the second load's scratch write through a stack home and a reload
# per iteration (the ymm0-scratch collision). Any vmovdqu in these kernels
# is a home store or a reload of one and means the fusion regressed.
for k in kshare_a kshare_b kshare_c kshare_d; do
    n_spill=$(count_op "$k" vmovdqu)
    [ "$n_spill" -eq 0 ] \
        || fail "$k: fused select-mask-load must have 0 vmovdqu homes/reloads (got $n_spill)"
done
echo "ok fused select-mask-load (0 vmovdqu per kshare kernel)"

# ---- 6. kill switch keeps everything scalar -----------------------------
CCC_NO_MAP_VEC=1 "$CCC" -O3 -march=native -mno-avx2 "$tmp/k.c" -o "$tmp/k_noavx" \
    2> "$tmp/cc.err" \
    || { cat "$tmp/cc.err"; fail "compile (kill switch)"; }
asm=$(objdump -d "$tmp/k_noavx")
[ "$(count_op k_global vblendvps)" -eq 0 ] \
    || fail "kill switch: k_global still blends"
[ "$(count_op k_param vmaskmovps)" -eq 0 ] \
    || fail "kill switch: k_param still masked-loads"
echo "ok kill switch keeps kernels scalar"

echo "PASS: map select codegen + semantics contracts"
