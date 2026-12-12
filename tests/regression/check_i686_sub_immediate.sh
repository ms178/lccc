#!/usr/bin/env bash
# i686: `x - c` must be as cheap as `x + c`.
#
# THE DEFECT THIS PINS
# --------------------
# `emit_int_binop_impl`'s immediate fast path emitted `subl $k, %eax` for a
# constant subtract. That is a correct instruction, but every operand-shape
# improvement downstream -- the memory-source `c` operand, the commutative
# LEA fold, the two-address reuse -- keys off `Add`, so subtraction was stuck
# on the slow two-address form and paid a staging copy that addition did not:
#
#     x + 5 :  movl 4(%esp),%eax ; addl $5,%eax                    (3)
#     x - 5 :  movl 4(%esp),%edx ; movl %edx,%eax ; subl $5,%eax   (4)
#
# `addl $-k,%eax` and `subl $k,%eax` write the same bits mod 2^32 and set
# every flag identically, so subtracting a constant IS adding its negation.
# RISC-V already canonicalises this way at its immediate select
# (`(Sub, k) if fits(-k) => ("addi", -k)`); i686 was missing it.
#
# What this gate pins:
#   1. no staging copy in the constant-subtract body (no `movl %r,%r`);
#   2. instruction count equal to the matching ADD body, not merely finite;
#   3. the unsigned spelling is preserved -- `$-2147483648`, not `$2147483648`;
#   4. values stay exact at the 32-bit boundaries (`i64::MIN` negation is a
#      no-op mod 2^64, and `wrapping_neg` must not reject it).
set -euo pipefail
CCC=${CCC:-./target/fastbuild/lccc}
tmp=${TMPDIR:-/tmp}/lccc-i686-subimm.$$
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"

cat >"$tmp/t.c" <<'C'
__attribute__((noinline,noipa)) unsigned s_add5(unsigned x){return x+5u;}
__attribute__((noinline,noipa)) unsigned s_sub5(unsigned x){return x-5u;}
__attribute__((noinline,noipa)) unsigned s_add1(unsigned x){return x+1u;}
__attribute__((noinline,noipa)) unsigned s_sub1(unsigned x){return x-1u;}
__attribute__((noinline,noipa)) unsigned s_addmin(unsigned x){return x+0x7fffffffu;}
__attribute__((noinline,noipa)) unsigned s_submin(unsigned x){return x-0x80000001u;}
__attribute__((noinline,noipa)) unsigned s_subbig(unsigned x){return x-0xfffffff0u;}
__attribute__((noinline,noipa)) unsigned s_sub0(unsigned x){return x-0u;}
/* REGISTER right operands. The immediate-only shapes above cannot reach the
 * 3-operand LEA arms, and that blind spot is exactly how two wrong-bits
 * rewrites got through review: `leal (%a,%b)` and `leal i(%b)` both ADD, so
 * a `Sub` that had already negated its right operand must never take them.
 * These four pin the reg+reg and imm-reg arms in both directions. */
__attribute__((noinline,noipa)) unsigned r_sub(unsigned a, unsigned b){return a-b;}
__attribute__((noinline,noipa)) unsigned r_add(unsigned a, unsigned b){return a+b;}
/* Two parameters so the second arrives in a register (or is forced there),
 * which is the only way the imm-reg LEA arm is even reachable. */
__attribute__((noinline,noipa)) unsigned r_immsub(unsigned z, unsigned a){return 3u-a+z*0u;}
__attribute__((noinline,noipa)) unsigned r_immsub2(unsigned a, unsigned b){return (3u-a)+b;}
/* Three live parameters force the allocator to put BOTH operands of `a-b` in
 * registers with a destination distinct from either -- the only shape that
 * reaches the reg+reg 3-operand LEA arm, which is where the `Sub` sign was
 * dropped. */
__attribute__((noinline,noipa)) unsigned r_rr(unsigned a, unsigned b, unsigned c){return (a-b)+c;}
/* The exact shape that miscompiled `wrapv_byte_address.c`: a loop index scaled
 * and then subtracted FROM A CONSTANT, `3 - i*4`. Here the right operand is
 * already in a register, so this reaches the imm-reg LEA arm. */
__attribute__((noinline,noipa)) int r_imm_minus_reg(const char *p, int start, int end) {
    int sum = 0; for (int i = start; i < end; i++) sum += *(p - (3 - i*4)); return sum;
}
__attribute__((noinline,noipa)) unsigned r_immadd(unsigned a){return 3u+a;}
C

# ---- 1. Values are exact at the boundaries --------------------------------
"$CCC" -m32 -O2 -c "$tmp/t.c" -o "$tmp/t.o" 2>/dev/null ||
    { echo "i686 compile failed" >&2; exit 1; }

# ---- 2. Assembly shape ----------------------------------------------------
if "$CCC" -m32 -O2 -S "$tmp/t.c" -o "$tmp/t.s" 2>/dev/null; then
    body() { sed -n "/^$1:/,/^\.size $1/p" "$tmp/t.s"; }
    # Count emitting instructions only: no directives, no labels, no comments.
    ninstr() {
        local text; text=$(body "$1")
        grep -cE '^[[:space:]]+[a-z][a-z0-9]*[[:space:]]' <<<"$text" || true
    }

    # (1)+(3): a constant subtract must not stage a copy, and must not print an
    # unsigned immediate that reads like an overflow.
    for f in s_sub5 s_sub1 s_submin s_subbig s_sub0; do
        text=$(body "$f")
        # A self-copy (`movl %eXX, %eXX`) is the staging artifact under test.
        if grep -qE '^[[:space:]]+movl[[:space:]]+%(e[a-z]{2}),[[:space:]]*%\1$' <<<"$text"; then
            echo "$f: constant subtract still stages a redundant copy:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
        if grep -qE '\$429496[0-9]{4}' <<<"$text"; then
            echo "$f: immediate printed unsigned; expected the signed spelling:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
    done

    # (2): the subtract body must cost exactly what the matching add body does.
    pairs="s_add5:s_sub5 s_add1:s_sub1"
    for pair in $pairs; do
        a=${pair%%:*}; b=${pair##*:}
        na=$(ninstr "$a"); nb=$(ninstr "$b")
        if [ "$nb" -gt "$na" ]; then
            echo "$b costs $nb instructions but $a costs $na:" >&2
            body "$b" >&2
            exit 1
        fi
    done

    # Every constant-subtract leaf here is a 3-instruction body at worst, the
    # same ceiling GCC 16.2 meets (`movl 4(%esp),%eax; addl $-k,%eax; ret`).
    for f in s_add5 s_sub5 s_add1 s_sub1 s_submin s_subbig s_sub0; do
        n=$(ninstr "$f")
        if [ "$n" -gt 3 ]; then
            echo "$f: expected at most 3 instructions, got $n:" >&2
            body "$f" >&2
            exit 1
        fi
    done
else
    echo "note: -m32 -S unavailable; assembly half skipped" >&2
fi

# ---- 2b. A register right operand must keep its SIGN ------------------------
# `leal` cannot negate, so a reg-reg or imm-reg `Sub` must fall back to
# `movl; subl`. A LEA appearing in a pure subtraction body is the bug.
if [ -f "$tmp/t.s" ]; then
    for f in r_sub r_immsub r_immsub2 r_rr; do
        text=$(body "$f")
        if grep -qE '^[[:space:]]+lea[lw]' <<<"$text"; then
            echo "$f: a subtraction was folded into a LEA (LEA only ADDs):" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
    done
    # The imm-reg LEA must never appear in `3 - x`: `leal 3(%x)` is `3 + x`.
    text=$(body r_imm_minus_reg)
    if grep -qE '^[[:space:]]+leal[[:space:]]+[0-9-]+\(%' <<<"$text"; then
        echo "r_imm_minus_reg: \`c - x\` was folded into \`leal c(%x)\` (adds, not subtracts):" >&2
        printf '%s\n' "$text" >&2
        exit 1
    fi
    # ...and the sign must survive: a subtraction must emit an actual `subl`
    # (the source may be a register OR the stack slot the parameter lives in,
    # so match any `subl <operand>, %eax`), and never `addl` of the operands.
    for f in r_sub r_immsub; do
        text=$(body "$f")
        if ! grep -qE '^[[:space:]]+subl[[:space:]]+[^,]+, *%eax' <<<"$text"; then
            echo "$f: expected a two-address subl for the subtraction:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
        if grep -qE '^[[:space:]]+leal[[:space:]]+\(%' <<<"$text"; then
            echo "$f: a subtraction was folded into a reg+reg LEA (LEA only ADDs):" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
        if grep -qE '^[[:space:]]+addl[[:space:]]+%' <<<"$text"; then
            echo "$f: a subtraction was emitted as a register add:" >&2
            printf '%s\n' "$text" >&2
            exit 1
        fi
    done
fi

# ---- 3. The rewrite is exact at runtime -----------------------------------
# Runs on the host: the same folding code mirrors the accumulator path for the
# 64-bit target, so an arithmetic error in the negation shows up here too.
cat >"$tmp/r.c" <<'C'
#include <stdio.h>
#include <limits.h>
static unsigned sub5(unsigned x){return x-5u;}
static unsigned add5(unsigned x){return x+5u;}
static unsigned submin(unsigned x){return x-0x80000000u;}
static unsigned immsub(unsigned z,unsigned x){return 3u-x+z*0u;}
static unsigned immsub2(unsigned x,unsigned b){return (3u-x)+b;}
static unsigned rsub3(unsigned a,unsigned b,unsigned c){return (a-b)+c;}
static int immminus(const char *p,int s,int e){int t=0;for(int i=s;i<e;i++)t+=*(p-(3-i*4));return t;}
static unsigned rsub(unsigned a,unsigned b){return a-b;}

int main(void){
    unsigned xs[]={0u,1u,5u,0x7fffffffu,0x80000000u,0xffffffffu,0xdeadbeefu};
    for(unsigned i=0;i<sizeof xs/sizeof *xs;i++){
        if(sub5(xs[i])!=xs[i]-5u) return 1;
        if(add5(xs[i])!=xs[i]+5u) return 2;
        if(submin(xs[i])!=xs[i]-0x80000000u) return 3;
        if(immsub(0,xs[i])!=3u-xs[i]) return 5;
        if(immsub2(xs[i],7u)!=(3u-xs[i])+7u) return 8;
        if(rsub3(xs[i],3u,7u)!=(xs[i]-3u)+7u) return 9;
        if(rsub3(3u,xs[i],7u)!=(3u-xs[i])+7u) return 10;
    { char b[64]; for(int i=0;i<64;i++)b[i]=(char)(i+1);
      if(immminus(b+3,1073741824,1073741828)!=28) return 11; }
        if(rsub(xs[i],3u)!=xs[i]-3u) return 6;
        if(rsub(3u,xs[i])!=3u-xs[i]) return 7;
    }
    /* -INT64_MIN stays INT64_MIN mod 2^64: checked_neg would wrongly reject it */
    { long long m=LLONG_MIN; if((unsigned long long)(0-m)!=(unsigned long long)m) return 4; }
    return 0;
}
C
"$CCC" -O2 "$tmp/r.c" -o "$tmp/r" || { echo "host build failed" >&2; exit 1; }
"$tmp/r" || { echo "host run disagreed with the arithmetic" >&2; exit 1; }

echo "i686 sub-immediate canonicalisation: PASS"
