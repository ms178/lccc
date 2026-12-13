/* Semantic coverage for the three AVX2 horizontal-subtract intrinsics.
 * Expected values are computed independently, including 16-bit wraparound,
 * signed saturation, 32-bit wraparound, and the per-128-bit-lane ordering.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static uint16_t sub16_bits(int16_t lhs, int16_t rhs) {
    return (uint16_t)((uint32_t)(uint16_t)lhs - (uint32_t)(uint16_t)rhs);
}

static uint16_t sub16_sat_bits(int16_t lhs, int16_t rhs) {
    int difference = (int)lhs - (int)rhs;
    if (difference > INT16_MAX) difference = INT16_MAX;
    if (difference < INT16_MIN) difference = INT16_MIN;
    return (uint16_t)(int16_t)difference;
}

static int test_words(void) {
    const int16_t a[16] = {
        INT16_MAX, INT16_MIN, INT16_MIN, INT16_MAX,
        30000, -30000, -12345, 23456,
        -1, 1, 1234, -5678, INT16_MAX, 0, INT16_MIN, 100,
    };
    const int16_t b[16] = {
        INT16_MIN, INT16_MAX, INT16_MAX, INT16_MIN,
        -30000, 30000, 23456, -12345,
        1, -1, -5678, 1234, 0, INT16_MAX, 100, INT16_MIN,
    };
    uint16_t want[16], want_sat[16], got[16];
    for (int lane = 0; lane < 2; ++lane) {
        for (int pair = 0; pair < 4; ++pair) {
            const int base = 8 * lane + 2 * pair;
            const int out_a = 8 * lane + pair;
            const int out_b = 8 * lane + 4 + pair;
            want[out_a] = sub16_bits(a[base], a[base + 1]);
            want[out_b] = sub16_bits(b[base], b[base + 1]);
            want_sat[out_a] = sub16_sat_bits(a[base], a[base + 1]);
            want_sat[out_b] = sub16_sat_bits(b[base], b[base + 1]);
        }
    }

    const __m256i va = _mm256_loadu_si256((const __m256i *)a);
    const __m256i vb = _mm256_loadu_si256((const __m256i *)b);
    _mm256_storeu_si256((__m256i *)got, _mm256_hsub_epi16(va, vb));
    if (memcmp(got, want, sizeof want) != 0) {
        fputs("_mm256_hsub_epi16 result mismatch\n", stderr);
        return 1;
    }
    _mm256_storeu_si256((__m256i *)got, _mm256_hsubs_epi16(va, vb));
    if (memcmp(got, want_sat, sizeof want_sat) != 0) {
        fputs("_mm256_hsubs_epi16 result mismatch\n", stderr);
        return 1;
    }
    return 0;
}

static int test_dwords(void) {
    const int32_t a[8] = {
        INT32_MAX, INT32_MIN, INT32_MIN, INT32_MAX,
        123456789, -987654321, -1, 1,
    };
    const int32_t b[8] = {
        INT32_MIN, INT32_MAX, INT32_MAX, INT32_MIN,
        -987654321, 123456789, 1, -1,
    };
    uint32_t want[8], got[8];
    for (int lane = 0; lane < 2; ++lane) {
        const int base = lane * 4;
        want[base + 0] = (uint32_t)a[base + 0] - (uint32_t)a[base + 1];
        want[base + 1] = (uint32_t)a[base + 2] - (uint32_t)a[base + 3];
        want[base + 2] = (uint32_t)b[base + 0] - (uint32_t)b[base + 1];
        want[base + 3] = (uint32_t)b[base + 2] - (uint32_t)b[base + 3];
    }
    const __m256i va = _mm256_loadu_si256((const __m256i *)a);
    const __m256i vb = _mm256_loadu_si256((const __m256i *)b);
    _mm256_storeu_si256((__m256i *)got, _mm256_hsub_epi32(va, vb));
    if (memcmp(got, want, sizeof want) != 0) {
        fputs("_mm256_hsub_epi32 result mismatch\n", stderr);
        return 1;
    }
    return 0;
}

int main(void) {
    return test_words() | test_dwords();
}
