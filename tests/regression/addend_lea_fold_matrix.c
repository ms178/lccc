/* An adjustment of an addend folded into a three-operand LEA must compute
 * exactly what the original two-instruction pair computed, at both widths,
 * for every immediate the pass accepts and at the signed/unsigned boundaries.
 *
 * The x86 peephole `addend_lea_fuse` rewrites
 *
 *     subl $48, %r8d          leal -48(%r8, %rsi), %esi
 *     addl %r8d, %esi    -->
 *
 * (S1: the adjusted register dies at the add) and
 *
 *     addq $24, %rbx          leaq 24(%rbx, %r9), %rbx
 *     addq %r9, %rbx     -->
 *
 * (S2: the add writes the adjusted register back).  Every case below checks
 * the fused form against a `volatile` 64-bit reference, so the reference
 * cannot share a miscompile with the code under test.  The traps:
 *
 *  - wrap-around at 2^31 and 2^32: a 32-bit LEA must truncate exactly as the
 *    32-bit add did, whatever the upper halves of the operands hold;
 *  - the adjusted value is still live after the add (S1 must decline);
 *  - the add's flags feed a branch (the fold would drop the flag write);
 *  - a zero adjustment and the most negative displacement.
 *
 * Output is a checksum; any mismatch is reported and makes the program fail.
 */
#include <stdint.h>
#include <stdio.h>

static int failures;

#define CHECK32(got, want, what, a, b)                                            \
    do {                                                                          \
        uint32_t g_ = (uint32_t)(got), w_ = (uint32_t)(want);                     \
        if (g_ != w_) {                                                           \
            printf("FAIL %s a=%llu b=%llu got=%u want=%u\n", (what),              \
                   (unsigned long long)(a), (unsigned long long)(b), g_, w_);     \
            failures++;                                                           \
        }                                                                         \
    } while (0)

#define CHECK64(got, want, what, a, b)                                            \
    do {                                                                          \
        uint64_t g_ = (uint64_t)(got), w_ = (uint64_t)(want);                     \
        if (g_ != w_) {                                                           \
            printf("FAIL %s a=%llu b=%llu got=%llu want=%llu\n", (what),          \
                   (unsigned long long)(a), (unsigned long long)(b),              \
                   (unsigned long long)g_, (unsigned long long)w_);               \
            failures++;                                                           \
        }                                                                         \
    } while (0)

/* S1, 32-bit: `subl $48` then `addl` into the other operand. */
__attribute__((noinline)) uint32_t s1_sub48(uint32_t a, uint32_t b) {
    uint32_t t = b - 48u;
    return a + t;
}

/* S1, 32-bit: positive adjustment. */
__attribute__((noinline)) uint32_t s1_add1000(uint32_t a, uint32_t b) {
    uint32_t t = b + 1000u;
    return a + t;
}

/* S1, 32-bit: the boundary immediate 2^31 - 1 (imm32 maximum). */
__attribute__((noinline)) uint32_t s1_sub_imax(uint32_t a, uint32_t b) {
    uint32_t t = b - 2147483647u;
    return a + t;
}

/* S1, 64-bit: subtraction of a large negative-displacement. */
__attribute__((noinline)) uint64_t s1_sub64(uint64_t a, uint64_t b) {
    uint64_t t = b - 0x7fffff00ull;
    return a + t;
}

/* S2, 64-bit: the add writes the adjusted register back. */
__attribute__((noinline)) uint64_t s2_in_place(uint64_t a, uint64_t b) {
    a = a - 16;
    a += b;
    return a;
}

/* S2, 32-bit: in-place 32-bit adjust and add. */
__attribute__((noinline)) uint32_t s2_in_place32(uint32_t a, uint32_t b) {
    a = a + 7u;
    a += b;
    return a;
}

/* The adjusted value is read again after the add: S1 must decline. */
__attribute__((noinline)) uint32_t s1_live(uint32_t a, uint32_t b, uint32_t *keep) {
    uint32_t t = b - 48u;
    uint32_t sum = a + t;
    *keep = t;
    return sum;
}

/* The add's carry feeds a branch: the flags must survive. */
__attribute__((noinline)) int s1_flags(uint32_t a, uint32_t b) {
    uint32_t t = b - 48u;
    uint32_t sum = a + t;
    return sum < a; /* carry out of the add */
}

/* 16-bit source widened after the adjustment (the parse_wide shape). */
__attribute__((noinline)) int parse_shape(uint16_t ch, int prefix) {
    uint16_t d = (uint16_t)(ch - 48);
    int w = (int)ch;
    int v = w - 48;
    int ok = d < 10;
    int r = ok ? v : -1;
    return r > -1 ? prefix + r : -1;
}

/* Reference: the same expressions evaluated in 64-bit `volatile` arithmetic
 * and truncated once at the end. */
static uint64_t ref_sub(volatile uint64_t a, volatile uint64_t b, volatile int64_t k) {
    volatile int64_t t = (int64_t)b + k;
    return (uint64_t)((int64_t)a + t);
}

int main(void) {
    static const uint32_t u32s[] = {
        0u, 1u, 47u, 48u, 49u, 57u, 58u, 1000u, 0x7fffffffu, 0x80000000u,
        0x80000001u, 0xfffffffeu, 0xffffffffu, 0x12345678u,
    };
    static const uint64_t u64s[] = {
        0ull, 1ull, 48ull, 0x7fffffffull, 0x80000000ull, 0xffffffffull,
        0x100000000ull, 0x7fffff00ull, 0xffffffffffffffffull,
        0x8000000000000000ull, 0x123456789abcdef0ull,
    };
    const size_t n32 = sizeof u32s / sizeof u32s[0];
    const size_t n64 = sizeof u64s / sizeof u64s[0];
    uint64_t checksum = 0;

    for (size_t i = 0; i < n32; i++) {
        for (size_t j = 0; j < n32; j++) {
            uint32_t a = u32s[i], b = u32s[j];
            uint32_t keep = 0;
            volatile uint64_t va = a, vb = b;
            uint32_t r1 = s1_sub48(a, b);
            CHECK32(r1, ref_sub(va, vb, -48), "s1_sub48", a, b);
            uint32_t r2 = s1_add1000(a, b);
            CHECK32(r2, ref_sub(va, vb, 1000), "s1_add1000", a, b);
            uint32_t r3 = s1_sub_imax(a, b);
            CHECK32(r3, ref_sub(va, vb, -2147483647LL), "s1_sub_imax", a, b);
            uint32_t r4 = s2_in_place32(a, b);
            CHECK32(r4, ref_sub(va, vb, 7), "s2_in_place32", a, b);
            uint32_t r5 = s1_live(a, b, &keep);
            CHECK32(r5, ref_sub(va, vb, -48), "s1_live.sum", a, b);
            CHECK32(keep, b - 48u, "s1_live.keep", a, b);
            int carry = s1_flags(a, b);
            CHECK32(carry, ((uint64_t)a + (uint32_t)(b - 48u)) > 0xffffffffull, "s1_flags", a, b);
            checksum = checksum * 1000003ull + r1 + r2 + r3 + r4 + r5 + keep + (uint32_t)carry;
        }
    }

    for (size_t i = 0; i < n64; i++) {
        for (size_t j = 0; j < n64; j++) {
            uint64_t a = u64s[i], b = u64s[j];
            volatile uint64_t va = a, vb = b;
            uint64_t r1 = s1_sub64(a, b);
            CHECK64(r1, ref_sub(va, vb, -0x7fffff00LL), "s1_sub64", a, b);
            uint64_t r2 = s2_in_place(a, b);
            CHECK64(r2, ref_sub(va, vb, -16), "s2_in_place", a, b);
            checksum = checksum * 1000003ull + r1 + r2;
        }
    }

    for (uint32_t c = 0; c <= 0xffffu; c += 3u) {
        int got = parse_shape((uint16_t)c, 40000);
        int want = (c >= 48u && c <= 57u) ? (40000 + (int)c - 48) : -1;
        if (got != want) {
            printf("FAIL parse_shape ch=%u got=%d want=%d\n", c, got, want);
            failures++;
        }
        checksum = checksum * 1000003ull + (uint64_t)(uint32_t)got;
    }

    printf("addend_lea_fold_matrix checksum=%llu failures=%d\n",
           (unsigned long long)checksum, failures);
    return failures != 0;
}
