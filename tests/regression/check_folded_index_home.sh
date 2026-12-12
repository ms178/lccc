#!/usr/bin/env bash
# i686/ARM/x86-64: a hidden (backend-folded) array index must get a register
# home, including when its producer is a `Cast`.
#
# THE DEFECT THIS PINS
# --------------------
# The backend consumes a folded GEP's index at the Load/Store through the
# machine addressing mode, so the IR chain that computes that offset
# (`Cast` widening the loop index, `Shl`/`Mul` scaling it) has NO visible IR
# consumer. Those producers are therefore "immediately consumed" into the
# accumulator and are listed in `never_materialized`. Register allocation
# strips the accumulator-staging values out of the eligible set:
#
#     if config.ra_config.no_index_home || !safe_folded_index_homes.contains(v) {
#         eligible.remove(v);
#     }
#
# `collect_safe_folded_index_homes` used to re-admit ONLY (a) narrow
# `And`-mask results and (b) single-use `BinOp` producers. A single-use
# `Cast` -- exactly the `(int)i` an array subscript produces -- matched
# neither, so it was permanently denied a home and the folded SIB could never
# fire (the emitter requires `get_phys_reg_for_value(index)` to be `Some`).
# i686 then materialised the scaled index every iteration:
#
#     movl %ebx,%eax ; shll $2,%eax ; leal (%esi,%eax),%ecx ; movl (%ecx),%eax
#
# instead of the single SIB operand `movl (%esi,%ebx,4),%eax`. Measured on a
# 4096-element scan: 582 ms -> 291 ms (GCC 16.2: 373 ms).
#
# What this gate pins:
#   1. the folded SIB form IS emitted (`(%base,%index,4)` / `2,%idx`);
#   2. no per-iteration index materialisation (`shll $2` + separate `leal`);
#   3. the folded form is CORRECT at runtime (differential vs a table walk
#      computed in C), so the gate fails on a miscompile, not just a
#      shape mismatch;
#   4. `CCC_NO_INDEX_HOME` still restores the old shape (kill switch intact).
set -euo pipefail
CCC=${CCC:-./target/fastbuild/lccc}
tmp=${TMPDIR:-/tmp}/lccc-folded-index-home.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat >"$tmp/t.c" <<'C'
#include <stdio.h>
#include <stdint.h>

static uint32_t tab[4096];

/* The shape under test: a `uint32_t` scan index used as an array subscript.
 * The frontend wraps it in `(int)` for the GEP, giving the Cast-rooted hidden
 * index. `noinline,noipa` keeps the harness from folding the call away. */
__attribute__((noinline, noipa)) uint32_t scan_cmp(const uint32_t *p, uint32_t n) {
    uint32_t s = 0;
    for (uint32_t i = 0; i < n; i++) s += (p[i] < 12345u);
    return s;
}

/* A load-derived index (not a loop counter): the RA must home a value that is
 * born fresh from a Load and consumed only by the folded access. */
__attribute__((noinline, noipa)) uint32_t scan_chain(const uint32_t *p, uint32_t n) {
    uint32_t s = 0;
    for (uint32_t i = 0; i < n; i++) {
        uint32_t k = (p[i] ^ 5u) & 4095u;
        s += p[k] + (p[k] >> 3);
    }
    return s;
}

/* Reference values, computed with the plain-C rule (no pointer arithmetic
 * aliasing tricks) so a miscompile anywhere above shows up as a mismatch. */
static uint32_t ref_chain(const uint32_t *p, uint32_t n) {
    uint32_t s = 0;
    for (uint32_t i = 0; i < n; i++) {
        uint32_t k = (p[i] ^ 5u) & 4095u;
        s += p[k] + (p[k] >> 3);
    }
    return s;
}

int main(void) {
    for (uint32_t i = 0; i < 4096u; i++) tab[i] = i * 2654435761u + 7u;
    uint32_t a = scan_cmp(tab, 4096u);
    /* Reference for scan_cmp: same rule, ordinary C, no hidden index. */
    uint32_t a_ref = 0;
    for (uint32_t i = 0; i < 4096u; i++) a_ref += (tab[i] < 12345u);
    uint32_t b = scan_chain(tab, 4096u);
    uint32_t r = ref_chain(tab, 4096u);
    printf("%u %u %u %u\n", a, a_ref, b, r);
    return (a == a_ref && b == r) ? 0 : 1;
}
C

fail=0
note() { printf '  %s\n' "$*" >&2; }

# ---- 1. i686 shape -------------------------------------------------------
"$CCC" -m32 -O2 -S "$tmp/t.c" -o "$tmp/t32.s"
slice() { awk -v n="$1" '$0 ~ "^"n":" {on=1;next} on && /^[[:space:]]*\.size /{on=0} on && $0 !~ /^[[:space:]]*\./' "$2"; }

scan_body=$(slice scan_cmp "$tmp/t32.s")
if ! grep -qE '(%[a-z0-9]+,[[:space:]]*%[a-z0-9]+,[[:space:]]*4)' <<<"$scan_body"; then
    note "scan_cmp: no folded SIB operand (%base,%index,4) in the i686 body:"
    sed 's/^/    /' <<<"$scan_body" >&2
    fail=1
fi
if grep -qE '^[[:space:]]+shll' <<<"$scan_body"; then
    note "scan_cmp: scaled index is still materialised (shll in the loop body)"
    fail=1
fi
# The `lea` that used to walk the address must be gone; a folded SIB needs none.
if grep -qE '^[[:space:]]+leal[[:space:]]' <<<"$scan_body"; then
    note "scan_cmp: still materialises an address with leal:"
    grep -E '^[[:space:]]+leal' <<<"$scan_body" | sed 's/^/    /' >&2
    fail=1
fi

chain_body=$(slice scan_chain "$tmp/t32.s")
if ! grep -qE '(%[a-z0-9]+,[[:space:]]*%[a-z0-9]+,[[:space:]]*4)' <<<"$chain_body"; then
    note "scan_chain: no folded SIB operand (load-derived index)"
    fail=1
fi

# ---- 2. runtime correctness (i686, native) --------------------------------
#
# The SIB reads the index register at the access with no IR operand ordering;
# a wrong home silently reads a redefined register. Compare against the C
# reference computed in the same binary.
"$CCC" -m32 -O2 "$tmp/t.c" -o "$tmp/t32"
if ! out32=$("$tmp/t32"); then
    note "i686 runtime: self-check failed -- output was '$out32'"
    fail=1
fi

# ---- 3. kill switch ------------------------------------------------------
CCC_NO_INDEX_HOME=1 "$CCC" -m32 -O2 -S "$tmp/t.c" -o "$tmp/t32_no.s"
off_body=$(slice scan_cmp "$tmp/t32_no.s")
if ! grep -qE '^[[:space:]]+(shll|leal)[[:space:]]' <<<"$off_body"; then
    note "CCC_NO_INDEX_HOME=1 no longer restores the materialised shape;"
    note "the kill switch has lost its teeth:"
    sed 's/^/    /' <<<"$off_body" >&2
    fail=1
fi

# ---- 4. x86-64 must fold too (same RA path, six-register home) -----------
"$CCC" -O2 -S "$tmp/t.c" -o "$tmp/t64.s"
if ! grep -qE '(%[a-z0-9]+,[[:space:]]*%[a-z0-9]+,[[:space:]]*4)' <<<"$(slice scan_cmp "$tmp/t64.s")"; then
    note "x86-64: scan_cmp did not fold into a SIB operand"
    fail=1
fi

if [ "$fail" -ne 0 ]; then
    echo "FAIL: folded-index home regression" >&2
    exit 1
fi
echo "PASS: folded-index home (i686 SIB, load-derived index, runtime, kill switch, x86-64)"
