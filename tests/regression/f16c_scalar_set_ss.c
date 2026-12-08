/* Scalar lane construction and the scalar F16C converts, checked bit for bit.
 *
 * _mm_set_ss(x) is the vector (__m128){x, 0, 0, 0}. Lowering it must keep
 * lane 0 exactly x (every bit, including the sign of zero and NaN payloads)
 * and zero lanes 1..3. _cvtss_sh(x, imm) with a fixed rounding immediate
 * (imm8[2] = 0, so MXCSR is not read) must equal the binary16 result of the
 * software reference in tests/intrinsics/f16_softref.h. Both are checked on
 * non-constant inputs read from an array, so no compiler can fold them away.
 *
 * Inputs: an edge table (zeros of both signs, subnormals and the normal/
 * subnormal boundary, the binary16 overflow and underflow boundaries, infinities,
 * quiet and signalling NaNs with payloads) plus 2^20 pseudo-random 32-bit
 * patterns from a fixed LCG, so the run is deterministic.
 *
 * Prints one line per property and "scalar_f16c_mismatches N" (the total);
 * returns 1 when N is nonzero.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../intrinsics/f16_softref.h"

#define RANDOM_INPUTS (1u << 20)

static const uint32_t edges[] = {
    0x00000000u, 0x80000000u,                 /* +0, -0 */
    0x00000001u, 0x80000001u,                 /* smallest binary32 subnormal */
    0x33000000u, 0x33000001u,                 /* 2^-25: the smallest binary16 rounding edge */
    0x387fe000u, 0x387fffffu,                 /* largest binary16 subnormal region */
    0x38800000u, 0x38800001u,                 /* 2^-14: smallest normal binary16 */
    0x3f801000u, 0x3f801001u, 0x3f800fffu,    /* ties and neighbours at 1.0 */
    0x477fe000u, 0x477fefffu, 0x47800000u,    /* 65504, just below 65520, 65536 */
    0x7f800000u, 0xff800000u,                 /* +inf, -inf */
    0x7fc00000u, 0xffc00000u,                 /* quiet NaN, negative quiet NaN */
    0x7f800001u, 0x7fa00000u, 0xffbfffffu,    /* signalling NaNs and a payload */
};
#define NEDGES ((unsigned)(sizeof edges / sizeof edges[0]))

static uint32_t inputs[NEDGES + RANDOM_INPUTS];
static uint32_t bits_of(float f) { uint32_t u; memcpy(&u, &f, 4); return u; }
static float float_of(uint32_t u) { float f; memcpy(&f, &u, 4); return f; }

static uint32_t set_ss_mismatches;
static uint32_t cvt_mismatches[4];

/* Lane 0 is x exactly; lanes 1..3 are +0. */
static void check_set_ss(uint32_t u) {
    float out[4] __attribute__((aligned(16)));
    _mm_storeu_ps(out, _mm_set_ss(float_of(u)));
    if (bits_of(out[0]) != u || bits_of(out[1]) != 0 || bits_of(out[2]) != 0 ||
        bits_of(out[3]) != 0) {
        if (set_ss_mismatches < 8)
            printf("set_ss FAIL input=%08x lanes=%08x %08x %08x %08x\n", u,
                   bits_of(out[0]), bits_of(out[1]), bits_of(out[2]), bits_of(out[3]));
        set_ss_mismatches++;
    }
}

/* Each rounding immediate is a literal, as _cvtss_sh requires. */
static void check_cvt(uint32_t u) {
    float x = float_of(u);
    uint16_t r[4];
    r[0] = (uint16_t)_cvtss_sh(x, 0);
    r[1] = (uint16_t)_cvtss_sh(x, 1);
    r[2] = (uint16_t)_cvtss_sh(x, 2);
    r[3] = (uint16_t)_cvtss_sh(x, 3);
    for (int m = 0; m < 4; m++) {
        uint16_t want = ref_f2h_bits(u, m);
        if (r[m] != want) {
            if (cvt_mismatches[m] < 8)
                printf("cvtss_sh FAIL mode=%d input=%08x got=%04x want=%04x\n", m, u, r[m], want);
            cvt_mismatches[m]++;
        }
    }
}

/* The same conversions inside a loop whose trip count is not a multiple of
 * the vector width, so the scalar tail form is exercised. */
static uint32_t tail_mismatches;
static void check_tail_loop(void) {
    enum { N = 37 };
    uint16_t out[N];
    for (int i = 0; i < N; i++) out[i] = (uint16_t)_cvtss_sh(float_of(inputs[i]), 0);
    for (int i = 0; i < N; i++) {
        uint16_t want = ref_f2h_bits(inputs[i], REF_RN);
        if (out[i] != want) tail_mismatches++;
    }
}

int main(void) {
    unsigned n = 0;
    for (unsigned i = 0; i < NEDGES; i++) inputs[n++] = edges[i];
    uint32_t s = 0x9e3779b9u;
    for (unsigned i = 0; i < RANDOM_INPUTS; i++) {
        s = s * 1664525u + 1013904223u;
        inputs[n++] = s;
    }

    for (unsigned i = 0; i < n; i++) check_set_ss(inputs[i]);
    for (unsigned i = 0; i < n; i++) check_cvt(inputs[i]);
    check_tail_loop();

    uint32_t cvt_total = cvt_mismatches[0] + cvt_mismatches[1] + cvt_mismatches[2] +
                         cvt_mismatches[3];
    printf("set_ss lanes: %u inputs, %u mismatches\n", n, set_ss_mismatches);
    printf("cvtss_sh modes 0..3: %u inputs x 4, %u mismatches\n", n, cvt_total);
    printf("cvtss_sh tail loop: %u mismatches\n", tail_mismatches);
    uint32_t total = set_ss_mismatches + cvt_total + tail_mismatches;
    printf("scalar_f16c_mismatches %u\n", total);
    return total != 0;
}
