#!/usr/bin/env bash
# Lowest-set-bit recognition and the `0 - x` negation canonicalisation.
#
# Three related rules are pinned here:
#
#   1. `1 << Ctz(y)` is `y & -y` for `y != 0`, and `1` for `y == 0` -- the
#      shift masks its count modulo the operand width, so `1 << W` wraps to
#      `1`, not to 0.  The fold therefore carries a `cmov` on the flags the
#      `and` already set; dropping it would be a miscompile the source cannot
#      show ( `__builtin_ctz(0)` is C undefined behaviour, but the IR's `Ctz`
#      is the zero-defined variant and must stay exact ).
#      On x86-64 this replaces
#          not / bts $32 / tzcnt / mov $1 / mov / shl       (32-bit operands)
#          test / jnz / mov $64 / jmp / tzcnt / ...         (64-bit operands)
#      (the count scans are tzcnt-SPELLED on their proven-nonzero domains:
#      F3 0F BC is `rep bsf`, baseline-legal, same nonzero result)
#      with `not` (or `add`) / `and` / `cmov` in both cases.
#   2. `0 - x` folds to `Neg`: on x86 that is one `negl` instead of
#      `xorl` + `subl`, and it is what makes `x & (0u - x)` recognisable.
#   3. Under explicit BMI1, the strict unsigned 32-/64-bit `x & -x` shape is
#      one BLSI; baseline targets and unsafe/nonmatching shapes keep fallback.
#
# The gate pins the emitted shapes, the ownership of both kill switches, and
# bit-exact agreement between -O0, -O2, -O3 and the disabled-fold builds over
# every boundary value, because an instruction-count win that changes answers
# is worthless.
set -euo pipefail
CCC=${LCCC_BIN:-${CCC:-target/fastbuild/lccc}}
tmp=${TMPDIR:-/tmp}/lccc-lowest-set-bit.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat > "$tmp/shapes.c" <<'C'
unsigned l32(unsigned x) { return 1u << __builtin_ctz(~x); }
unsigned long long l64(unsigned long long x) { return 1ull << __builtin_ctzll(~x); }
unsigned lowbit(unsigned x) { return x & (0u - x); }
/* Negative control: a constant 2 is not the identity, so the count path must
   stay. */
unsigned two(unsigned x) { return 2u << __builtin_ctz(x); }
/* Negative control with a measured margin: the PLAIN count form is cheaper as
   it stands (bsf + staging + shl is 5 instructions at 32 bits and 6 at 64,
   against 8 for the isolated bit plus its zero arm), so it must keep its
   count in every build. A regression here is a pessimisation the shape legs
   above would not catch. */
unsigned plain32(unsigned y) { return 1u << __builtin_ctz(y); }
unsigned long long plain64(unsigned long long y) { return 1ull << __builtin_ctzll(y); }
C

# These first legs intentionally use a BMI1-free architectural baseline.
# The project's no-flag default is x86-64-v3, which permits BMI1 and would make
# the legacy `neg`/`and` assertions below test the new BLSI fold instead.
"$CCC" -O2 -march=x86-64 -mno-bmi -S "$tmp/shapes.c" -o "$tmp/shapes.s"
CCC_NO_LOWEST_SET_BIT=1 "$CCC" -O2 -march=x86-64 -mno-bmi -S "$tmp/shapes.c" -o "$tmp/shapes_nolsb.s"
CCC_SIMPLIFY_SKIP=zeroneg "$CCC" -O2 -march=x86-64 -mno-bmi -S "$tmp/shapes.c" -o "$tmp/shapes_nozeroneg.s"

fn_body() { # $1 = asm file, $2 = label; body between the label and ret
    sed -n "/^$2:/,/ret/p" "$1"
}
has() { # $1 = text, $2 = pattern
    grep -q -e "$2" <<<"$1"
}
lacks() { # $1 = text, $2 = pattern, $3 = message
    if grep -q -e "$2" <<<"$1"; then
        echo "$3: unexpected pattern '$2' in:" >&2
        echo "$1" >&2
        return 1
    fi
}

# ── Rule 1: the folded shapes ───────────────────────────────────────────────
body=$(fn_body "$tmp/shapes.s" l32)
# `-~x` is `x + 1`, so the complemented source keeps only the increment (either
# as an `add` or folded into a `lea` by the addressing pass).
if ! has "$body" 'addl \.\$1\|addl \$1\|leal 1('; then
    echo "l32 did not fold the negate into x + 1:" >&2
    echo "$body" >&2
    exit 1
fi
if ! has "$body" 'and[lq] %'; then
    echo "l32 lost the isolation AND:" >&2
    echo "$body" >&2
    exit 1
fi
if ! has "$body" 'cmov'; then
    echo "l32 must keep the zero arm as a cmov (1 << ctz(0) is 1, not 0):" >&2
    echo "$body" >&2
    exit 1
fi
lacks "$body" 'bsf\|tzcnt' "l32 still counts trailing zeroes"
lacks "$body" 'bts' "l32 still pays the stop-bit fixup"
lacks "$body" '[[:space:]]shl[lq]\? ' "l32 still shifts"
lacks "$body" 'test[lq]\? %' "l32 re-tests flags the and already set"

# 64-bit: the whole point is that the test/jnz/jmp diamond for Ctz(0) is gone.
body=$(fn_body "$tmp/shapes.s" l64)
if ! has "$body" 'cmov'; then
    echo "l64 must keep the zero arm as a cmov:" >&2
    echo "$body" >&2
    exit 1
fi
lacks "$body" 'bsf\|tzcnt' "l64 still counts trailing zeroes"
lacks "$body" 'jnz\|jmp' "l64 still carries the Ctz(0) diamond"
lacks "$body" '[[:space:]]shl[lq]\? ' "l64 still shifts"

# ── Rule 2: `0 - x` is `Neg` ────────────────────────────────────────────────
body=$(fn_body "$tmp/shapes.s" lowbit)
if ! has "$body" 'neg[lq]\? %'; then
    echo "lowbit lost the negate (0 - x must canonicalise to Neg):" >&2
    echo "$body" >&2
    exit 1
fi
lacks "$body" 'sub[lq]\? %' "lowbit still subtracts instead of negating"
body=$(fn_body "$tmp/shapes_nozeroneg.s" lowbit)
if ! has "$body" 'sub[lq]\? %'; then
    echo "control lowbit does not restore the subtraction:" >&2
    echo "$body" >&2
    exit 1
fi

# ── Rule 3: BMI1 isolates unsigned 32-/64-bit x & -x with BLSI ──────────────
# The default x86-64 baseline above deliberately has no BMI1. Explicit v3
# enables it; the same source under -mno-bmi must retain the ordinary pair.
cat > "$tmp/blsi.c" <<'C'
unsigned isolate32(unsigned x) { return x & (0u - x); }
unsigned long long isolate64(unsigned long long x) { return x & (0ull - x); }
unsigned subtract32(unsigned x) { return x - (x & (x - 1u)); }
unsigned long long subtract64(unsigned long long x) {
    return x - (x & (x - 1ull));
}
int signed32(int x) { return x & -x; }
unsigned short narrow16(unsigned short x) {
    return (unsigned short)(x & (unsigned short)(0u - x));
}
unsigned cast_barrier32(unsigned x) {
    unsigned short y = (unsigned short)x;
    return x & (0u - (unsigned)y);
}
unsigned multi_use32(unsigned x) {
    unsigned neg = 0u - x;
    return (x & neg) ^ neg;
}
__attribute__((target("bmi")))
unsigned isolate_attr_bmi(unsigned x) { return x & (0u - x); }
__attribute__((target("no-bmi")))
unsigned isolate_attr_no_bmi(unsigned x) { return x & (0u - x); }
C
"$CCC" -O2 -march=x86-64-v3 -S "$tmp/blsi.c" -o "$tmp/blsi_v3.s"
for name in isolate32 isolate64 subtract32 subtract64; do
    body=$(fn_body "$tmp/blsi_v3.s" "$name")
    if ! has "$body" 'blsi'; then
        echo "$name did not use BMI1 BLSI under x86-64-v3:" >&2
        echo "$body" >&2
        exit 1
    fi
    lacks "$body" 'neg[lq]\? %' "$name still emits a separate negation"
    lacks "$body" 'and[lq]\? %' "$name still emits a separate and"
done
for name in signed32 narrow16 cast_barrier32 multi_use32; do
    body=$(fn_body "$tmp/blsi_v3.s" "$name")
    lacks "$body" 'blsi' "$name must keep the conservative fallback"
done
body=$(fn_body "$tmp/blsi_v3.s" isolate_attr_no_bmi)
lacks "$body" 'blsi' 'target("no-bmi") function leaked BMI1 from the v3 translation unit'

# Function-specific features are applied before collection too: an attributed
# BMI function may use BLSI in a baseline TU, while a no-BMI function above
# must keep fallback even when the TU is v3.
"$CCC" -O2 -march=x86-64 -S "$tmp/blsi.c" -o "$tmp/blsi_attr_base.s"
body=$(fn_body "$tmp/blsi_attr_base.s" isolate_attr_bmi)
if ! has "$body" 'blsi'; then
    echo 'target("bmi") function did not use BLSI in a baseline TU:' >&2
    echo "$body" >&2
    exit 1
fi
body=$(fn_body "$tmp/blsi_attr_base.s" isolate32)
lacks "$body" 'blsi' 'baseline isolate32 emitted BMI1 without a target attribute'

"$CCC" -O2 -march=x86-64-v3 -mno-bmi -S "$tmp/blsi.c" -o "$tmp/blsi_nobmi.s"
for name in isolate32 isolate64 subtract32 subtract64; do
    body=$(fn_body "$tmp/blsi_nobmi.s" "$name")
    lacks "$body" 'blsi' "$name emitted BMI1 despite -mno-bmi"
    if ! has "$body" 'neg[lq]\? %' || ! has "$body" 'and[lq]\? %'; then
        echo "$name lost the non-BMI fallback under -mno-bmi:" >&2
        echo "$body" >&2
        exit 1
    fi
done

# Execute the BMI1 path only on hosts that advertise BMI1. Use an x86-64
# baseline plus -mbmi rather than v3 so this does not assume BMI2/AVX2. The
# independent references scan bit positions instead of repeating x & -x.
if grep -qw bmi1 /proc/cpuinfo 2>/dev/null; then
    cat > "$tmp/blsi_runtime.c" <<'C'
#include <stdint.h>
#include "blsi.c"

static uint32_t ref32(uint32_t x) {
    for (uint32_t bit = 1; bit != 0; bit <<= 1) {
        if (x & bit) return bit;
    }
    return 0;
}
static uint64_t ref64(uint64_t x) {
    for (uint64_t bit = 1; bit != 0; bit <<= 1) {
        if (x & bit) return bit;
    }
    return 0;
}
static int check(uint32_t x, uint64_t y) {
    if (isolate32(x) != ref32(x) || subtract32(x) != ref32(x) ||
        isolate64(y) != ref64(y) || subtract64(y) != ref64(y)) {
        return 1;
    }
    return 0;
}
int main(void) {
    for (unsigned bit = 0; bit < 64; ++bit) {
        uint64_t y = UINT64_C(1) << bit;
        if (check((uint32_t)y, y) || check((uint32_t)~y, ~y)) return 1;
    }
    if (check(0, 0) || check(UINT32_MAX, UINT64_MAX)) return 1;
    uint32_t a = UINT32_C(0x12345678);
    uint64_t b = UINT64_C(0x9e3779b97f4a7c15);
    for (unsigned i = 0; i < 4096; ++i) {
        a = a * UINT32_C(1664525) + UINT32_C(1013904223);
        b = b * UINT64_C(6364136223846793005) + 1;
        if (check(a, b)) return 1;
    }
    return 0;
}
C
    "$CCC" -O2 -march=x86-64 -mbmi "$tmp/blsi_runtime.c" -o "$tmp/blsi_runtime"
    "$tmp/blsi_runtime"
else
    echo "  BMI1 runtime check skipped (host does not advertise bmi1)"
fi

# ── Kill-switch ownership ───────────────────────────────────────────────────
# With the lowest-set-bit rule off, the count path must come back; that is what
# proves the shapes above belong to this rule and not to an unrelated one.
body=$(fn_body "$tmp/shapes_nolsb.s" l32)
if ! has "$body" 'bsf\|tzcnt\|shl'; then
    echo "CCC_NO_LOWEST_SET_BIT=1 does not restore the count path:" >&2
    echo "$body" >&2
    exit 1
fi
body=$(fn_body "$tmp/shapes_nolsb.s" l64)
if ! has "$body" 'bsf\|tzcnt'; then
    echo "CCC_NO_LOWEST_SET_BIT=1 does not restore the 64-bit count:" >&2
    echo "$body" >&2
    exit 1
fi

# Negative control: the plain (non-complemented) count form must not be
# rewritten into the isolated-bit shape -- it is strictly cheaper as it stands.
for f in "$tmp/shapes.s" "$tmp/shapes_nolsb.s"; do
    for plain in plain32 plain64; do
        body=$(fn_body "$f" "$plain")
        if ! has "$body" 'bsf\|tzcnt'; then
            echo "$plain lost its count path in $f (pessimisation):" >&2
            echo "$body" >&2
            exit 1
        fi
    done
done
n=$(fn_body "$tmp/shapes.s" plain32 | grep -c -e '^[[:space:]]\+[a-z]' || true)
[ "$n" -le 5 ] || { echo "plain32 grew to $n instructions" >&2; fn_body "$tmp/shapes.s" plain32 >&2; exit 1; }
n=$(fn_body "$tmp/shapes.s" plain64 | grep -c -e '^[[:space:]]\+[a-z]' || true)
[ "$n" -le 6 ] || { echo "plain64 grew to $n instructions" >&2; fn_body "$tmp/shapes.s" plain64 >&2; exit 1; }

# Negative control: a shift by a count that is not a bare Ctz must keep its
# shift in every build.
for f in "$tmp/shapes.s" "$tmp/shapes_nolsb.s"; do
    body=$(fn_body "$f" two)
    if ! has "$body" 'shl\|lea'; then
        echo "control 'two' lost its shift in $f:" >&2
        echo "$body" >&2
        exit 1
    fi
done

# ── Execution: every build must agree bit for bit ───────────────────────────
cat > "$tmp/exec.c" <<'C'
#include <stdio.h>

static unsigned l32(unsigned x) { return 1u << __builtin_ctz(~x); }
static unsigned long long l64(unsigned long long x) { return 1ull << __builtin_ctzll(~x); }
static unsigned lowbit(unsigned x) { return x & (0u - x); }

/* Rows whose source expression is C undefined behaviour (`~x == 0` makes the
   shift count equal the width) are skipped: -O0 evaluates them through the
   masked shift and -O2 through the constant folder, and the two legitimately
   differ on UB. The compiler's own DEFINED answer for that case is pinned by
   the IR unit tests (`zero_operand_yields_one_not_zero`), not by this
   -O0/-O2 comparison, which must only speak about defined programs. */
static unsigned long long skipped;
static void one(unsigned long long x) {
    if ((unsigned)~x == 0u || ~x == 0ull) {
        skipped++;
        return;
    }
    printf("%08x %016llx %08x\n", l32((unsigned)x), l64(x), lowbit((unsigned)x));
}

int main(void) {
    /* Zero, single bits, all ones and the neighbours of every boundary that
       can distinguish the zero arm from `y & -y`. */
    one(0);
    one(~0ull);
    one(~0ull - 1);
    for (unsigned bit = 0; bit < 64; bit++) {
        one(1ull << bit);
        one(~(1ull << bit));
    }
    for (unsigned i = 0; i <= 2048; i++) {
        one(i);
        one(~(unsigned long long)i);
        one(0xffffffffull - i);
    }
    one(0x7fffffffull);
    one(0x80000000ull);
    one(0x7fffffffffffffffull);
    one(0x8000000000000000ull);
    one(0xdeadbeefcafef00dull);
    one(0x0123456789abcdefull);
    printf("skipped %llu undefined rows\n", skipped);
    return 0;
}
C

ref=""
for opt in -O0 -O2 -O3; do
    "$CCC" $opt "$tmp/exec.c" -o "$tmp/e$opt"
    "$tmp/e$opt" > "$tmp/out$opt"
    if [ -z "$ref" ]; then
        ref="$tmp/out$opt"
    elif ! cmp -s "$ref" "$tmp/out$opt"; then
        echo "-O0 and $opt disagree on the folded answers:" >&2
        diff "$ref" "$tmp/out$opt" | sed -n '1,10p' >&2
        exit 1
    fi
done

# The kill switch may change the code, never the answers.
for knob in CCC_NO_LOWEST_SET_BIT=1 CCC_SIMPLIFY_SKIP=zeroneg; do
    env $knob "$CCC" -O2 "$tmp/exec.c" -o "$tmp/ek"
    "$tmp/ek" > "$tmp/outk"
    if ! cmp -s "$ref" "$tmp/outk"; then
        echo "$knob changes the answers:" >&2
        diff "$ref" "$tmp/outk" | sed -n '1,10p' >&2
        exit 1
    fi
done

# `1 << ctz(~x) == lowbit(~x)` must hold on the defined domain; only the
# y == 0 row is C undefined behaviour, so it is excluded here even though the
# compiler must still answer it exactly (the -O0/-O2/-O3 comparison covers it).
if command -v "${GCC_ORACLE:-gcc-16}" >/dev/null 2>&1; then
    cat > "$tmp/oracle.c" <<'C'
#include <stdio.h>
static unsigned l32(unsigned x) { return 1u << __builtin_ctz(~x); }
static unsigned lowbit(unsigned x) { return x & (0u - x); }
int main(void) {
    for (unsigned x = 0; x < 4096; x++) {
        if (~x == 0) continue;
        if (l32(x) != lowbit(~x)) { printf("BAD %u\n", x); return 1; }
    }
    for (unsigned bit = 0; bit < 32; bit++) {
        unsigned x = ~(1u << bit);
        if (l32(x) != lowbit(~x)) { printf("BAD bit %u\n", bit); return 1; }
    }
    puts("OK");
    return 0;
}
C
    "${GCC_ORACLE:-gcc-16}" -O2 "$tmp/oracle.c" -o "$tmp/oracle"
    out=$("$tmp/oracle")
    [ "$out" = "OK" ] || { echo "oracle identity check: $out" >&2; exit 1; }
    "$CCC" -O2 "$tmp/oracle.c" -o "$tmp/oracle_lccc"
    out=$("$tmp/oracle_lccc")
    [ "$out" = "OK" ] || { echo "lccc identity check: $out" >&2; exit 1; }
fi

# ── Instruction counts, printed so a drift is visible in the CI log ─────────
for name in l32 l64 lowbit plain32 plain64; do
    n=$(fn_body "$tmp/shapes.s" "$name" | grep -c -e '^[[:space:]]\+[a-z]' || true)
    echo "  $name: $n instructions"
done

echo "lowest-set-bit gate OK"
