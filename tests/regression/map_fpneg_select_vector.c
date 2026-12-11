// Map-grammar FP-neg contract (MapExpr::FpNeg): the if-converted
//     dst[i] = src[i] > 0 ? src[i] : -src[i]
// shape must parse as Select(Cmp, Load, FpNeg(Load)) and vectorize with the
// exact IEEE sign-bit flip (xorps against a broadcast -0.0), NOT Sub(0, x).
//
// The distinguishing cases, all bit-exact against the gcc-16 oracle:
//   * negate(+0.0) = -0.0        (Sub(0, x) would give +0.0)
//   * negate(-0.0) = +0.0
//   * negate(qNaN) flips ONLY the sign bit (payload preserved)
//   * negate(+-Inf) flips the sign bit
//   * the select's +0.0 input takes the FALSE arm (0.0 > 0 is false), so
//     k_abs32(+0.0) = -0.0 — the C ternary is NOT true abs() and the
//     vector form must reproduce that exactly.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define N 300

static float f32src[N], f32dst[N];
static double f64src[N], f64dst[N];

__attribute__((noinline)) void k_abs32(void) {
    for (int i = 0; i < N; i++) f32dst[i] = f32src[i] > 0 ? f32src[i] : -f32src[i];
}

__attribute__((noinline)) void k_abs64(void) {
    for (int i = 0; i < N; i++) f64dst[i] = f64src[i] > 0 ? f64src[i] : -f64src[i];
}

// Same shape through explicit value copies (the covered-load rewrite leaves
// Copy chains around the if-converted body; the map parser must follow them).
__attribute__((noinline)) void k_abs32_copies(void) {
    for (int i = 0; i < N; i++) {
        float v = f32src[i];
        float w = v;
        float neg = -w;
        f32dst[i] = w > 0 ? w : neg;
    }
}

// Plain unary negation map (MapExpr::FpNeg at the root).
__attribute__((noinline)) void k_neg32(void) {
    for (int i = 0; i < N; i++) f32dst[i] = -f32src[i];
}

static uint32_t bits32(float x) {
    uint32_t u;
    memcpy(&u, &x, 4);
    return u;
}

static uint64_t bits64(double x) {
    uint64_t u;
    memcpy(&u, &x, 8);
    return u;
}

static int failures;

static float f32_from_bits(uint32_t u) {
    float x;
    memcpy(&x, &u, 4);
    return x;
}

static double f64_from_bits(uint64_t u) {
    double x;
    memcpy(&x, &u, 8);
    return x;
}

static void expect32(const char *what, int idx, float got, uint32_t want) {
    uint32_t g = bits32(got);
    if (g != want) {
        printf("FAIL %s[%d]: got %08x want %08x\n", what, idx, g, want);
        failures++;
    }
}

static void expect64(const char *what, int idx, double got, uint64_t want) {
    uint64_t g = bits64(got);
    if (g != want) {
        printf("FAIL %s[%d]: got %016llx want %016llx\n", what, idx,
               (unsigned long long)g, (unsigned long long)want);
        failures++;
    }
}

int main(void) {
    // Seed: the first 8 lanes carry the IEEE edge cases, the rest are a
    // deterministic value mix (positive, negative, zero, subnormal).
    memset(f32src, 0, sizeof f32src);
    for (int i = 8; i < N; i++) {
        f32src[i] = (i & 1 ? -1.0f : 1.0f) * (float)(i * 7 % 61) * 0.25f;
        if (i % 13 == 0) f32src[i] = 0.0f;
    }
    f32src[0] = 0.0f;                       // +0.0  -> false arm -> -0.0
    f32src[1] = -0.0f;                      // -0.0  -> false arm -> +0.0
    f32src[2] = 1.0e-45f;                   // +subnormal -> true arm (unchanged)
    f32src[3] = -1.0e-45f;                  // -subnormal -> false arm -> +subnormal
    f32src[4] = 3.402823466e+38f;           // +FLT_MAX -> true arm
    f32src[5] = -3.402823466e+38f;          // -FLT_MAX -> false arm -> +FLT_MAX
    f32src[6] = f32_from_bits(0x7fc00001u); // qNaN payload 1 -> false arm -> sign flip
    f32src[7] = f32_from_bits(0x7f800000u); // +Inf -> true arm

    for (int i = 0; i < N; i++) {
        f64src[i] = (double)f32src[i];
    }
    f64src[6] = f64_from_bits(0x7ff8000000000001ull);

    k_abs32();
    for (int i = 0; i < N; i++) {
        uint32_t want = bits32(f32src[i] > 0 ? f32src[i] : -f32src[i]);
        expect32("abs32", i, f32dst[i], want);
    }
    // Pin the exact IEEE spellings the vector form must reproduce.
    expect32("abs32(+0)", 0, f32dst[0], 0x80000000u);   // -0.0
    expect32("abs32(-0)", 1, f32dst[1], 0x00000000u);   // +0.0
    expect32("abs32(+sub)", 2, f32dst[2], 0x00000001u); // unchanged
    expect32("abs32(-sub)", 3, f32dst[3], 0x00000001u); // sign flip
    expect32("abs32(+max)", 4, f32dst[4], 0x7f7fffffu); // unchanged
    expect32("abs32(-max)", 5, f32dst[5], 0x7f7fffffu); // sign flip
    expect32("abs32(qNaN)", 6, f32dst[6], 0xffc00001u); // sign flip, payload kept
    expect32("abs32(+inf)", 7, f32dst[7], 0x7f800000u); // unchanged

    k_abs32_copies();
    for (int i = 0; i < N; i++) {
        uint32_t want = bits32(f32src[i] > 0 ? f32src[i] : -f32src[i]);
        expect32("abs32c", i, f32dst[i], want);
    }

    k_abs64();
    for (int i = 0; i < N; i++) {
        uint64_t want = bits64(f64src[i] > 0 ? f64src[i] : -f64src[i]);
        expect64("abs64", i, f64dst[i], want);
    }
    expect64("abs64(+0)", 0, f64dst[0], 0x8000000000000000ull);
    expect64("abs64(-0)", 1, f64dst[1], 0x0000000000000000ull);
    expect64("abs64(qNaN)", 6, f64dst[6], 0xfff8000000000001ull);

    k_neg32();
    for (int i = 0; i < N; i++) {
        expect32("neg32", i, f32dst[i], bits32(-f32src[i]));
    }
    expect32("neg32(+0)", 0, f32dst[0], 0x80000000u);
    expect32("neg32(-0)", 1, f32dst[1], 0x00000000u);

    if (failures) {
        printf("%d failures\n", failures);
        return 1;
    }
    printf("ok %08x %016llx\n", bits32(f32dst[30]),
           (unsigned long long)bits64(f64dst[30]));
    return 0;
}
