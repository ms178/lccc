#!/usr/bin/env bash
# Lock in the guarded-store map (hardware masked stores) codegen contract:
# `if (c[i]) dst[i] = v[i]` widens to the lane-masked memory form
# (`vmaskmovps/pd`, `vpmaskmovd/q`) — never to a widened store (merge
# load-back). Runtime and non-divisible trips use quotient+tail; unsupported
# integer widths (e.g. I64 compare, byte/word masked stores) fail closed.
#
# Contract under test (see src/passes/vectorize.rs, MapPattern::guard and
# src/ir/intrinsics.rs MaskLoad*/MaskStore*):
#   * k32/k64/ki32/kand carry masked stores of the matching width; their
#     sized global source streams are proven total and may load plainly;
#   * kro/kdyn/kodd/kro_dyn pin the masked load+store pair for unknown or
#     incompletely sized sources (AVX1 ps/pd, AVX2 d/q at 256 bits);
#   * the scalar per-element compare+branch diamond is GONE from those
#     kernels (the guard is a packed compare producing the mask);
#   * kdyn (runtime trip) and kodd (8193 = not width-divisible) carry the
#     masked pair through quotient+tail; ki8 (no AVX2 byte-granular masked
#     store) and ki64 (no AVX2 packed compare) stay scalar (fail closed);
#   * CCC_DISABLE_PASSES=vectorize keeps every kernel scalar (the
#     assertions are not vacuous).
set -euo pipefail
CCC=${CCC:-./target/fastbuild/fastbuild/lccc}
if [ ! -x "$CCC" ]; then CCC=./target/fastbuild/lccc; fi
tmp=$(mktemp -d "${TMPDIR:-/tmp}/lccc-map-condstore.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/k.c" <<'KCEOF'
float fa[8192], fb[8192], fc[8192];
double da[8192], db[8192], dc[8192];
int ia[8192], ib[8192], ic[8192];
long la[8192], lb[8192], lc[8192];
unsigned char ba[8192], bb[8192], bc[8192];
__attribute__((noinline)) void k32(void) {
    for (int i = 0; i < 8192; i++)
        if (fb[i] > 0) fa[i] = fc[i];
}
__attribute__((noinline)) void k64(void) {
    for (int i = 0; i < 8192; i++)
        if (db[i] > 0) da[i] = dc[i];
}
__attribute__((noinline)) void ki32(void) {
    for (int i = 0; i < 8192; i++)
        if (ib[i] > 0) ia[i] = ic[i];
}
__attribute__((noinline)) void ki64(void) {
    for (int i = 0; i < 8192; i++)
        if (lb[i] > 0) la[i] = lc[i];
}
__attribute__((noinline)) void kand(void) {
    for (int i = 0; i < 8192; i++)
        if (fb[i] > 0 && fc[i] > 0) fa[i] = fb[i] + fc[i];
}
__attribute__((noinline)) void kdyn(int n) {
    for (int i = 0; i < n; i++)
        if (fb[i] > 0) fa[i] = fc[i];
}
__attribute__((noinline)) void kro_dyn(float *dst, const float *src,
                                       const float *cond, int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0) dst[i] = src[i];
}
__attribute__((noinline)) void kodd(float *restrict dst,
                                     const float *restrict src,
                                     const float *restrict cond) {
    /* Parameter streams avoid the old out-of-bounds fixture: the constant
       trip is 8193, so callers must provide at least 8193 elements. */
    for (int i = 0; i < 8193; i++)
        if (cond[i] > 0) dst[i] = src[i];
}
__attribute__((noinline)) void kro(float *restrict dst,
                                   const float *restrict src,
                                   const float *restrict cond) {
    for (int i = 0; i < 8192; i++)
        if (cond[i] > 0) dst[i] = src[i];
}
__attribute__((noinline)) void ki8(void) {
    for (int i = 0; i < 8192; i++)
        if (bb[i] > 0) ba[i] = bc[i];
}
KCEOF

fail=0

"$CCC" -O2 -mavx2 -mfma -c "$tmp/k.c" -o "$tmp/vec.o" 2>"$tmp/cc.err" || {
    echo "FAIL: compile"; cat "$tmp/cc.err"; exit 1;
}

# SIZED-GLOBAL kernels: the source objects provably cover the whole trip
# (ModuleSymbolFacts::global_min_bytes >= trip*elem), so the VALUE loads run
# plain (the gcc/clang provably-non-faulting rule) and only the STORE is
# masked — one masked memory op per kernel.
for kt in k32:vmaskmovps k64:vmaskmovpd ki32:vpmaskmovd kand:vmaskmovps; do
    k=${kt%%:*}
    op=${kt##*:}
    n=$(objdump -d --disassemble="$k" "$tmp/vec.o" | grep -c "$op" || true)
    if [ "$n" -lt 1 ]; then
        echo "FAIL: $k must carry the masked STORE ($op), found $n"
        fail=1
    else
        echo "ok $k $op x$n"
    fi
done

# Fused guarded-store window (SelMaskStore*): the guard mask and the value
# live in REGISTERS across the compare/load/store. The pre-fusion sequence
# published the mask through the one-entry deferred-store window and the
# store reloaded it from its stack home every iteration (a measured 2.4x
# round trip against gcc-16's register form) — no vector instruction in
# these kernels may carry a frame-operand memory access.
#
# Scope: kernels whose guarded value is a bare stream load (the fused
# window's coverage — the canonical condstore shape). kand's value is a
# whole expression (an add of two streams), whose intermediates still flow
# through homes on the generic path; that window is a documented follow-up,
# not part of this fusion.
for k in k32 k64 ki32 kro kdyn kodd kro_dyn; do
    n=$(objdump -d --disassemble="$k" "$tmp/vec.o" | grep -cE "vmov[a-z]* .*[(](%rsp|%rbp)[)]" || true)
    if [ "$n" -ne 0 ]; then
        echo "FAIL: $k carries $n frame round trips (fused window must be spill-free)"
        fail=1
    else
        echo "ok $k zero frame round trips"
    fi
done

# UNKNOWN-POINTER kernel (restrict params, no size proof): the value loads
# stay lane-masked (MaskLoad: masked-off lanes read no memory), so kro must
# carry the masked load AND store.
n=$(objdump -d --disassemble=kro "$tmp/vec.o" | grep -c "vmaskmovps" || true)
if [ "$n" -lt 2 ]; then
    echo "FAIL: kro must carry a masked load AND store (vmaskmovps), found $n"
    fail=1
else
    echo "ok kro vmaskmovps x$n (load+store)"
fi

scalar_32=$(objdump -d --disassemble=k32 "$tmp/vec.o" | grep -c "comiss" || true)
if [ "$scalar_32" -ne 0 ]; then
    echo "FAIL: k32 still carries a scalar compare loop ($scalar_32 comiss)"
    fail=1
else
    echo "ok k32 no scalar compare loop"
fi

# ki64 is a DOCUMENTED decline: AVX2 has no packed 64-bit lane
# compare for the guard (`vpcmpq` is AVX-512VL), so the guarded I64 map
# stays scalar exactly like the out-of-admission shapes below.  ki8 has no
# byte-granular masked store.  kdyn (runtime trip) and kodd (8193 = not
# width-divisible) VECTORIZE through the quotient+tail admission: the
# vector body runs floor(n/W)*W elements under the hardware masks and the
# scalar mirror resumes the remainder with the guarded shape.
for k in ki8 ki64; do
    n=$(objdump -d --disassemble="$k" "$tmp/vec.o" | grep -c "vmaskmov\|vpmaskmov" || true)
    if [ "$n" -ne 0 ]; then
        echo "FAIL: $k must stay scalar (no masked memory op), found $n"
        fail=1
    else
        echo "ok $k stays scalar"
    fi
done
for kt in kdyn:vmaskmovps kodd:vmaskmovps kro_dyn:vmaskmovps; do
    k=${kt%%:*}
    op=${kt##*:}
    n=$(objdump -d --disassemble="$k" "$tmp/vec.o" | grep -c "$op" || true)
    if [ "$n" -lt 2 ]; then
        echo "FAIL: $k must carry the masked load+store pair ($op), found $n"
        fail=1
    else
        echo "ok $k $op x$n (quotient+tail)"
    fi
done
# Compare memfold (VLFOLD): the guard stream load folds into the packed
# compare's r/m operand (gcc's `vcmpltps cc(%rax)` shape) — k32's guard
# compare must carry a MEMORY operand, not a register-register form with a
# separate vmovups load in front.  (objdump canonicalises the immediate
# forms to predicate aliases — vcmpltps (mem) not vcmpps $0x1, (mem) — so
# accept both spellings.)
n=$(objdump -d --disassemble=k32 "$tmp/vec.o" | grep -cE "vcmp[a-z]* +(\$0x[0-9a-f]+,)? *[(]" || true)
if [ "$n" -lt 1 ]; then
    echo "FAIL: k32 guard compare lacks the memory-operand fold"
    fail=1
else
    echo "ok k32 compare memfold ($n)"
fi

# kdyn's vector body must carry the floor-division prologue (the quotient
# the scalar mirror resumes after), not a scalar compare loop.  (objdump
# prints the AT&T forms without the l-suffix: sar/and/shr, not sarl/….)
n=$(objdump -d --disassemble=kdyn "$tmp/vec.o" | grep -cE "(^|[[:space:]])(sar|shr|and)[[:space:]]" || true)
if [ "$n" -lt 1 ]; then
    echo "FAIL: kdyn lacks the floor-division quotient prologue"
    fail=1
else
    echo "ok kdyn quotient prologue"
fi

CCC_DISABLE_PASSES=vectorize "$CCC" -O2 -mavx2 -mfma -c "$tmp/k.c" -o "$tmp/scalar.o" 2>"$tmp/cc2.err" || {
    echo "FAIL: compile (kill switch)"; cat "$tmp/cc2.err"; exit 1;
}
n=$(objdump -d "$tmp/scalar.o" | grep -c "vmaskmov\|vpmaskmov" || true)
if [ "$n" -ne 0 ]; then
    echo "FAIL: CCC_DISABLE_PASSES=vectorize still emits masked stores ($n)"
    fail=1
else
    echo "ok kill switch keeps kernels scalar"
fi

if [ "$fail" -ne 0 ]; then
    echo "check_map_condstore_codegen: FAILED"
    exit 1
fi
echo "check_map_condstore_codegen: ok"
