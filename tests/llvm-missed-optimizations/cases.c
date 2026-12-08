/* Reproducers distilled from open llvm/llvm-project `missed-optimization`
 * issues, 2026-12-05.  Each function is the minimal shape of one report; the
 * comment says which issue and what the desired codegen is.
 *
 * The point of keeping these as a corpus is that the shape, not the benchmark,
 * is the unit: every one of these was reported against real code (SELinux,
 * ICU, Polars, cvc5, serde, LLVM's own ABC) and reduced by hand to something a
 * regression test can assert on.
 *
 * The companion script tests/llvm-missed-optimizations/check_codegen.py holds
 * lccc's output for each function to GCC 16.2 and Clang 23 and reports which
 * functions lccc is behind on.  It is a *report*, not a gate, until each row
 * has a decided expectation.
 */
#include <stdint.h>

extern void use(uint64_t);
extern void other(void);
extern void use32(uint32_t);

/* LLVM #248370 — `(x == 5 && y != 5) ? y : x` is `(x == 5) ? y : x`:
 * when x is 5 and y is also 5, both arms have the same value. Seen five
 * times in one SELinux initcall. Desired: one compare and one cmov instead
 * of the nested select sequence. */
uint32_t chain_unfolded(uint32_t x, uint32_t y) {
    int cond_x = x == 5;
    int cond_y = y != 5;
    return (cond_x && cond_y) ? y : x;
}

/* LLVM #248373 — the zero test of a truncated i8 should reuse the `and 255`
 * the value already went through, instead of shifting the 64-bit word down
 * and then zero-extending the byte again. */
uint64_t trunc_zero(uint64_t x) {
    uint32_t lo = (uint32_t)x;
    uint8_t b = (uint8_t)lo;
    if (b) {
        use(b);
    }
    return b;
}

/* LLVM #248373's harder form — the same truncation with a call on each arm
 * and the truncated value live across both.  Desired on x86-64:
 *     shrq $32, %rax
 *     andl $255, %eax
 *     je   .Lother
 * (four instructions to the branch) rather than a rotate plus a `movzbl`
 * plus a spilled callee-saved copy. */
uint64_t masked_zero(uint64_t x) {
    uint64_t s = x >> 32;
    uint64_t idx = s & 255;
    if (idx) {
        use(idx);
    } else {
        other();
    }
    return idx;
}

/* LLVM #249178 — `(b & 192) == 128` (a UTF-8 continuation-byte test) is
 * `(int8_t)b < -64`.  The narrowing removes the AND and the 32-bit compare
 * entirely. */
void utf8_src(uint8_t byte) {
    uint32_t w = byte;
    uint32_t hi = w & 192;
    if (hi == 128) {
        use32(w & 63);
    }
}

/* The shape the same report says already works, kept as the positive control:
 * written as a signed compare in the source, it must stay one `cmpb`. */
int utf8_tgt(uint8_t byte) {
    if ((int8_t)byte < -64) {
        return byte & 63;
    }
    return 0;
}

/* LLVM #249185 — ICU's parseDate.  `d < 10` where `d` is a u16 already proves
 * the sentinel select's `r > -1` test, so the second cmov is redundant; and
 * the whole predicate can be a 16-bit compare. */
int parse_wide(uint16_t ch, int prefix) {
    uint16_t d = (uint16_t)(ch - 48);
    int w = (int)ch;
    int v = w - 48;
    int ok = d < 10;
    int r = ok ? v : -1;
    return r > -1 ? prefix + r : -1;
}

/* Shift-pair canonicalisation. `(x >> 6) << 6` clears the low six bits; the
 * unequal-count case `(x >> 6) << 7` is `(x << 1) & ~127`. The latter is the
 * measured x86-64 missed-optimization fixture: the adjacent-count fold turns
 * four instructions into three. The pass keeps the original pair on targets
 * whose current lowering does not improve. The focused mask-interval tests
 * cover both forms.
 */
unsigned shl_lshr_pair(unsigned x) { return (x >> 6) << 7; }
unsigned lshr_shl_same(unsigned x) { return (x >> 6) << 6; }
uint64_t pair64(uint64_t x) { return (x >> 12) << 20; }

/* LLVM #249190 — cvc5's Rational::absCmp.  Two sign bits compared: the
 * comparison of the extracted signs is `(int64_t)((x & y)) < 0`, one AND and
 * one test. */
int sign_bits(int64_t x, int64_t y) {
    int sx = x < 0;
    int sy = y < 0;
    (void)sx;
    (void)sy;
    return ((x & y) < 0) ? 1 : 0;
}

/* LLVM #61223 — the even case is undefined, so the only defined path is
 * odd.  GCC and Clang discard the edge to `__builtin_unreachable`; lccc used
 * to keep a test/branch/ud2 sequence before computing `(n - 1) / 2`. */
__attribute__((noinline)) unsigned odd_halve(unsigned n) {
    if ((n & 1u) == 0) __builtin_unreachable();
    return (n - 1u) / 2u;
}
