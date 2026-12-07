/* Regression: the masked VPTESTM/VPTESTNM intrinsics
 * (_mm512_mask_test{,n}_epi{8,16,32,64}_mask).
 *
 * These are declared as typed functions in GCC 16.2: the mask parameter is
 * converted to the mask type. lccc had them as macros that AND the raw
 * argument, so a non-integer mask argument (a double here) failed with
 * "invalid operands to binary &". Each variant is checked against a scalar
 * model of the SDM definition: lane i sets its bit when (a_i & b_i) is
 * nonzero (test) or zero (testn), and the result is ANDed with the mask.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

static int failures;

#define CHECK(cond, ...)                                    \
    do {                                                    \
        if (!(cond)) {                                      \
            failures++;                                     \
            printf("FAIL %s:%d: ", __FILE__, __LINE__);     \
            printf(__VA_ARGS__);                            \
            printf("\n");                                   \
        }                                                   \
    } while (0)

static unsigned long long model(const unsigned char *a, const unsigned char *b,
                                int lanes, int width, int negate)
{
    unsigned long long r = 0;
    for (int i = 0; i < lanes; i++) {
        unsigned long long x = 0;
        for (int k = 0; k < width; k++)
            x |= (unsigned long long)(a[i * width + k] & b[i * width + k]) << (8 * k);
        int nz = x != 0;
        if (nz != negate)
            r |= 1ull << i;
    }
    return r;
}

int main(void)
{
    /* The AVX-512 lowering runs only where the host has these features; a
     * host without them reports a skip, the same convention as the other
     * runtime AVX-512 tests. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw") || !__builtin_cpu_supports("avx512vl")) {
        printf("SKIP host lacks AVX-512F AVX-512BW AVX-512VL\n");
        return 0;
    }
    unsigned char a[64], b[64];
    for (int i = 0; i < 64; i++) {
        a[i] = (unsigned char)(i * 37 + 11);
        b[i] = (unsigned char)((i % 5 == 0) ? 0 : i * 91 + 3);
    }
    /* Make a few lanes exactly zero to exercise the testn-true case. */
    for (int k = 0; k < 8; k++)
        memset(&a[k * 8], 0, 8);

    __m512i va = _mm512_loadu_si512((const void *)a);
    __m512i vb = _mm512_loadu_si512((const void *)b);

    /* Full-width masks (all bits set), and a double mask argument. */
    unsigned long long m64 = 0xF0F0F0F0F0F0F0F0ull;
    unsigned int m32 = 0xA5A5A5A5u;
    unsigned short m16 = 0x3C3Cu;
    unsigned char m8 = 0x5Au;

    unsigned long long r;

    /* epi64: 8 lanes of 8 bytes; mask is __mmask8. */
    {
        unsigned long long e = model(a, b, 8, 8, 0) & m8;
        r = _mm512_mask_test_epi64_mask(m8, va, vb);
        CHECK(r == e, "test_epi64 got %llu want %llu", r, e);
        r = _mm512_mask_test_epi64_mask(2.0, va, vb);
        CHECK(r == ((2ull & model(a, b, 8, 8, 0))), "test_epi64 double mask got %llu", r);
        e = model(a, b, 8, 8, 1) & m8;
        r = _mm512_mask_testn_epi64_mask(m8, va, vb);
        CHECK(r == e, "testn_epi64 got %llu want %llu", r, e);
        r = _mm512_mask_testn_epi64_mask(1.0, va, vb);
        CHECK(r == (1ull & model(a, b, 8, 8, 1)), "testn_epi64 double mask got %llu", r);
    }
    /* epi32: 16 lanes of 4 bytes; mask is __mmask16. */
    {
        unsigned long long e = model(a, b, 16, 4, 0) & m16;
        r = _mm512_mask_test_epi32_mask(m16, va, vb);
        CHECK(r == e, "test_epi32 got %llu want %llu", r, e);
        r = _mm512_mask_test_epi32_mask(2.0, va, vb);
        CHECK(r == (2ull & model(a, b, 16, 4, 0)), "test_epi32 double mask got %llu", r);
        e = model(a, b, 16, 4, 1) & m16;
        r = _mm512_mask_testn_epi32_mask(m16, va, vb);
        CHECK(r == e, "testn_epi32 got %llu want %llu", r, e);
        r = _mm512_mask_testn_epi32_mask(4.0, va, vb);
        CHECK(r == (4ull & model(a, b, 16, 4, 1)), "testn_epi32 double mask got %llu", r);
    }
    /* epi16: 32 lanes of 2 bytes; mask is __mmask32. */
    {
        unsigned long long e = model(a, b, 32, 2, 0) & m32;
        r = _mm512_mask_test_epi16_mask(m32, va, vb);
        CHECK(r == e, "test_epi16 got %llu want %llu", r, e);
        r = _mm512_mask_test_epi16_mask(8.0, va, vb);
        CHECK(r == (8ull & model(a, b, 32, 2, 0)), "test_epi16 double mask got %llu", r);
        e = model(a, b, 32, 2, 1) & m32;
        r = _mm512_mask_testn_epi16_mask(m32, va, vb);
        CHECK(r == e, "testn_epi16 got %llu want %llu", r, e);
        r = _mm512_mask_testn_epi16_mask(16.0, va, vb);
        CHECK(r == (16ull & model(a, b, 32, 2, 1)), "testn_epi16 double mask got %llu", r);
    }
    /* epi8: 64 lanes of 1 byte; mask is __mmask64. */
    {
        unsigned long long e = model(a, b, 64, 1, 0) & m64;
        r = _mm512_mask_test_epi8_mask(m64, va, vb);
        CHECK(r == e, "test_epi8 got %llu want %llu", r, e);
        r = _mm512_mask_test_epi8_mask(32.0, va, vb);
        CHECK(r == (32ull & model(a, b, 64, 1, 0)), "test_epi8 double mask got %llu", r);
        e = model(a, b, 64, 1, 1) & m64;
        r = _mm512_mask_testn_epi8_mask(m64, va, vb);
        CHECK(r == e, "testn_epi8 got %llu want %llu", r, e);
        r = _mm512_mask_testn_epi8_mask(64.0, va, vb);
        CHECK(r == (64ull & model(a, b, 64, 1, 1)), "testn_epi8 double mask got %llu", r);
    }

    if (failures == 0)
        printf("all checks passed\n");
    return failures ? 1 : 0;
}
