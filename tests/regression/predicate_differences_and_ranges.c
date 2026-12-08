/* Predicate differences and ranges: difference compares, interval predicates
 * and sign-magnitude selects.
 *
 * Every function is self-checking: `main` compares the optimized result against
 * a reference computed from volatile inputs, so a wrong fold shows up as a
 * runtime mismatch rather than as an instruction-count difference.  The probes
 * cover every interval boundary (L-1, L, U, U+1), the wrap points of the
 * subtraction (0, 1, INT_MIN, INT_MAX) and both signs of every difference.
 *
 * The `*_control` functions are deliberately one constant (or one operator)
 * away from a folded shape and must NOT fold; the gate checks that they keep
 * their second comparison.
 */
#include <stdint.h>
#include <stdio.h>

static volatile int vi, vj;
static volatile unsigned vu, vv;

/* ---- difference compares ------------------------------------------------ */
__attribute__((noinline)) static int diff_gt(int a, int b) { return (a - b) > 0; }
__attribute__((noinline)) static int diff_eq(int a, int b) { return (a - b) == 0; }
__attribute__((noinline)) static int diff_ge(int a, int b) { return (a - b) >= 0; }
__attribute__((noinline)) static int diff_une(unsigned a, unsigned b) { return (a - b) != 0u; }
/* Not a difference compare: the constant is not zero. */
__attribute__((noinline)) static int diff_control(int a, int b) { return (a - b) > 5; }

/* ---- interval predicates ------------------------------------------------ */
__attribute__((noinline)) static int range_bitand(int x) { return (x > 3) & (x < 10); }
__attribute__((noinline)) static int range_short(int x) { return x > 3 && x < 10; }
__attribute__((noinline)) static int range_closed(int x) { return x >= 4 && x <= 9; }
__attribute__((noinline)) static int range_unsigned(unsigned x) { return x >= 4u && x <= 9u; }
__attribute__((noinline)) static int outside_or(unsigned x) { return (x < 4u) | (x > 9u); }
__attribute__((noinline)) static int outside_short(unsigned x) { return x < 4u || x > 9u; }
__attribute__((noinline)) static int member_short(unsigned x) { return x == 0u || x == 1u; }
__attribute__((noinline)) static int member_bitand(unsigned x) { return (x != 0u) & (x != 1u); }
/* A window that crosses zero: [-7, 7].  In the operand ring its lower bound
 * sits ABOVE its upper one, which is why this shape used to keep two compares
 * and a select while every positive window folded. */
__attribute__((noinline)) static int range_crossing(int x) { return x > -8 && x < 8; }
__attribute__((noinline)) static int range_crossing_bitand(int x) { return (x > -8) & (x < 8); }

/* Controls: a union that is not an interval, a membership with a gap, and two
 * predicates on different values.  None of them is one unsigned compare. */
__attribute__((noinline)) static int range_union(int x) { return (x > 3) | (x > 10); }
/* {0, 2} IS the complete subset lattice of the mask 2, so the bit-idiom
 * fold owns it and it collapses to one mask test (`and $-3; sete`), exactly
 * as GCC 16.2 spells it.  It is not a window, so it must not become a
 * threshold either. */
__attribute__((noinline)) static int member_gap(unsigned x) { return (x == 0u) | (x == 2u); }
/* {0, 3} is neither a window nor the complete subset lattice of any mask,
 * so it must keep BOTH comparisons. */
__attribute__((noinline)) static int member_sparse(unsigned x) { return (x == 0u) | (x == 3u); }
__attribute__((noinline)) static int two_values(int a, int b) { return (a > 3) & (b < 10); }
/* Not a window: the two halves cover every int, so the join is the constant 1
   (GCC 16.2 and Clang 23.1.5 return it, and so does LCCC's comparison-dominance
   fold); the run-time check below keeps the answer honest at every level. */
__attribute__((noinline)) static int range_crossing_control(int x) { return (x > -8) | (x < 8); }

/* ---- sign magnitude ----------------------------------------------------- */
__attribute__((noinline)) static int abs_select(int x) { return x < 0 ? -x : x; }
__attribute__((noinline)) static long long abs_select64(long long x) { return x < 0 ? -x : x; }
__attribute__((noinline)) static int absdiff_select(int a, int b) { return a > b ? a - b : b - a; }
/* Narrow operands: C compares a `short`/`signed char` at its own width and
   negates the promoted `int`; the sign extension between the two preserves
   order, so these are the same identity on the promoted value. */
__attribute__((noinline)) static int abs_short(short x) { return x < 0 ? -x : x; }
__attribute__((noinline)) static short abs_short_ret(short x) { return x < 0 ? -x : x; }
__attribute__((noinline)) static int abs_schar(signed char x) { return x < 0 ? -x : x; }
__attribute__((noinline)) static long long abs_int_wide(int x) { return x < 0 ? -(long long)x : x; }
__attribute__((noinline)) static int absdiff_short(short a, short b) { return a > b ? a - b : b - a; }
/* Not a sign-magnitude select: the arms do not agree on one value. */
__attribute__((noinline)) static int abs_control(int x, int y) { return x < 0 ? -y : x; }

int main(void) {
    /* Signed probes stay inside +-2^30 so every subtraction and negation in
     * this file is free of signed overflow: `(a - b) > 0` on INT_MIN is UB, and
     * a witness that evaluates UB cannot arbitrate a fold.  The boundary
     * behaviour itself is covered by the unsigned probes and by the unit
     * tests, which brute-force the rings. */
    static const int iprobes[] = {
        0, 1, 2, 3, 4, 5, 8, 9, 10, 11, -1, -2, -4, -5,
        1073741823, -1073741823, -1073741824,
    };
    static const unsigned uprobes[] = {
        0u, 1u, 2u, 3u, 4u, 5u, 8u, 9u, 10u, 11u,
        2147483648u, 4294967294u, 4294967295u,
    };
    uint64_t bad = 0;

    for (unsigned i = 0; i < sizeof iprobes / sizeof *iprobes; i++) {
        for (unsigned j = 0; j < sizeof iprobes / sizeof *iprobes; j++) {
            int a = iprobes[i], b = iprobes[j];
            vi = a;
            vj = b;
            if (diff_gt(vi, vj) != ((a - b) > 0)) bad++;
            if (diff_eq(vi, vj) != ((a - b) == 0)) bad++;
            if (diff_ge(vi, vj) != ((a - b) >= 0)) bad++;
            if (diff_control(vi, vj) != ((a - b) > 5)) bad++;
            if (absdiff_select(vi, vj) != (a > b ? a - b : b - a)) bad++;
            if (abs_control(vi, vj) != (a < 0 ? -b : a)) bad++;
            if (two_values(vi, vj) != ((a > 3) & (b < 10))) bad++;
        }
    }
    for (unsigned i = 0; i < sizeof uprobes / sizeof *uprobes; i++) {
        for (unsigned j = 0; j < sizeof uprobes / sizeof *uprobes; j++) {
            unsigned a = uprobes[i], b = uprobes[j];
            vu = a;
            vv = b;
            if (diff_une(vu, vv) != ((unsigned)(a - b) != 0u)) bad++;
        }
    }
    for (unsigned i = 0; i < sizeof iprobes / sizeof *iprobes; i++) {
        int x = iprobes[i];
        vi = x;
        int in = x > 3 && x < 10;
        if (range_bitand(vi) != ((x > 3) & (x < 10))) bad++;
        if (range_short(vi) != in) bad++;
        if (range_closed(vi) != (x >= 4 && x <= 9)) bad++;
        if (range_union(vi) != ((x > 3) | (x > 10))) bad++;
        if (abs_select(vi) != (x < 0 ? -x : x)) bad++;
        if (abs_select64((long long)x) != (x < 0 ? -(long long)x : (long long)x)) bad++;
        if (member_gap((unsigned)x) != (((unsigned)x == 0u) | ((unsigned)x == 2u))) bad++;
        if (member_sparse((unsigned)x) != (((unsigned)x == 0u) | ((unsigned)x == 3u))) bad++;
        if (range_crossing(vi) != (x > -8 && x < 8)) bad++;
        if (range_crossing_bitand(vi) != ((x > -8) & (x < 8))) bad++;
        if (range_crossing_control(vi) != ((x > -8) | (x < 8))) bad++;
    }
    for (unsigned i = 0; i < sizeof uprobes / sizeof *uprobes; i++) {
        unsigned x = uprobes[i];
        vu = x;
        if (range_unsigned(vu) != (x >= 4u && x <= 9u)) bad++;
        if (outside_or(vu) != ((x < 4u) | (x > 9u))) bad++;
        if (outside_short(vu) != (x < 4u || x > 9u)) bad++;
        if (member_short(vu) != (x == 0u || x == 1u)) bad++;
        if (member_bitand(vu) != ((x != 0u) & (x != 1u))) bad++;
        if (member_gap(vu) != ((x == 0u) | (x == 2u))) bad++;
        if (member_sparse(vu) != ((x == 0u) | (x == 3u))) bad++;
    }

    /* Every 16-bit and 8-bit value through the narrow magnitudes, the
     * extrema included: the promoted negation never overflows, and
     * `(short)32768` wraps to -32768 exactly as the select's own return
     * conversion does. */
    for (int x = -32768; x <= 32767; x++) {
        volatile short vs = (short)x;
        if (abs_short(vs) != (x < 0 ? -x : x)) bad++;
        if (abs_short_ret(vs) != (short)(x < 0 ? -x : x)) bad++;
        if (x >= -128 && x <= 127) {
            volatile signed char vc = (signed char)x;
            if (abs_schar(vc) != (x < 0 ? -x : x)) bad++;
        }
    }
    static const short sprobes[] = {-32768, -32767, -300, -2, -1, 0, 1, 2, 300, 32766, 32767};
    for (unsigned i = 0; i < sizeof sprobes / sizeof *sprobes; i++) {
        for (unsigned j = 0; j < sizeof sprobes / sizeof *sprobes; j++) {
            volatile short sa = sprobes[i], sb = sprobes[j];
            int a = sprobes[i], b = sprobes[j];
            if (absdiff_short(sa, sb) != (a > b ? a - b : b - a)) bad++;
        }
    }
    static const int wprobes[] = {-2147483647 - 1, -2147483647, -5, -1, 0, 1, 5, 2147483647};
    for (unsigned i = 0; i < sizeof wprobes / sizeof *wprobes; i++) {
        volatile int w = wprobes[i];
        long long x = wprobes[i];
        if (abs_int_wide(w) != (x < 0 ? -x : x)) bad++;
    }

    /* Deterministic 200k-value sweep through every folded function. */
    uint64_t s = 0x9e3779b97f4a7c15ull;
    for (int i = 0; i < 200000; i++) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        /* 30-bit signed values: no subtraction or negation can overflow. */
        int a = (int)((s & 0x3fffffffu)) - 0x20000000;
        int b = (int)(((s >> 32) & 0x3fffffffu)) - 0x20000000;
        unsigned ua = (unsigned)a, ub = (unsigned)b;
        vi = a;
        vj = b;
        vu = ua;
        vv = ub;
        if (diff_gt(vi, vj) != ((a - b) > 0)) bad++;
        if (diff_eq(vi, vj) != ((a - b) == 0)) bad++;
        if (diff_une(vu, vv) != ((unsigned)(ua - ub) != 0u)) bad++;
        if (range_bitand(vi) != ((a > 3) & (a < 10))) bad++;
        if (range_short(vi) != (a > 3 && a < 10)) bad++;
        if (range_unsigned(vu) != (ua >= 4u && ua <= 9u)) bad++;
        if (outside_or(vu) != ((ua < 4u) | (ua > 9u))) bad++;
        if (member_short(vu) != (ua == 0u || ua == 1u)) bad++;
        if (abs_select(vi) != (a < 0 ? -a : a)) bad++;
        if (absdiff_select(vi, vj) != (a > b ? a - b : b - a)) bad++;
        if (range_union(vi) != ((a > 3) | (a > 10))) bad++;
        if (range_crossing(vi) != (a > -8 && a < 8)) bad++;
        if (range_crossing_bitand(vi) != ((a > -8) & (a < 8))) bad++;
        if (range_crossing_control(vi) != ((a > -8) | (a < 8))) bad++;
        if (member_gap(vu) != ((ua == 0u) | (ua == 2u))) bad++;
        if (member_sparse(vu) != ((ua == 0u) | (ua == 3u))) bad++;
    }

    if (bad) {
        printf("predfold: %llu mismatches\n", (unsigned long long)bad);
        return 1;
    }
    printf("predfold: ok\n");
    return 0;
}
