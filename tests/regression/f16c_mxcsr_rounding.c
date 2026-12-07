/* MXCSR-controlled binary32 -> binary16 rounding (VCVTPS2PH, imm8[2] = 1).
 *
 * The immediate bit 2 selects MXCSR.RC instead of imm8[1:0]. Three properties
 * are checked, each against the software reference in
 * tests/intrinsics/f16_softref.h (never against another compiler):
 *
 *   const_loop  a loop-invariant input converted once per rounding mode. A
 *               compiler that hoists the conversion out of the loop, past the
 *               _MM_SET_ROUNDING_MODE that changes the result, is wrong here.
 *               (GCC 16.2 -O2 and Clang 23.1.7 -O2 are wrong on this exact
 *               loop: they return the nearest-even value for round-up.)
 *   grid        the narrowing grid of f16c_scalar.c, converted under each
 *               mode, in the 128-bit and 256-bit forms. Lane i of the 256-bit
 *               result must equal lane i%4 of the 128-bit result of its half.
 *   upper       VEX.128 with a register destination zeroes bits MAXVL-1:64
 *               (Intel SDM, VCVTPS2PH): lanes 4..7 of the 128-bit result are 0.
 *
 * The program leaves MXCSR at round-to-nearest, as it found it.
 *
 * Prints one line per property and "mxcsr_mismatches N" (the total); returns 1
 * when N is nonzero.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../intrinsics/f16_softref.h"

static const unsigned modes_csr[4] = {_MM_ROUND_NEAREST, _MM_ROUND_DOWN, _MM_ROUND_UP,
                                      _MM_ROUND_TOWARD_ZERO};

static uint32_t bits_of(float f) {
    uint32_t u;
    memcpy(&u, &f, sizeof u);
    return u;
}

static float float_of(uint32_t u) {
    float f;
    memcpy(&f, &u, sizeof f);
    return f;
}

/* Constant inputs: exact ties, one ulp either side of a tie, the largest finite
 * half, the first values past it, and the smallest subnormal half boundary. */
static const float const_inputs[] = {
    1.00048828125f,          /* 1 + 2^-11: exact tie between 1.0 and 1 + 2^-10 */
    0x1.002002p+0f,          /* the float just above that tie (0x3f801001) */
    1.0004882f,              /* the float just below it (0x3f800fff) */
    -1.00048828125f,         /* the same tie, negative */
    65504.0f,                /* largest finite half */
    65519.0f,                /* rounds to 65504 nearest, to 65504 down, to inf up */
    65520.0f,                /* the nearest-even tie that rounds to infinity */
    0x1.0p-24f,              /* smallest subnormal half */
    0x1.8p-25f,              /* 0.75 of the smallest subnormal: above the tie, rounds up */
    0x1.0p-25f,              /* exactly half the smallest subnormal: a tie, rounds to even (0) */
};

static unsigned const_loop_mismatches(void) {
    unsigned bad = 0;
    for (unsigned i = 0; i < sizeof const_inputs / sizeof const_inputs[0]; i++) {
        for (int m = 0; m < 4; m++) {
            _MM_SET_ROUNDING_MODE(modes_csr[m]);
            uint16_t got = (uint16_t)_mm_extract_epi16(_mm_cvtps_ph(_mm_set_ss(const_inputs[i]), 4), 0);
            uint16_t want = ref_f2h_bits(bits_of(const_inputs[i]), m);
            if (got != want)
                bad++;
        }
    }
    return bad;
}

static unsigned grid_mismatches(unsigned *lane_bad) {
    static const uint32_t lows[] = {0x0000, 0x0800, 0x07ff, 0x0fff,
                                    0x1000, 0x1001, 0x17ff, 0x1fff};
    unsigned bad = 0;
    float lane[8];
    for (uint32_t sign = 0; sign < 2; sign++)
        for (uint32_t exp = 0; exp < 256; exp++)
            for (uint32_t hi = 0; hi < 64; hi++)
                for (unsigned li = 0; li < sizeof lows / sizeof lows[0]; li++) {
                    uint32_t base = (sign << 31) | (exp << 23) | (hi << 17) | lows[li];
                    for (unsigned i = 0; i < 8; i++)
                        lane[i] = float_of(base + i);
                    __m256 v = _mm256_loadu_ps(lane);
                    for (int m = 0; m < 4; m++) {
                        _MM_SET_ROUNDING_MODE(modes_csr[m]);
                        __m128i r256 = _mm256_cvtps_ph(v, 4);
                        __m128i rlo = _mm_cvtps_ph(_mm256_castps256_ps128(v), 4);
                        __m128i rhi = _mm_cvtps_ph(_mm256_extractf128_ps(v, 1), 4);
                        uint16_t w256[8], wlo[8], whi[8];
                        _mm_storeu_si128((__m128i *)w256, r256);
                        _mm_storeu_si128((__m128i *)wlo, rlo);
                        _mm_storeu_si128((__m128i *)whi, rhi);
                        for (unsigned i = 0; i < 8; i++) {
                            uint16_t want = ref_f2h_bits(bits_of(lane[i]), m);
                            if (w256[i] != want) {
                                bad++;
                            }
                        }
                        for (unsigned j = 0; j < 4; j++) {
                            if (w256[j] != wlo[j] || w256[4 + j] != whi[j]) {
                                bad++;
                                (*lane_bad)++;
                            }
                        }
                    }
                }
    return bad;
}

static unsigned upper_violations(void) {
    unsigned bad = 0;
    float probe[4] = {1.5f, -2.25f, 65504.0f, 0x1.0p-24f};
    for (int m = 0; m < 4; m++) {
        _MM_SET_ROUNDING_MODE(modes_csr[m]);
        __m128i r = _mm_cvtps_ph(_mm_loadu_ps(probe), 4);
        /* The lane index is an immediate, so the four extracts are spelled out. */
        bad += (_mm_extract_epi16(r, 4) != 0) + (_mm_extract_epi16(r, 5) != 0) +
               (_mm_extract_epi16(r, 6) != 0) + (_mm_extract_epi16(r, 7) != 0);
    }
    return bad;
}

int main(void) {
    _MM_SET_ROUNDING_MODE(_MM_ROUND_NEAREST);
    unsigned lane_bad = 0;
    unsigned c = const_loop_mismatches();
    unsigned g = grid_mismatches(&lane_bad);
    unsigned u = upper_violations();
    _MM_SET_ROUNDING_MODE(_MM_ROUND_NEAREST);

    printf("const_loop_mismatches %u\n", c);
    printf("grid_mismatches %u (lane-split disagreements %u)\n", g, lane_bad);
    printf("upper_violations %u\n", u);
    unsigned total = c + g + u;
    printf("mxcsr_mismatches %u\n", total);
    return total ? 1 : 0;
}
