#!/usr/bin/env bash
# Asm-level pins for the narrow-compare fold's SF/OF flag-law window
# (fold_narrow_load_imm_compare).
#
# The fold `movzbl SLOT, %R; cmpl $I, %R` -> `cmpb $I, SLOT` preserves ZF
# and CF only.  The flag-reader window must therefore
#   (a) REFUSE the fold when any flags reader in the window is an
#       SF/OF consumer (signed orderings jl/jg/jle/jge, sets/setl/setg/
#       setle/setge, js/jns) — the historical `setg`-after-fold miscompile
#       (u8 c > 50 with c = 200 returned 0), including a dangerous reader
#       BEHIND a safe one (`cmp; jb X; jg Y`);
#   (b) still APPLY the fold for ZF/CF readers (je/jne, jb/jbe/ja/jae +
#       setcc twins) — so the window does not over-reject the shape the
#       fold exists for.
#
# The execution-level semantics live in
# tests/regression/i686_narrow_cmp_flag_law.c; this gate pins the emitted
# shapes so a "fix" that deletes the fold entirely (safe but slow) or a
# window that is too narrow (fast but wrong) both fail here.
#
# Usage:
#   tests/regression/check_narrow_cmp_flag_law.sh
# Environment:
#   LCCC  compiler to test (default: target/fastbuild/lccc)
set -uo pipefail

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$repo_root"

LCCC=${LCCC:-${CCC:-target/fastbuild/lccc}}
[[ "$LCCC" == /* ]] || LCCC="$repo_root/$LCCC"

workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }
pass() { echo "ok: $*"; }

cat > "$workdir/src.c" <<'EOF'
typedef unsigned int uint32_t;
typedef unsigned char uint8_t;
__attribute__((noinline)) uint32_t sgt(uint32_t c) { return (uint8_t)c > 50; }
__attribute__((noinline)) uint32_t ult(uint32_t c) { return (uint8_t)c < 50u; }
__attribute__((noinline)) uint32_t seq(uint32_t c) { return (uint8_t)c == 50; }
EOF

"$LCCC" -m32 -Os -mregparm=3 -fno-pic -S -o "$workdir/out.s" "$workdir/src.c" \
    || fail "lccc failed to compile the probe"

sgt_body=$(awk '/^sgt:/,/^$/' "$workdir/out.s" | sed -n '1,40p')
ult_body=$(awk '/^ult:/,/^$/' "$workdir/out.s" | sed -n '1,40p')
seq_body=$(awk '/^seq:/,/^$/' "$workdir/out.s" | sed -n '1,40p')

[[ -n "$sgt_body" ]] || fail "no sgt body in the asm"
[[ -n "$ult_body" ]] || fail "no ult body in the asm"
[[ -n "$seq_body" ]] || fail "no seq body in the asm"

# (a) THE FLAG LAW, stated as the invariant rather than as a shape.
#
# The unsafe rewrite is "narrow the width and KEEP the signed condition code":
# `cmpl $50, %eax ; setg %al` -> `cmpb $50, %al ; setg %al` is wrong at c = 200
# (wide: 200 > 50 true; narrow: 0x96 has SF=1, so setg is 0).  That is what the
# backend peephole `fold_narrow_load_imm_compare` used to do, and what this
# gate was written to prevent.
#
# The IR rule in `passes::narrow` narrows the width AND moves the predicate:
# `Sgt(zext c, 50)` becomes `Ugt(c, 50)`, because both operands of the wide
# compare are non-negative so signed and unsigned order agree, and both fit the
# narrow ring so the truncation is exact.  That emits `cmpb $50, %al ; seta`,
# which is correct at every c -- verified exhaustively, including the c = 200
# probe, by tests/regression/i686_narrow_cmp_flag_law.c.
#
# So the invariant this gate must pin is: a `cmpb` may only feed an UNSIGNED
# condition code.  A `cmpb` feeding setg/setl/setge/setle/jg/jl/jge/jle (or
# js/jns) is the miscompile, whichever pass produced it.
check_narrow_readers() {
    local name=$1 body=$2
    grep -q "cmpb \$50" <<<"$body" || return 0
    if grep -qE "\b(set|j)(g|l|ge|le|s|ns)\b" <<<"$body"; then
        fail "$name: narrow compare feeds a SIGNED condition code (the setg miscompile):
$body"
    fi
    return 0
}
check_narrow_readers sgt "$sgt_body"
check_narrow_readers ult "$ult_body"
check_narrow_readers seq "$seq_body"

# sgt must reach a correct verdict by one of the two sound routes: either it
# kept the wide compare and its signed reader, or it narrowed AND switched to
# the unsigned reader.  Anything else means it lost the comparison entirely.
if grep -q "cmpl \$50" <<<"$sgt_body" && grep -qE "\bsetg\b" <<<"$sgt_body"; then
    pass "sgt keeps the wide compare with its signed reader"
elif grep -q "cmpb \$50" <<<"$sgt_body" && grep -qE "\bseta\b" <<<"$sgt_body"; then
    pass "sgt narrows with the unsigned reader (predicate moved with the width)"
else
    fail "sgt has neither sound shape:
$sgt_body"
fi

# (b) the CF-safe reader must still fold to the narrow form.
grep -q "cmpb \$50" <<<"$ult_body" \
    || fail "ult (jb reader) was NOT folded — the window over-rejects:
$ult_body"
pass "CF-safe reader still folds (cmpb present in ult)"

# (b2) the ZF-safe reader must still fold.
grep -q "cmpb \$50" <<<"$seq_body" \
    || fail "seq (je reader) was NOT folded — the window over-rejects:
$seq_body"
pass "ZF-safe reader still folds (cmpb present in seq)"

# (c) the BACKEND peephole's kill switch must still disable ITS fold.  That
# fold is the one the flag law was written for: it narrows the load-immediate
# compare and leaves the reader alone, so switching it off must not change the
# signed-ordering shape into anything unsafe.  The IR-level narrowing is a
# different pass with a different (predicate-moving) rule and is not what this
# switch controls, so the assertion is on the flag law, not on "no cmpb".
CCC_NO_NARROW_CMP_FOLD=1 "$LCCC" -m32 -Os -mregparm=3 -fno-pic -S \
    -o "$workdir/out_killed.s" "$workdir/src.c" \
    || fail "lccc (kill switch) failed to compile the probe"
ult_killed=$(awk '/^ult:/,/^$/' "$workdir/out_killed.s" | sed -n '1,40p')
check_narrow_readers ult "$ult_killed"
grep -q "movzbl" <<<"$ult_killed" \
    || fail "kill switch output lost the zero-extend load:
$ult_killed"
pass "kill switch output keeps the flag law and the zero-extend load"

echo "PASS: check_narrow_cmp_flag_law"
