/* Regression: _mm256_broadcastsi128_si256 (VBROADCASTI128) and its
 * GCC-spelling alias _mm_broadcastsi128_si256.
 *
 * The header now lowers to __builtin_ia32_vbroadcasti128 instead of a
 * vinserti128 of the register value. Both source forms are checked: a
 * by-value register source and a memory source read through a pointer.
 * Expected values come from the SDM definition: both 128-bit lanes of the
 * destination equal the 128-bit source.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

static int failures;

static void check_lanes(const char *what, __m256i v, const unsigned char *src)
{
    unsigned char out[32];
    _mm256_storeu_si256((__m256i *)out, v);
    if (memcmp(out, src, 16) != 0 || memcmp(out + 16, src, 16) != 0) {
        failures++;
        printf("FAIL %s\n", what);
    }
}

static __m256i bcast_reg(__m128i a)
{
    return _mm256_broadcastsi128_si256(a);
}

static __m256i bcast_mem(const unsigned char *p)
{
    __m128i a = _mm_loadu_si128((const __m128i *)p);
    return _mm256_broadcastsi128_si256(a);
}

static __m256i bcast_alias_mem(const unsigned char *p)
{
    return _mm_broadcastsi128_si256(_mm_loadu_si128((const __m128i *)p));
}

int main(void)
{
    unsigned char src[16];
    for (int i = 0; i < 16; i++)
        src[i] = (unsigned char)(0xA0 + 7 * i);

    __m128i reg = _mm_loadu_si128((const __m128i *)src);
    check_lanes("register source", bcast_reg(reg), src);
    check_lanes("memory source", bcast_mem(src), src);
    check_lanes("alias memory source", bcast_alias_mem(src), src);

    /* Full 256-bit value check against an explicit two-lane model. */
    unsigned char model[32];
    memcpy(model, src, 16);
    memcpy(model + 16, src, 16);
    unsigned char got[32];
    _mm256_storeu_si256((__m256i *)got, bcast_mem(src));
    if (memcmp(got, model, 32) != 0) {
        failures++;
        printf("FAIL full 256-bit value\n");
    }

    if (failures == 0)
        printf("all checks passed\n");
    return failures ? 1 : 0;
}
