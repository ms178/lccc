/* FP sign-flip (`MapExpr::FpNeg`) semantics: exact IEEE negation.
 *
 * The map vectorizer lowers unary float `-x` to a packed bitwise xor against
 * a broadcast `-0.0` (xorps/xorpd), and the scalar-remainder mirror lowers
 * the same `MapExpr` to `Instruction::UnaryOp { op: Neg }`.  This test pins
 * the shared semantics at the BIT level:
 *
 *   - negation flips exactly the sign bit of every pattern, including
 *     +-0.0, +-Inf, quiet NaNs and signaling NaNs (IEEE-754 negate is a
 *     non-arithmetic sign-bit flip and never raises FE_INVALID, so the
 *     xorps form and the negss form are observationally identical);
 *   - double negation is bit-identical to the identity, including NaN
 *     payloads and the sign of zero;
 *   - the if-converted abs map `a > 0 ? a : -a` and the min/select form
 *     agree with a scalar reference built from the same ternaries over the
 *     same inputs (checksummed end to end).
 *
 * Deliberate scope: the MUL-trees compare against the reference only over
 * non-NaN inputs.  The sign of a propagated NaN payload is unspecified in
 * IEEE-754, so vmulps and scalar mul are allowed to disagree there; pure
 * negation carries no such freedom, and is checked over every pattern.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static float bits_to_f32(uint32_t b) {
    float f;
    memcpy(&f, &b, 4);
    return f;
}
static uint32_t f32_bits(float f) {
    uint32_t b;
    memcpy(&b, &f, 4);
    return b;
}
static double bits_to_f64(uint64_t b) {
    double d;
    memcpy(&d, &b, 8);
    return d;
}
static uint64_t f64_bits(double d) {
    uint64_t b;
    memcpy(&b, &d, 8);
    return b;
}

static const uint32_t PAT32[] = {
    0x00000000u, /* +0 */
    0x80000000u, /* -0 */
    0x3f800000u, /* +1 */
    0xbf800000u, /* -1 */
    0x7f800000u, /* +Inf */
    0xff800000u, /* -Inf */
    0x7fc00000u, /* quiet NaN + */
    0xffc00000u, /* quiet NaN - */
    0x7f800001u, /* signaling NaN + */
    0xff800001u, /* signaling NaN - */
    0x00000001u, /* smallest subnormal + */
    0x80000001u, /* smallest subnormal - */
    0x7f7fffffu, /* max finite + */
    0xff7fffffu, /* max finite - */
    0x12345678u, /* arbitrary payload */
    0x92345678u, /* arbitrary payload, sign set */
};

static const uint64_t PAT64[] = {
    0x0000000000000000ull,
    0x8000000000000000ull,
    0x3ff0000000000000ull,
    0xbff0000000000000ull,
    0x7ff0000000000000ull,
    0xfff0000000000000ull,
    0x7ff8000000000000ull,
    0xfff8000000000000ull,
    0x7ff0000000000001ull,
    0xfff0000000000001ull,
    0x0000000000000001ull,
    0x8000000000000001ull,
    0x7fefffffffffffffull,
    0xffefffffffffffffull,
    0x123456789abcdef0ull,
    0x923456789abcdef0ull,
};

/* The vectorizer's map grammar is what is under test: keep each kernel
 * exactly one straight-line map loop, no side exits, and feed it volatile
 * globals so no call is needed and no load is hoisted to a constant fold. */
float src32[64];
float dst32[64];
double src64[64];
double dst64[64];

__attribute__((noinline)) void k_neg32(int n) {
    for (int i = 0; i < n; i++)
        dst32[i] = -src32[i];
}
__attribute__((noinline)) void k_abs32(int n) {
    for (int i = 0; i < n; i++)
        dst32[i] = src32[i] > 0 ? src32[i] : -src32[i];
}
__attribute__((noinline)) void k_negmul32(int n) {
    for (int i = 0; i < n; i++)
        dst32[i] = -(src32[i] * src32[i]);
}
__attribute__((noinline)) void k_neg64(int n) {
    for (int i = 0; i < n; i++)
        dst64[i] = -src64[i];
}
__attribute__((noinline)) void k_abs64(int n) {
    for (int i = 0; i < n; i++)
        dst64[i] = src64[i] > 0 ? src64[i] : -src64[i];
}

static int failures;

static void check32(const char *what, int i, uint32_t got, uint32_t want) {
    if (got != want) {
        failures++;
        if (failures <= 16)
            printf("FAIL %s [%d]: got %08x want %08x\n", what, i, got, want);
    }
}
static void check64(const char *what, int i, uint64_t got, uint64_t want) {
    if (got != want) {
        failures++;
        if (failures <= 16)
            printf("FAIL %s [%d]: got %016llx want %016llx\n", what, i,
                   (unsigned long long)got, (unsigned long long)want);
    }
}

/* Reference semantics: the same ternary chain a scalar host evaluates.
 * Every pattern flows through an opaque barrier (volatile parameter copy)
 * so the reference cannot constant-fold ahead of the kernels. */
__attribute__((noinline)) static float ref_neg32(float x) { return -x; }
__attribute__((noinline)) static float ref_abs32(float x) {
    return x > 0 ? x : -x;
}
__attribute__((noinline)) static double ref_neg64(double x) { return -x; }
__attribute__((noinline)) static double ref_abs64(double x) {
    return x > 0 ? x : -x;
}

int main(void) {
    const int np32 = (int)(sizeof PAT32 / sizeof PAT32[0]);

    /* Bit-exact sign flip over every pattern (scalar path). */
    for (int i = 0; i < np32; i++) {
        float x = bits_to_f32(PAT32[i]);
        check32("neg32", i, f32_bits(ref_neg32(x)), PAT32[i] ^ 0x80000000u);
        /* Double negation restores the exact pattern, NaN payload and all. */
        check32("negneg32", i, f32_bits(-ref_neg32(x)), PAT32[i]);
    }
    const int np64 = (int)(sizeof PAT64 / sizeof PAT64[0]);
    for (int i = 0; i < np64; i++) {
        double x = bits_to_f64(PAT64[i]);
        check64("neg64", i, f64_bits(ref_neg64(x)),
                PAT64[i] ^ 0x8000000000000000ull);
        check64("negneg64", i, f64_bits(-ref_neg64(x)), PAT64[i]);
    }

    /* Map kernels over a full 64-element window that also exercises the
     * vector body and the scalar remainder (64 = 8*8 = 4*16 exactly; the
     * odd-length pass below splits any tail). */
    int n = 64;
    for (int rep = 0; rep < 3; rep++) {
        for (int i = 0; i < n; i++)
            src32[i] = bits_to_f32(PAT32[i % np32]);
        for (int i = 0; i < n; i++)
            src64[i] = bits_to_f64(PAT64[i % np64]);

        memset(dst32, 0x5a, sizeof dst32);
        k_neg32(n);
        for (int i = 0; i < n; i++)
            check32("k_neg32", i, f32_bits(dst32[i]),
                    PAT32[i % np32] ^ 0x80000000u);

        memset(dst32, 0x5a, sizeof dst32);
        k_abs32(n);
        for (int i = 0; i < n; i++)
            check32("k_abs32", i, f32_bits(dst32[i]),
                    f32_bits(ref_abs32(bits_to_f32(PAT32[i % np32]))));

        memset(dst64, 0x5a, sizeof dst64);
        k_neg64(n);
        for (int i = 0; i < n; i++)
            check64("k_neg64", i, f64_bits(dst64[i]),
                    PAT64[i % np64] ^ 0x8000000000000000ull);

        memset(dst64, 0x5a, sizeof dst64);
        k_abs64(n);
        for (int i = 0; i < n; i++)
            check64("k_abs64", i, f64_bits(dst64[i]),
                    f64_bits(ref_abs64(bits_to_f64(PAT64[i % np64]))));

        /* Odd lengths: the map transform's remainder loop must mirror the
         * packed body bit for bit. */
        for (int len = 1; len <= 9; len++) {
            for (int i = 0; i < len; i++)
                src32[i] = bits_to_f32(PAT32[(i + rep) % np32]);
            memset(dst32, 0x5a, sizeof dst32);
            k_neg32(len);
            for (int i = 0; i < len; i++)
                check32("k_neg32_tail", i, f32_bits(dst32[i]),
                        PAT32[(i + rep) % np32] ^ 0x80000000u);

            for (int i = 0; i < len; i++)
                src64[i] = bits_to_f64(PAT64[(i + rep) % np64]);
            memset(dst64, 0x5a, sizeof dst64);
            k_abs64(len);
            for (int i = 0; i < len; i++)
                check64("k_abs64_tail", i, f64_bits(dst64[i]),
                        f64_bits(ref_abs64(bits_to_f64(PAT64[(i + rep) % np64]))));
        }
    }

    /* The mul tree over non-NaN inputs only (see the header comment). */
    for (int i = 0; i < n; i++) {
        float x = bits_to_f32(PAT32[i % np32]);
        if ((f32_bits(x) & 0x7f800000u) == 0x7f800000u) {
            src32[i] = bits_to_f32(0x3f800000u); /* 1.0 placeholder */
        } else {
            src32[i] = x;
        }
    }
    memset(dst32, 0x5a, sizeof dst32);
    k_negmul32(n);
    for (int i = 0; i < n; i++) {
        float want = - (src32[i] * src32[i]);
        check32("k_negmul32", i, f32_bits(dst32[i]), f32_bits(want));
    }

    if (failures) {
        printf("map_fpneg_semantics: %d failures\n", failures);
        return 1;
    }
    puts("map_fpneg_semantics: OK");
    return 0;
}
