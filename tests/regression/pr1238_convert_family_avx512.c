/* Regression: AVX-512 integer narrowing (truncating, signed and unsigned
 * saturating) and float<->integer conversions, in the 512-bit forms and the
 * AVX-512VL 256-bit forms, with mask and maskz variants.
 *
 * Expected values come from scalar models of the Intel SDM definitions:
 *   vpmov{q,d,w}{b,w,d}      truncate to the low bits
 *   vpmovs*                  signed saturation of a signed source
 *   vpmovus*                 unsigned saturation of an unsigned source
 *   vcvt*pd/ps -> int        round per MXCSR (nearest-even) or truncate (cvtt)
 *   vcvt int64 -> pd/ps      round to nearest, ties to even
 * Inputs are chosen in range so no result is the "integer indefinite" value.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>
#include <stdint.h>

static int failures;

#define CHECK(cond, ...)                                    \
    do {                                                    \
        if (!(cond)) {                                      \
            failures++;                                     \
            if (failures <= 40) {                           \
                printf("FAIL %s:%d: ", __FILE__, __LINE__); \
                printf(__VA_ARGS__);                        \
                printf("\n");                               \
            }                                               \
        }                                                   \
    } while (0)

static int64_t sat_s(int64_t v, int64_t lo, int64_t hi)
{
    return v < lo ? lo : v > hi ? hi : v;
}

static uint64_t sat_u(uint64_t v, uint64_t hi)
{
    return v > hi ? hi : v;
}

static void test_integer_narrowing(void)
{
    int64_t q[8] = {0x123456789abcdefLL, -1LL, 200LL, -200LL,
                    0x7fffffffffffffffLL, (int64_t)0x8000000000000000ULL, 127LL, -129LL};
    int32_t d[16];
    for (int i = 0; i < 16; i++) d[i] = (i % 2) ? -1000 * i : 1000 * i + 77;
    d[3] = 300; d[5] = -300; d[7] = 65535; d[9] = 70000; d[11] = -70000;

    __m512i vq = _mm512_loadu_si512((const void *)q);
    __m512i vd = _mm512_loadu_si512((const void *)d);
    uint8_t b8[16];
    uint16_t w16[16];
    int32_t d32[16];
    int64_t q64[8];

    /* Truncating: low bytes of each qword. */
    _mm_storeu_si128((__m128i *)b8, _mm512_cvtepi64_epi8(vq));
    for (int i = 0; i < 8; i++) CHECK(b8[i] == (uint8_t)(q[i] & 0xff), "cvtepi64_epi8 lane %d", i);

    /* Truncating: low 32 bits of each qword. */
    _mm256_storeu_si256((__m256i *)d32, _mm512_cvtepi64_epi32(vq));
    for (int i = 0; i < 8; i++) CHECK((uint32_t)d32[i] == (uint32_t)(q[i] & 0xffffffffu), "cvtepi64_epi32 lane %d", i);

    /* Signed saturation to 8 bits. */
    _mm_storeu_si128((__m128i *)b8, _mm512_cvtsepi32_epi8(vd));
    for (int i = 0; i < 16; i++) {
        int64_t s = sat_s(d[i], -128, 127);
        CHECK(b8[i] == (uint8_t)(int8_t)s, "cvtsepi32_epi8 lane %d", i);
    }

    /* Unsigned saturation: the source is read as unsigned, so a negative
     * qword is a huge value and saturates to 255; values above 255 saturate
     * to 255 and 0..255 pass through. */
    _mm_storeu_si128((__m128i *)b8, _mm512_cvtusepi64_epi8(vq));
    for (int i = 0; i < 8; i++) {
        uint64_t u = sat_u((uint64_t)q[i], 255);
        CHECK(b8[i] == (uint8_t)u, "cvtusepi64_epi8 lane %d", i);
    }

    /* Signed saturation to 16 bits, from 32-bit lanes. */
    _mm256_storeu_si256((__m256i *)w16, _mm512_cvtsepi32_epi16(vd));
    for (int i = 0; i < 16; i++) {
        int64_t s = sat_s(d[i], -32768, 32767);
        CHECK((int16_t)w16[i] == (int16_t)s, "cvtsepi32_epi16 lane %d", i);
    }

    /* Truncating 32 -> 16. */
    _mm256_storeu_si256((__m256i *)w16, _mm512_cvtepi32_epi16(vd));
    for (int i = 0; i < 16; i++)
        CHECK(w16[i] == (uint16_t)(d[i] & 0xffff), "cvtepi32_epi16 lane %d", i);

    /* Mask forms: unselected lanes keep src; maskz forms zero them. */
    __m128i src8 = _mm_set1_epi8(0x5A);
    __mmask16 k = 0xA35C;
    _mm_storeu_si128((__m128i *)b8, _mm512_mask_cvtsepi32_epi8(src8, k, vd));
    for (int i = 0; i < 16; i++) {
        uint8_t want = ((k >> i) & 1) ? (uint8_t)(int8_t)sat_s(d[i], -128, 127) : 0x5A;
        CHECK(b8[i] == want, "mask_cvtsepi32_epi8 lane %d", i);
    }
    _mm_storeu_si128((__m128i *)b8, _mm512_maskz_cvtsepi32_epi8(k, vd));
    for (int i = 0; i < 16; i++) {
        uint8_t want = ((k >> i) & 1) ? (uint8_t)(int8_t)sat_s(d[i], -128, 127) : 0;
        CHECK(b8[i] == want, "maskz_cvtsepi32_epi8 lane %d", i);
    }

    __m256i src32 = _mm256_set1_epi32(-5);
    __mmask8 k8 = 0x69;
    _mm256_storeu_si256((__m256i *)d32, _mm512_mask_cvtepi64_epi32(src32, k8, vq));
    for (int i = 0; i < 8; i++) {
        int32_t want = ((k8 >> i) & 1) ? (int32_t)(q[i] & 0xffffffffLL) : -5;
        CHECK(d32[i] == want, "mask_cvtepi64_epi32 lane %d", i);
    }

    /* Round-trip through int64 storage to check the full 64-bit result. */
    _mm512_storeu_si512((void *)q64, vq);
    for (int i = 0; i < 8; i++) CHECK(q64[i] == q[i], "load/store qword %d", i);
}

static void test_float_int_conversion(void)
{
    double p[8] = {2.5, 3.5, -2.5, 2.9, -2.9, 0.5, 1.5, 100.75};
    __m512d vp = _mm512_loadu_pd(p);
    int64_t i64[8];
    uint32_t u32[8];

    /* cvtt truncates toward zero. */
    _mm512_storeu_si512((void *)i64, _mm512_cvttpd_epi64(vp));
    for (int i = 0; i < 8; i++) CHECK(i64[i] == (int64_t)p[i], "cvttpd_epi64 lane %d", i);

    /* Non-truncating forms round to nearest, ties to even (default MXCSR). */
    _mm256_storeu_si256((__m256i *)u32, _mm512_cvtpd_epu32(vp));
    /* Negative inputs convert to unsigned as the nearest-even value
     * (-2.5 -> -2) would be out of range, so only the non-negative lanes
     * are checked here. */
    static const uint32_t want_u[8] = {2, 4, 0, 3, 0, 0, 2, 101};
    static const int skip_u[8] = {0, 0, 1, 0, 1, 0, 0, 0};
    for (int i = 0; i < 8; i++)
        if (!skip_u[i]) CHECK(u32[i] == want_u[i], "cvtpd_epu32 lane %d got %u", i, u32[i]);

    /* int64 -> double: 2^53 + 1 is a tie and rounds to even (2^53). */
    int64_t big[8] = {(int64_t)9007199254740993LL, -9007199254740993LL, 1, -1,
                      0, 5, -7, 123456789012345LL};
    double dd[8];
    _mm512_storeu_pd(dd, _mm512_cvtepi64_pd(_mm512_loadu_si512((const void *)big)));
    for (int i = 0; i < 8; i++) CHECK(dd[i] == (double)big[i], "cvtepi64_pd lane %d", i);

    /* unsigned 64 -> float on the 256-bit form. */
    uint64_t ub[4] = {0xffffffffffffffffULL, 1ULL << 63, 12345ULL, 0ULL};
    float ff[4];
    _mm_storeu_ps(ff, _mm256_cvtepu64_ps(_mm256_loadu_si256((const __m256i *)ub)));
    for (int i = 0; i < 4; i++) CHECK(ff[i] == (float)ub[i], "cvtepu64_ps lane %d", i);

#if defined(__AVX512VL__)
    /* 256-bit AVX-512VL narrowing: 4 qwords to 4 signed-saturated bytes. */
    int64_t v4[4] = {300, -300, 42, -128};
    uint8_t b4[16];
    _mm_storeu_si128((__m128i *)b4, _mm256_cvtsepi64_epi8(_mm256_loadu_si256((const __m256i *)v4)));
    CHECK(b4[0] == 127 && b4[1] == 0x80 && b4[2] == 42 && b4[3] == 0x80, "256 cvtsepi64_epi8");
#endif
}

int main(void)
{
    /* The AVX-512 lowering runs only where the host has these features; a
     * host without them reports a skip, the same convention as the other
     * runtime AVX-512 tests. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw") || !__builtin_cpu_supports("avx512cd") || !__builtin_cpu_supports("avx512dq") || !__builtin_cpu_supports("avx512vl")) {
        printf("SKIP host lacks AVX-512F AVX-512BW AVX-512CD AVX-512DQ AVX-512VL\n");
        return 0;
    }
    test_integer_narrowing();
    test_float_int_conversion();

    if (failures == 0)
        printf("all checks passed\n");
    else
        printf("%d failures\n", failures);
    return failures != 0;
}
