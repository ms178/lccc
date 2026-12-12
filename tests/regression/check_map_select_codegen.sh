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
__attribute__((noinline))
void k_chain_u32(const unsigned *pa, const unsigned *pb, const unsigned *px,
                 const unsigned *py, const unsigned *pz, unsigned *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? ((pa[i] > 0u) ? px[i] : py[i]) : pz[i];
}
double da[262144], db[262144], dx[262144], dy[262144], dout[262144];
int ia[262144], ib[262144], ix[262144], iy[262144], iout[262144];
unsigned ua[262144], ub[262144], ux[262144], uy[262144], uout[262144];
__attribute__((noinline))
void ksel_f64(const double *pa, const double *pb, const double *px,
              const double *py, double *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : py[i];
}
__attribute__((noinline))
void ksel_i32(const int *pa, const int *pb, const int *px,
              const int *py, int *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : py[i];
}
__attribute__((noinline))
void ksel_u32(const unsigned *pa, const unsigned *pb, const unsigned *px,
              const unsigned *py, unsigned *po, int n)
{
    for (int i = 0; i < n; i++)
        po[i] = (pa[i] < pb[i]) ? px[i] : py[i];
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

# Stack round trips: vector memory ops with a frame-register operand. The
# output store of the integer lane families is itself a `vmovdqu` to the
# destination array, so counting the mnemonic alone would flag the loop's
# own store; only frame-form operands (a home store or its reload) are the
# ymm0-scratch collision signature.
count_spill() { printf '%s\n' "$asm" | awk -v fn="<$1>:" '
    /^[0-9a-f]+ / && index($0, fn) { inside = 1; next }
    inside && /^[0-9a-f]+ </ { inside = 0 }
    inside && index($0, "vmov") && (index($0, "(%rsp)") || index($0, "(%rbp)")) { n++ }
    END { print n + 0 }'; }

# Stack-backed vector reloads (memory source into an XMM/YMM/ZMM register).
# A destination-home store can be intentional; this narrower counter pins
# that a predicate parked across a compare is not reloaded from an unwritten
# home after the compare invalidates scratch-only peepholes.
count_frame_vector_load() { printf '%s\n' "$asm" | awk -v fn="<$1>:" '
    /^[0-9a-f]+ / && index($0, fn) { inside = 1; next }
    inside && /^[0-9a-f]+ </ { inside = 0 }
    inside && index($0, "vmov") && (index($0, "(%rsp)") || index($0, "(%rbp)")) && $0 ~ /[)], *%[xyz]mm/ { n++ }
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
for k in k_param kshare_a kshare_b kshare_c kshare_d; do
    n_spill=$(count_spill "$k")
    [ "$n_spill" -eq 0 ] \
        || fail "$k: fused select-mask-load must have 0 stack round trips (got $n_spill)"
done
# The condition is a canonical 0/all-ones compare mask. Ordered self-equality
# returns its complement directly; do not regress to materializing all-ones
# and XORing the mask (two vector instructions instead of one).
[ "$(count_op k_param vcmpeqps)" -eq 1 ] \
    || fail "k_param: expected one self-compare to invert its F32 mask"
[ "$(count_op k_param vpcmpeqd)" -eq 0 ] \
    || fail "k_param: redundant all-ones compare in the fused F32 mask path"
echo "ok fused select-mask-load (0 stack round trips, one-instruction mask inversion)"

# ---- 5e. nested three-arm select fusion -------------------------------
# c1 ? (c2 ? x : y) : z has three disjoint path masks. Its single fused op
# uses three masked reads plus two bitwise ORs. No per-arm load result or
# blend value is homed; only the current predicate/result bookkeeping remains.
c3_mask=$(count_op k_chain vmaskmovps)
c3_or=$(count_op k_chain vpor)
[ "$c3_mask" -eq 3 ] || fail "k_chain: expected 3 masked loads, got $c3_mask"
[ "$c3_or" -eq 2 ] || fail "k_chain: expected 2 OR merges, got $c3_or"
# The outer predicate is parked in a free YMM bank across the second compare;
# the inner predicate is consumed from its deferred register, and the fused
# result flows directly into VecStoreF32x8. No vector value should round-trip
# through a frame slot in this loop.
c3_spill=$(count_spill k_chain)
[ "$c3_spill" -eq 0 ] \
    || fail "k_chain: expected 0 predicate/result frame moves, got $c3_spill"
[ "$(count_op k_chain vcmpeqps)" -eq 1 ] \
    || fail "k_chain: expected one self-compare to invert the outer F32 mask"
[ "$(count_op k_chain vpcmpeqd)" -eq 0 ] \
    || fail "k_chain: redundant all-ones compare in the fused F32 mask path"
echo "ok nested three-arm select (3 masked loads + 2 ORs, 0 frame moves, one-instruction mask inversion)"

# ---- 5e2. unsigned nested select retains its parked outer predicate -----
# The unsigned comparison is emitted through the integer-compare path. Keep
# the first compare's YMM home live across the second compare: dropping its
# register claim used to reload an uninitialized stack home, selecting z for
# every lane whose outer predicate was true.
u32_mask=$(count_op k_chain_u32 vpmaskmovd)
u32_or=$(count_op k_chain_u32 vpor)
[ "$u32_mask" -eq 3 ] || fail "k_chain_u32: expected 3 masked loads, got $u32_mask"
[ "$u32_or" -eq 2 ] || fail "k_chain_u32: expected 2 OR merges, got $u32_or"
[ "$(count_frame_vector_load k_chain_u32)" -eq 0 ] \
    || fail "k_chain_u32: reloaded a vector value from an unwritten frame home"
[ "$(count_op k_chain_u32 vcmpeqps)" -eq 1 ] \
    || fail "k_chain_u32: expected one width-matched outer-mask inversion"
echo "ok unsigned nested select (3 masked loads + 2 ORs, no frame predicate reload)"

# ---- 5f. AVX1 must take the scalar masked-map fallback ---------------
# The three-way emitter uses 256-bit integer path-mask logic. Compile with
# AVX1 but explicitly without AVX2, then pin that the nested pointer kernel
# contains no masked map loads or YMM integer path-mask operations.
"$CCC" -O3 -march=x86-64 -mavx -mno-avx2 "$tmp/k.c" -o "$tmp/k_avx1" \
    2> "$tmp/cc.err" || { cat "$tmp/cc.err"; fail "compile AVX1 fallback"; }
native_asm=$asm
asm=$(objdump -d "$tmp/k_avx1")
for op in vmaskmovps vpmaskmovd vpmaskmovq vpand vpandn vpor vpcmpeqd; do
    [ "$(count_op k_chain "$op")" -eq 0 ] \
        || fail "AVX1 k_chain emitted AVX2/masked-map op $op"
done
asm=$native_asm
echo "ok AVX1 target keeps nested masked-map kernel on scalar fallback"

# ---- 5g. fused width matrix: one op family per lane width -------------
# F64 lanes fuse to vmaskmovpd + vblendvpd (qword sign bit), I32/U32 to
# vpmaskmovd + vblendvps (dword sign bit); each is the exact hardware form
# of the arms' [(M,1)] / [(M,0)] path masks with zero stack round trips.
f_mask=$(count_op ksel_f64 vmaskmovpd)
f_blend=$(count_op ksel_f64 vblendvpd)
[ "$f_mask" -eq 2 ] || fail "ksel_f64: expected 2 vmaskmovpd arm loads, got $f_mask"
[ "$f_blend" -ge 1 ] || fail "ksel_f64: missing vblendvpd merge"
[ "$(count_spill ksel_f64)" -eq 0 ] || fail "ksel_f64: fused path spilled"
[ "$(count_op ksel_f64 vcmpeqpd)" -eq 1 ] \
    || fail "ksel_f64: expected one qword self-compare to invert its mask"
for k in ksel_i32 ksel_u32; do
    n_mask=$(count_op "$k" vpmaskmovd)
    n_blend=$(count_op "$k" vblendvps)
    [ "$n_mask" -eq 2 ] || fail "$k: expected 2 vpmaskmovd arm loads, got $n_mask"
    [ "$n_blend" -ge 1 ] || fail "$k: missing vblendvps merge"
    [ "$(count_spill "$k")" -eq 0 ] || fail "$k: fused path spilled"
    [ "$(count_op "$k" vcmpeqps)" -eq 1 ] \
        || fail "$k: expected one dword self-compare to invert its mask"
done
echo "ok fused width matrix (Pd256/D256 mask loads and one-instruction inversions)"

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
