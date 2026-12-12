/* Targeted semantic coverage for the AVX2 signed-saturating horizontal add.
 * The expected layout is computed independently: each 128-bit lane contains
 * four pairwise sums from a followed by four from b, with signed saturation.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static int16_t sat_add16(int16_t a, int16_t b) {
    int sum = (int)a + (int)b;
    if (sum > INT16_MAX) sum = INT16_MAX;
    if (sum < INT16_MIN) sum = INT16_MIN;
    return (int16_t)sum;
}

int main(void) {
    const int16_t a[16] = {
        32767, 1, -32768, -1, 16000, 10000, -20000, -15000,
        1234, 5678, -2345, -6789, 32767, -32768, 30000, -30000,
    };
    const int16_t b[16] = {
        -32768, -1, 32767, 1, -16000, -10000, 20000, 15000,
        -1111, -2222, 3333, 4444, 32767, 1, -32768, -1,
    };
    int16_t expected[16], actual[16];

    for (int lane = 0; lane < 2; ++lane) {
        for (int pair = 0; pair < 4; ++pair) {
            int a0 = 8 * lane + 2 * pair;
            int b0 = a0;
            expected[8 * lane + pair] = sat_add16(a[a0], a[a0 + 1]);
            expected[8 * lane + 4 + pair] = sat_add16(b[b0], b[b0 + 1]);
        }
    }

    __m256i va = _mm256_loadu_si256((const __m256i *)a);
    __m256i vb = _mm256_loadu_si256((const __m256i *)b);
    _mm256_storeu_si256((__m256i *)actual, _mm256_hadds_epi16(va, vb));
    if (memcmp(actual, expected, sizeof expected) != 0) {
        fputs("_mm256_hadds_epi16 result mismatch\n", stderr);
        return 1;
    }
    return 0;
}
