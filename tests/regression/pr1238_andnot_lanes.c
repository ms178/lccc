/* Regression: _mm256_andnot_si256 and _mm_andnot_si128 (VPANDN / PANDN).
 *
 * The headers now lower to the builtins (__builtin_ia32_andnotsi256,
 * __builtin_ia32_pandn128) instead of `~a & b`. The old form on 64-bit lanes
 * did not fuse into the instruction, and the 128-bit form was a per-lane
 * scalar loop. The result is (~a) & b over all 256 (or 128) bits, so the
 * checks use patterns where each 64-bit lane, each 32-bit lane and each byte
 * differs, and an all-ones or all-zero operand.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

static int failures;

static void check_bytes(const char *what, const unsigned char *got,
                        const unsigned char *a, const unsigned char *b, int n)
{
    for (int i = 0; i < n; i++) {
        unsigned char want = (unsigned char)(~a[i] & b[i]);
        if (got[i] != want) {
            failures++;
            printf("FAIL %s byte %d got %02x want %02x\n", what, i, got[i], want);
            return;
        }
    }
}

int main(void)
{
    if (!__builtin_cpu_supports("avx2")) {
        printf("SKIP host lacks AVX2\n");
        return 0;
    }

    unsigned char a[32], b[32], got[32];
    for (int i = 0; i < 32; i++) {
        a[i] = (unsigned char)(0x5A ^ (i * 37));
        b[i] = (unsigned char)(0xC3 + i * 91);
    }

    /* 256-bit, distinct 64-bit lanes (the form that did not fuse). */
    __m256i va = _mm256_loadu_si256((const __m256i *)a);
    __m256i vb = _mm256_loadu_si256((const __m256i *)b);
    _mm256_storeu_si256((__m256i *)got, _mm256_andnot_si256(va, vb));
    check_bytes("andnot256 mixed", got, a, b, 32);

    /* Every 64-bit lane has its own pattern, so a lane-order error shows. */
    unsigned long long la[4] = {0x0123456789ABCDEFull, 0xFFFF0000FFFF0000ull,
                                0x00000000DEADBEEFull, 0x8000000000000001ull};
    unsigned long long lb[4] = {0xFEDCBA9876543210ull, 0x00FF00FF00FF00FFull,
                                0xFFFFFFFFFFFFFFFFull, 0x7FFFFFFFFFFFFFFFull};
    unsigned long long lg[4];
    _mm256_storeu_si256((__m256i *)lg,
        _mm256_andnot_si256(_mm256_loadu_si256((const __m256i *)la),
                            _mm256_loadu_si256((const __m256i *)lb)));
    for (int i = 0; i < 4; i++) {
        unsigned long long want = ~la[i] & lb[i];
        if (lg[i] != want) {
            failures++;
            printf("FAIL andnot256 lane %d got %016llx want %016llx\n", i, lg[i], want);
        }
    }

    /* All-ones and all-zero operands. */
    __m256i ones = _mm256_set1_epi32(-1);
    __m256i zero = _mm256_setzero_si256();
    _mm256_storeu_si256((__m256i *)got, _mm256_andnot_si256(ones, vb));
    for (int i = 0; i < 32; i++)
        if (got[i] != 0) { failures++; printf("FAIL andnot256 ones byte %d\n", i); break; }
    _mm256_storeu_si256((__m256i *)got, _mm256_andnot_si256(zero, vb));
    for (int i = 0; i < 32; i++)
        if (got[i] != b[i]) { failures++; printf("FAIL andnot256 zero byte %d\n", i); break; }

    /* 128-bit. */
    __m128i xa = _mm_loadu_si128((const __m128i *)a);
    __m128i xb = _mm_loadu_si128((const __m128i *)b);
    _mm_storeu_si128((__m128i *)got, _mm_andnot_si128(xa, xb));
    check_bytes("andnot128 mixed", got, a, b, 16);

    _mm_storeu_si128((__m128i *)got, _mm_andnot_si128(_mm_set1_epi32(-1), xb));
    for (int i = 0; i < 16; i++)
        if (got[i] != 0) { failures++; printf("FAIL andnot128 ones byte %d\n", i); break; }

    if (failures == 0)
        printf("all checks passed\n");
    return failures ? 1 : 0;
}
