#!/usr/bin/env bash
# Single-bit selection: `x | 1 << n`, `x & ~(1 << n)`, `x ^ 1 << n`,
# `(x & 1 << n) != 0`.
#
#   x | (1u << n)          is   bts      set bit n
#   x & ~(1u << n)         is   btr      clear bit n
#   x ^ (1u << n)          is   btc      toggle bit n
#   (x & (1u << n)) != 0   is   bt       test bit n
#
# Portable C spells these four everywhere (bitmaps, atomics masks, allocator
# free lists, `1u << (n & 31)` in hash tables).  Spelled out they cost a
# materialized constant, a variable shift pinned to `%cl` and the logic op;
# both oracles emit one instruction for the set/clear/toggle and two for the
# test, and LCCC emitted 6, 8, 6 and 7 where they emit 3, 3, 3 and 4.
#
# The IR gained `BitSet`, `BitClear` and `BitToggle` (the existing `BitTest`
# covers the test) and `bit_idioms` creates them from those shapes.  The
# toggle came a round later than the other three: `btc` is the one mnemonic of
# the family x86 has that the first round did not lower.  This gate pins six
# things, because an instruction-count win that changes answers is worthless:
#
#   1. every folded shape selects the bit instruction at 32 and 64 bits, with
#      the constant folded away (the shift and the complement are gone),
#   2. the controls keep their exact counts in both builds: a two-bit mask
#      (`3u << n`, under both `|` and `^`), a mask compared against a
#      non-zero constant, and a shift whose result is used twice,
#   3. the equality direction, `(x & 1 << n) == 0`, selects `bt; setnc`: the
#      carry flag IS the bit, so its complement is one `setnc` and the fold
#      saves the shift, the mask and the compare exactly as for `!= 0`,
#   4. `CCC_NO_BIT_SELECT=1` brings every folded shape back to its pinned
#      count and removes every bit mnemonic, which is what proves the
#      assertions above belong to this fold and not to some other rule,
#   5. the other backends never get *longer*: for i686, AArch64 and RISC-V the
#      whole probe corpus is compiled twice (knob off/on) and every function
#      must stay the same length or shrink -- and the native mnemonics appear
#      where the ISA has them (`btsl`/`btrl` on i686, `bic` on AArch64),
#   6. -O0, -O1, -O2, -O3, -Os, the kill switch and GCC agree bit for bit on a
#      checksum over every width, both edges and 64-bit operands,
#   8. the range-gated same-width Cast fold keeps `loop_count`'s U32 induction
#      in 32 bits (16 instructions); `CCC_SIMPLIFY_SKIP=cast_sign_range`
#      restores the conservative U64 induction (17 instructions).  LCCC,
#      GCC 16.2 and Clang 23.1.5 must all produce the same runtime checksum.
#      The proof is in check_same_width_cast_range.py's induction section.
#
#   7. the Chromium/Firefox-derived consumers of the test fold to the shapes
#      Clang 23.1.5 / GCC 16.2 emit or better: test-and-modify of one word
#      (`bt` + `btr`/`bts`, one load and one store), the branch forms
#      (`bt; jnc`, the negated `bt; jc`, the conditional sibling call
#      `bt; jb hit@PLT`), the guarded set and the conditional clear (one
#      `bts`/`btr`: the guard is implied), the MSB-first byte map, and the
#      carry consumers (`bt; adc $0` / `bt; sbb $0` instead of a shift, a
#      mask and an add -- `CCC_NO_BT_ADC_FUSION=1` restores the long form),
#      while a sign-extended mask (`long & (1 << d)`, where bit 31 is not a
#      one-bit test) keeps its shape.
set -euo pipefail
CCC=${LCCC_BIN:-${CCC:-target/fastbuild/lccc}}
bindir=$(CDPATH= cd -- "$(dirname -- "$CCC")" && pwd)
tmp=${TMPDIR:-/tmp}/lccc-bit-select.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat > "$tmp/shapes.c" <<'C'
typedef unsigned u32;
typedef unsigned long u64;

u32 bset32(u32 x, u32 n)     { return x | (1u << n); }
u64 bset64(u64 x, u64 n)     { return x | (1ul << n); }
u32 bset_masked(u32 x, u32 n) { return x | (1u << (n & 31)); }
u32 bclr32(u32 x, u32 n)     { return x & ~(1u << n); }
u64 bclr64(u64 x, u64 n)     { return x & ~(1ul << n); }
int btest32(u32 x, u32 n)    { return (x & (1u << n)) != 0; }
int btest64(u64 x, u64 n)    { return (x & (1ul << n)) != 0; }
u32 btog32(u32 x, u32 n)     { return x ^ (1u << n); }
u64 btog64(u64 x, u64 n)     { return x ^ (1ul << n); }
/* The toggle's involution: `(x ^ m) ^ m` is `x`, and folding both XORs
   without noticing that would turn a 2-instruction identity into two
   `btc`s, which is exactly the pessimisation this row pins. */
u32 btog_twice(u32 x, u32 n) { return x ^ (1u << n) ^ (1u << n); }

/* Shared one-hot mask: on x86 every reader is a bit-family operation, so the
   whole group can drop the materialized mask.  The escaping control keeps the
   mask live and must refuse the group. */
u32 shared_set_tog_test(u32 x, u32 n, u32 *out) {
    u32 m = 1u << n;
    *out = x | m;
    return (x ^ m) + ((x & m) != 0);
}
u32 shared_four(u32 x, u32 n, u32 *out) {
    u32 m = 1u << n;
    out[0] = x | m;
    out[1] = x & ~m;
    out[2] = x ^ m;
    return (x & m) != 0;
}
u32 shared_escape(u32 x, u32 n, u32 *out) {
    u32 m = 1u << n;
    *out = m;
    return (x | m) + (x ^ m);
}
u64 shared64(u64 x, u64 n, u64 *out) {
    u64 m = 1ull << n;
    out[0] = x | m;
    out[1] = x & ~m;
    return (x ^ m) + ((x & m) != 0);
}

/* Controls: none of these is a single-bit operation on the base. */
u32 keep_two(u32 x, u32 n)   { return x & (3u << n); }
u32 keep_xor_two(u32 x, u32 n) { return x ^ (3u << n); }
u32 keep_xor_not(u32 x, u32 n) { return x ^ ~(1u << n); }
u32 keep_shl(u32 x, u32 n)   { return (x << n) | x; }
int keep_eq4(u32 x, u32 n)   { return (x & (1u << n)) == 4; }
int btest32z(u32 x, u32 n)   { return (x & (1u << n)) == 0; }
/* Control: a bit set whose base comes from memory, not a parameter. */
u32 set_from_mem(u32 *p, u32 n) { u32 v = *p; v |= 1u << n; return v; }
C

"$CCC" -O2 -S "$tmp/shapes.c" -o "$tmp/on.s"
CCC_NO_BIT_SELECT=1 "$CCC" -O2 -S "$tmp/shapes.c" -o "$tmp/off.s"
# The complemented-mask XOR is not a bit-select idiom.  This extra build is
# the provenance control for the new 8 -> 6 count below: it disables both the
# bit-select fold and the independent late copy-in-place peephole.
CCC_NO_BIT_SELECT=1 CCC_PEEPHOLE_SKIP=copy_in_place \
    "$CCC" -O2 -S "$tmp/shapes.c" -o "$tmp/off-no-copy-in-place.s"

fn_body() { # $1 = asm file, $2 = label; body between the label and the return
    sed -n "/^$2:/,/^[[:space:]]*\(ret\|retq\|ldp x29, x30\)/p" "$1"
}
count() { # $1 = asm file, $2 = label
    fn_body "$1" "$2" | grep -c -e '^[[:space:]]\+[a-z]' || true
}
body() { fn_body "$1" "$2"; }
expect() { # $1 = label, $2 = expected count, $3 = build
    local n
    n=$(count "$tmp/$3" "$1")
    if [ "$n" -ne "$2" ]; then
        echo "$1 costs $n instructions in $3, expected $2:" >&2
        body "$tmp/$3" "$1" >&2
        exit 1
    fi
}
want() { # $1 = build, $2 = label, $3 = pattern
    if ! grep -Eq -- "$3" <<<"$(body "$tmp/$1" "$2")"; then
        echo "$2 in $1 has no '$3':" >&2
        body "$tmp/$1" "$2" >&2
        exit 1
    fi
}
refuse() { # $1 = build, $2 = label, $3 = pattern, $4 = message
    if grep -Eq -- "$3" <<<"$(body "$tmp/$1" "$2")"; then
        echo "$4: $2 in $1 still contains '$3':" >&2
        body "$tmp/$1" "$2" >&2
        exit 1
    fi
}

# ── 1. The folded shapes select the bit instruction, nothing else ──────────
expect bset32 3 on.s
expect bset64 3 on.s
# `bts` reduces the index modulo the operand width, so `n & 31` is free.
expect bset_masked 3 on.s
refuse on.s bset_masked 'and[lq][[:space:]]' "the index mask must be dead"
expect bclr32 3 on.s
expect bclr64 3 on.s
expect btest32 4 on.s
expect btest64 4 on.s
expect btog32 3 on.s
expect btog64 3 on.s
# The involution stays an identity instead of becoming two bit instructions.
expect btog_twice 2 on.s
expect btog_twice 2 off.s
refuse on.s btog_twice 'btc' "(x ^ 1 << n) ^ (1 << n) must cancel"
want on.s bset32 'bts[lq][[:space:]]'
want on.s bset64 'bts[lq][[:space:]]'
want on.s bclr32 'btr[lq][[:space:]]'
want on.s bclr64 'btr[lq][[:space:]]'
want on.s btest32 'bt[lq][[:space:]]'
want on.s btest64 'bt[lq][[:space:]]'
want on.s btog32 'btc[lq][[:space:]]'
want on.s btog64 'btc[lq][[:space:]]'
# The producers are gone, not merely shadowed by the bit instruction.
refuse on.s bset32 'sh[lq][[:space:]]' "the constant shift must be dead"
refuse on.s bclr32 'sh[lq][[:space:]]' "the constant shift must be dead"
refuse on.s bclr32 'not[lq][[:space:]]' "the complement must be dead"
refuse on.s btest32 'sh[lq][[:space:]]' "the constant shift must be dead"
refuse on.s btest32 'and[lq][[:space:]]' "the mask must be dead"
refuse on.s btog32 'sh[lq][[:space:]]' "the constant shift must be dead"
refuse on.s btog32 'xor[lq][[:space:]]' "the XOR must be the bit instruction"

# Shared-mask groups: x86 selects the whole family and kills the mask producer.
want on.s shared_four 'bts[lq][[:space:]]'
want on.s shared_four 'btr[lq][[:space:]]'
want on.s shared_four 'btc[lq][[:space:]]'
# The test needs no `bt` of its own: the toggle's `btc` leaves the old bit in
# CF, which the `setc` reads (`bt_modify_pairs`).
want on.s shared_four 'setc[[:space:]]'
refuse on.s shared_four 'sh[lq][[:space:]]' "the shared mask producer must be dead"
refuse on.s shared_four 'not[lq][[:space:]]' "the shared complement must be dead"
want on.s shared64 'btsq[[:space:]]'
want on.s shared64 'btrq[[:space:]]'
# An escaping mask is not an all-bit group; keep the shared materialization.
refuse on.s shared_escape 'bts[lq][[:space:]]' "escaping mask must not be duplicated"
refuse on.s shared_escape 'btc[lq][[:space:]]' "escaping mask must not be duplicated"

# ── 2. Controls keep their shape in BOTH builds ────────────────────────────
for build in on.s off.s; do
    expect keep_two 6 "$build"
    expect keep_xor_two 6 "$build"
    expect keep_xor_not 6 "$build"
    expect keep_shl 5 "$build"
    expect keep_eq4 8 "$build"
done
# `x ^ ~(1 << n)` is not a single-bit operation: it changes every bit but
# one.  The late `copy_in_place` pass removes two staging moves from this
# control (8 -> 6) independently of the bit-select fold.  The paired kill
# switches above/below are the provenance proof, not a re-baseline.
expect keep_xor_not 8 off-no-copy-in-place.s
for build in on.s off.s; do
    refuse "$build" keep_xor_not '(^|[[:space:]])(bts|btr|btc|bt)[lq]?[[:space:]]' \
        "the complemented mask must not become a bit-select operation"
done

# ── 3. The equality direction folds to the complemented carry ──────────────
expect btest32z 4 on.s
want on.s btest32z 'setnc[[:space:]]'
expect btest32z 7 off.s

# ── 4. The kill switch restores the shift spelling, shape for shape ────────
expect bset32 6 off.s
expect bset64 6 off.s
expect bset_masked 6 off.s
# These generic clear forms are two instructions shorter because the
# independent copy_in_place pass folds their staging copies; disabling it
# restores the old counts without enabling bit-select.
expect bclr32 6 off.s
expect bclr64 6 off.s
expect bclr32 8 off-no-copy-in-place.s
expect bclr64 8 off-no-copy-in-place.s
expect btest32 7 off.s
expect btest64 7 off.s
expect btog32 6 off.s
expect btog64 6 off.s
for label in bset32 bset64 bclr32 bclr64 btest32 btest64 btog32 btog64 shared_set_tog_test shared_four shared64; do
    refuse off.s "$label" '(^|[[:space:]])(bt|bts|btr|btc)[lq]?[[:space:]]' \
        "CCC_NO_BIT_SELECT must remove the bit instruction"
done

# ── 7. Browser-derived consumers of the bit test ──────────────────────────
cat > "$tmp/rows.c" <<'C'
typedef unsigned u32;
void hit(u32);
/* Firefox xpcom nsTArray / dav1d style test-and-modify of one word. */
int test_clear(u32 *w, u32 n) { u32 m = 1u << n; int was = (*w & m) != 0; *w &= ~m; return was; }
int test_set(u32 *w, u32 n) { int was = (*w >> n) & 1; *w |= 1u << n; return was; }
void branch_clear(u32 *w, u32 n) { if (*w & (1u << n)) { *w &= ~(1u << n); hit(n); } }
void branch_eq(u32 x, u32 n) { if (!(x & (1u << n))) hit(n); }
void branch_not(u32 x, u32 n) { if (~x & (1u << n)) hit(n); }
/* dav1d decode.c:1639 `if (wedge_allowed_mask & (1 << bs))` -> sibling call. */
void cond_tail(int bs) { if (0x3BB80 & (1 << bs)) hit((u32)bs); }
u32 guarded_set(u32 m, u32 i) { if (!(m & (1u << i))) m |= 1u << i; return m; }
u32 select_clear(u32 x, u32 n) { return (x & (1u << n)) ? x & ~(1u << n) : x; }
/* FreeType ttcmap.c:1868 MSB-first byte map. */
int msb_test(const unsigned char *p, u32 i) { return (p[i >> 3] & (0x80 >> (i & 7))) != 0; }
u32 count_bit(u32 acc, u32 x, u32 n) { return acc + ((x >> n) & 1); }
u32 sub_bit(u32 acc, u32 x, u32 n) { return acc - ((x >> n) & 1); }
int not_test(u32 x, u32 n) { return (~x & (1u << n)) != 0; }
/* Control (libxml valid.c:309): `1 << d` is an int sign-extended into the
   long, so bit 31 selects 33 bits -- not a one-bit test. */
long keep_sext_mask(long occurs, unsigned char d) { return (occurs & (1 << d)) == 0; }
/* LZMA 7zArcIn.c:280 CountDefinedBits shape. */
u32 loop_count(const unsigned char *b, u32 n) { u32 s = 0; for (u32 i = 0; i < n; i++) s += (b[i >> 3] >> (i & 7)) & 1; return s; }
C
"$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-on.s"
CCC_NO_BIT_SELECT=1 "$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-off.s"
CCC_NO_BT_ADC_FUSION=1 "$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-noadc.s"
# The range-fold kill switch is the provenance control for the U32 induction
# win.  It must restore BOTH the 17-instruction loop and the 19-instruction
# no-ADC variant; a bare count update without this control would be a rebaseline.
CCC_SIMPLIFY_SKIP=cast_sign_range "$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-nofold.s"
CCC_SIMPLIFY_SKIP=cast_sign_range CCC_NO_BT_ADC_FUSION=1 \
    "$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-nofold-noadc.s"
# The operand-order kill switch is the provenance control for the
# kill-switch counts of `guarded_set` and `select_clear` (see the note below).
CCC_NO_BIT_SELECT=1 CCC_DISABLE_PASSES=tieorder \
    "$CCC" -O2 -S "$tmp/rows.c" -o "$tmp/rows-off-notie.s"
# label on off: the folded count and the kill-switch count.
# (`guarded_set` under `CCC_NO_BIT_SELECT=1` drops 11 -> 10 with `Select`
# `false_val` coalescing eliminating the pre-cmov move, and 10 -> 9 with
# src/passes/tie_order.rs: of `m | (1u << i)` the mask is not read again and
# `m` is -- the select needs it -- so the `or` overwrites the mask,
# `orl %edi, %eax`, where it used to copy `m` first.  `on` stays 3 `btsl`.
# `select_clear` drops 12 -> 11 the same way: `x & ~m` overwrites the
# complemented mask, `andl %edi, %edx`.)
while read -r label on off; do
    expect "$label" "$on" rows-on.s
    expect "$label" "$off" rows-off.s
done <<'ROWS'
test_clear 6 13
test_set 6 10
branch_clear 7 15
branch_eq 5 8
branch_not 5 9
cond_tail 4 6
guarded_set 3 9
select_clear 3 11
msb_test 9 11
not_test 4 8
keep_sext_mask 8 8
ROWS
# Provenance of the 9 and the 11: with the operand ordering off they are the
# 10 and the 12 these rows were pinned at, and no other kill-switch count of
# the table moves with the switch -- a bare count update without this
# control would be a rebaseline.
while read -r label off; do
    expect "$label" "$off" rows-off-notie.s
done <<'ROWS'
test_clear 13
test_set 10
branch_clear 15
branch_eq 8
branch_not 9
cond_tail 6
guarded_set 10
select_clear 12
msb_test 11
not_test 8
keep_sext_mask 8
ROWS
want rows-off.s guarded_set 'orl[[:space:]]+%edi, %e[a-d]x'
want rows-off.s select_clear 'andl[[:space:]]+%edi, %e[a-d]x'
want rows-on.s test_clear 'btr[lq][[:space:]]'
want rows-on.s test_set 'bts[lq][[:space:]]'
want rows-on.s branch_eq 'bt[lq][[:space:]]'
want rows-on.s cond_tail 'j(b|c|nae)[[:space:]]+hit'
refuse rows-on.s cond_tail 'movl[[:space:]]+%edi, %edi' \
    "an int passed as unsigned needs no zero-extension"
want rows-on.s guarded_set 'bts[lq][[:space:]]'
want rows-on.s select_clear 'btr[lq][[:space:]]'
refuse rows-on.s keep_sext_mask '(^|[[:space:]])bt[lq]?[[:space:]]' \
    "a sign-extended mask is not a one-bit test"
# The carry consumers: one `adc`/`sbb`, and the knob restores the long form.
expect count_bit 4 rows-on.s
expect sub_bit 4 rows-on.s
want rows-on.s count_bit 'adc[lq][[:space:]]'
want rows-on.s sub_bit 'sbb[lq][[:space:]]'
expect count_bit 5 rows-noadc.s
expect sub_bit 6 rows-noadc.s
refuse rows-noadc.s count_bit 'adc[lq][[:space:]]' "CCC_NO_BT_ADC_FUSION must remove the adc"
# The sound range fold removes one prologue instruction by keeping the
# U32 loop bound/induction in U32.  i starts at 0, increments only while i<n,
# and stops at n<=UINT32_MAX, so the increment never wraps.  See section 13 of
# engineering/SV03-CONDITIONAL-LOAD-SINK-2026-11-08.md for the measured proof.
expect loop_count 16 rows-on.s
expect loop_count 18 rows-noadc.s
expect loop_count 17 rows-nofold.s
expect loop_count 19 rows-nofold-noadc.s

# ── 4b. Host runtime differential for the 32-bit induction proof ──────────
# Counts alone can hide a miscompile.  Compile a checksum over n=0..4096 with
# LCCC, GCC 16.2 and Clang 23.1.5 and compare all three to an independent
# Python oracle.  `argc` seeds the bitmap so no compiler can fold the data.
cat > "$tmp/induction.c" <<'C'
#include <stdio.h>
#include <stdint.h>
typedef uint32_t u32;
typedef uint64_t u64;
void hit(u32 x) { (void)x; }
__attribute__((noinline)) u32 loop_count(const unsigned char *b, u32 n) {
    u32 s = 0;
    for (u32 i = 0; i < n; i++) s += (b[i >> 3] >> (i & 7)) & 1;
    return s;
}
static unsigned char bits[4096];
int main(int argc, char **argv) {
    volatile unsigned seed = (unsigned)argc + 1u;
    for (unsigned i = 0; i < sizeof(bits); i++) {
        seed = seed * 1664525u + 1013904223u;
        bits[i] = (unsigned char)(seed >> 24);
    }
    u64 h = 1469598103934665603ULL;
    for (u32 n = 0; n <= 4096; n++) { h ^= loop_count(bits, n); h *= 1099511628211ULL; }
    printf("%016llx\n", (unsigned long long)h);
    (void)argv;
    return 0;
}
C
python3 - "$tmp/induction_oracle.txt" <<'PYORACLE'
import sys
seed = 2  # argc=1 for this fixture
bits = bytearray(4096)
for i in range(len(bits)):
    seed = (seed * 1664525 + 1013904223) & 0xffffffff
    bits[i] = (seed >> 24) & 0xff
h = 1469598103934665603
for n in range(4097):
    s = 0
    for i in range(n):
        s = (s + ((bits[i >> 3] >> (i & 7)) & 1)) & 0xffffffff
    h = ((h ^ s) * 1099511628211) & 0xffffffffffffffff
open(sys.argv[1], "w").write(f"{h:016x}\n")
PYORACLE
oracle=$(cat "$tmp/induction_oracle.txt")
GCC16=${GCC16:-gcc-16}
CLANG23=${CLANG23:-${CLANG:-clang-23}}
for cc_name in lccc gcc16 clang23; do
    case "$cc_name" in
        lccc) cc="$CCC" ;;
        gcc16) cc="$GCC16" ;;
        clang23) cc="$CLANG23" ;;
    esac
    if ! command -v "$cc" >/dev/null 2>&1; then
        echo "induction oracle $cc_name unavailable: $cc" >&2
        exit 1
    fi
    "$cc" -O2 -Wall -Wextra -Werror "$tmp/induction.c" -o "$tmp/induction_$cc_name" || exit 1
    got=$("$tmp/induction_$cc_name")
    if [ "$got" != "$oracle" ]; then
        echo "induction runtime $cc_name checksum $got != oracle $oracle" >&2
        exit 1
    fi
done
echo "PASS induction runtime oracle $oracle (LCCC/GCC16/Clang23)"

# ── 5. The other backends never get longer ────────────────────────────────
# Every function of the corpus, compiled by both builds of each cross target:
# the selected sequence must be the same length or shorter.  That property, not
# a pinned count, is what keeps a backend change from turning this fold into a
# pessimisation.
cross_length_check() { # $1 = binary, $2 = target name
    local bin=$1 name=$2 after before labels label a b
    before="$tmp/$name-off.s"
    after="$tmp/$name-on.s"
    # Hold the i686 select-cmov / load->copy relay peepholes constant (off) on
    # both sides so this row measures the BIT-SELECT fold alone. Those passes
    # improve the *unselected* shift/and fallback independently of bit
    # selection: on btest32 the relay retargets the staging copies (`movl
    # %ebx,%eax`, `movl %esi,%ecx`), the callee-saves then die and the frame
    # shrinks, so the OFF build gets shorter than the `btl` ON build -- which
    # has no copies to relay and keeps its callee-saved frame. That is the
    # relay's win, not a bit-select pessimisation, and the relay has its own
    # differential gate (check_i686_select_cmov.sh). The CCC_NO_I686_* switches
    # are i686-only and ignored by the arm/riscv builds. (The btl ON build's
    # callee-saved frame is a separate quality opportunity -- see the backend
    # follow-up note on btl base memory-folding.)
    # The RISC-V accumulator-retarget pass is held constant for the same
    # reason: it collapses `op t0, ..; mv home, t0` pairs, and the unfolded
    # fallback has more of those pairs than the folded shape, so the OFF build
    # could otherwise end up shorter than the ON build -- that is the relay's
    # win, measured by its own gate, not a bit-select pessimisation.
    CCC_NO_BIT_SELECT=1 CCC_NO_I686_SELECT_CMOV=1 CCC_NO_I686_LOAD_COPY_RELAY=1 \
        CCC_NO_RV_ACCUMULATOR_RETARGET=1 \
        "$bin" -O2 -S "$tmp/shapes.c" -o "$before"
    CCC_NO_I686_SELECT_CMOV=1 CCC_NO_I686_LOAD_COPY_RELAY=1 \
        CCC_NO_RV_ACCUMULATOR_RETARGET=1 \
        "$bin" -O2 -S "$tmp/shapes.c" -o "$after"
    labels=$(grep -oE '^[a-z_][a-zA-Z0-9_]*:$' "$before" | tr -d ':')
    for label in $labels; do
        a=$(count "$after" "$label")
        b=$(count "$before" "$label")
        if [ "$a" -gt "$b" ]; then
            echo "$name: $label got longer ($b -> $a):" >&2
            body "$after" "$label" >&2
            exit 1
        fi
    done
}
if [ -x "$bindir/lccc-i686" ]; then
    cross_length_check "$bindir/lccc-i686" i686
    want i686-on.s bset32 'btsl[[:space:]]'
    want i686-on.s bclr32 'btrl[[:space:]]'
    want i686-on.s btog32 'btcl[[:space:]]'
fi
if [ -x "$bindir/lccc-arm" ]; then
    cross_length_check "$bindir/lccc-arm" arm
    want arm-on.s bclr32 'bic[[:space:]]'
    want arm-on.s btog32 'eor[[:space:]]'
fi
if [ -x "$bindir/lccc-riscv" ]; then
    cross_length_check "$bindir/lccc-riscv" riscv
fi

# ── 6. Answers: every level, both builds, and GCC agree ───────────────────
cat > "$tmp/exec.c" <<'C'
#include <stdio.h>
#include <stdint.h>
typedef unsigned u32;
typedef unsigned long u64;

static u32 bset(u32 x, u32 n)     { return x | (1u << n); }
static u32 bclr(u32 x, u32 n)     { return x & ~(1u << n); }
static int btest(u32 x, u32 n)    { return (x & (1u << n)) != 0; }
static int btestz(u32 x, u32 n)   { return (x & (1u << n)) == 0; }
static u64 bset64(u64 x, u64 n)   { return x | (1ul << n); }
static u64 bclr64(u64 x, u64 n)   { return x & ~(1ul << n); }
static int btest64(u64 x, u64 n)  { return (x & (1ul << n)) != 0; }
static u32 btog(u32 x, u32 n)     { return x ^ (1u << n); }
static u64 btog64(u64 x, u64 n)   { return x ^ (1ul << n); }
static u32 keep_two(u32 x, u32 n) { return x & (3u << n); }
static u32 keep_xor_two(u32 x, u32 n) { return x ^ (3u << n); }
static u32 keep_xor_not(u32 x, u32 n) { return x ^ ~(1u << n); }
static int keep_eq4(u32 x, u32 n) { return (x & (1u << n)) == 4; }
static u32 shared_four(u32 x, u32 n, u32 *o) {
    u32 m = 1u << n;
    o[0] = x | m; o[1] = x & ~m; o[2] = x ^ m;
    return (x & m) != 0;
}
static u32 shared_escape(u32 x, u32 n, u32 *o) {
    u32 m = 1u << n;
    *o = m;
    return (x | m) + (x ^ m);
}
static u64 shared64(u64 x, u64 n, u64 *o) {
    u64 m = 1ull << n;
    o[0] = x | m; o[1] = x & ~m;
    return (x ^ m) + ((x & m) != 0);
}
static int test_clear(u32 *w, u32 n) { u32 m = 1u << n; int was = (*w & m) != 0; *w &= ~m; return was; }
static int test_set(u32 *w, u32 n) { int was = (*w >> n) & 1; *w |= 1u << n; return was; }
static u32 guarded_set(u32 m, u32 i) { if (!(m & (1u << i))) m |= 1u << i; return m; }
static u32 select_clear(u32 x, u32 n) { return (x & (1u << n)) ? x & ~(1u << n) : x; }
static int msb_test(const unsigned char *p, u32 i) { return (p[i >> 3] & (0x80 >> (i & 7))) != 0; }
static u32 count_bit(u32 acc, u32 x, u32 n) { return acc + ((x >> n) & 1); }
static u32 sub_bit(u32 acc, u32 x, u32 n) { return acc - ((x >> n) & 1); }
static int not_test(u32 x, u32 n) { return (~x & (1u << n)) != 0; }
static long keep_sext_mask(long occurs, unsigned char d) { return (occurs & (1 << d)) == 0; }

static unsigned h = 2166136261u;
static void mix(uint64_t v) {
    for (int i = 0; i < 8; i++) h = (h ^ (unsigned)((v >> (8 * i)) & 0xFFu)) * 16777619u;
}

int main(void) {
    static const u32 pat[] = {0u, ~0u, 0xAAAA5555u, 0x80000001u, 0xdeadbeefu};
    for (unsigned p = 0; p < 5; p++) {
        u32 x = pat[p];
        for (u32 n = 0; n < 32; n++) {
            mix(bset(x, n)); mix(bclr(x, n)); mix((unsigned)btest(x, n));
            mix((unsigned)btestz(x, n)); mix(keep_two(x, n)); mix(keep_xor_two(x, n));
            mix(btog(x, n)); mix(btog(btog(x, n), n));
            mix(x ^ (1u << n) ^ (1u << n));
            mix((unsigned)keep_xor_not(x, n));
            mix((unsigned)keep_eq4(x, n));
            { u32 o[3]; mix(shared_four(x, n, o)); mix(o[0]); mix(o[1]); mix(o[2]);
              mix(shared_escape(x, n, o)); mix(o[0]); }
            { u32 w = x; mix((unsigned)test_clear(&w, n)); mix(w);
              w = x; mix((unsigned)test_set(&w, n)); mix(w); }
            mix(guarded_set(x, n)); mix(select_clear(x, n));
            mix(count_bit(p * 7u, x, n)); mix(sub_bit(p * 7u, x, n));
            mix((unsigned)not_test(x, n));
            mix((uint64_t)keep_sext_mask((long)(int)x, (unsigned char)n));
            { const unsigned char *b = (const unsigned char *)pat;
              mix((unsigned)msb_test(b, p * 32u + n)); }
        }
    }
    for (unsigned p = 0; p < 5; p++) {
        u64 x = ((u64)pat[p] << 32) | (u64)pat[p];
        for (u64 n = 0; n < 64; n++) {
            mix(bset64(x, n)); mix(bclr64(x, n)); mix((unsigned)btest64(x, n));
            mix(btog64(x, n)); mix(btog64(btog64(x, n), n));
            { u64 o[2]; mix(shared64(x, n, o)); mix(o[0]); mix(o[1]); }
        }
    }
    printf("%08x\n", h);
    return 0;
}
C
sum=""
for level in -O0 -O1 -O2 -O3 -Os; do
    "$CCC" "$level" "$tmp/exec.c" -o "$tmp/ex$level"
    got=$("$tmp/ex$level")
    [ -z "$sum" ] || [ "$got" = "$sum" ] || {
        echo "$level checksum $got differs from $sum" >&2
        exit 1
    }
    sum=$got
done
CCC_NO_BIT_SELECT=1 "$CCC" -O2 "$tmp/exec.c" -o "$tmp/exoff"
got=$("$tmp/exoff")
[ "$got" = "$sum" ] || { echo "CCC_NO_BIT_SELECT=1 checksum $got differs from $sum" >&2; exit 1; }
GCC=${GCC:-gcc-16}
if command -v "$GCC" >/dev/null 2>&1; then
    "$GCC" -O2 "$tmp/exec.c" -o "$tmp/exgcc"
    got=$("$tmp/exgcc")
    [ "$got" = "$sum" ] || { echo "$GCC checksum $got differs from $sum" >&2; exit 1; }
fi
CLANG=${CLANG:-clang-23}
if command -v "$CLANG" >/dev/null 2>&1; then
    "$CLANG" -O2 "$tmp/exec.c" -o "$tmp/exclang"
    got=$("$tmp/exclang")
    [ "$got" = "$sum" ] || { echo "$CLANG checksum $got differs from $sum" >&2; exit 1; }
fi
if [ -n "${ICX:-}" ] && command -v "$ICX" >/dev/null 2>&1; then
    "$ICX" -O2 "$tmp/exec.c" -o "$tmp/exicx"
    got=$("$tmp/exicx")
    [ "$got" = "$sum" ] || { echo "$ICX checksum $got differs from $sum" >&2; exit 1; }
fi

echo "OK bit_select_fold ($sum)"
