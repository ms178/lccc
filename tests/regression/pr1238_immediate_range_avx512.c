/* Regression: the immediates of the 128-bit-lane and element-lane AVX-512
 * intrinsics at their largest legal values. The immediate is checked at the
 * call against the width GCC 16.2 gives it (8 bits for the 512-bit permutes
 * and the 256/512-bit shuffles, 2 bits for the 256-bit lane shuffles, 1 bit
 * for the lane extract and insert); these calls use the largest value of each
 * width, so a width that was too narrow would show here as a wrong lane.
 *
 * Expected values follow the SDM definitions:
 *   vpermilps 512, imm 0xFF: each 128-bit lane selects its element 3 four
 *     times.
 *   vshuff32x4 512, imm 0xFF: dst lanes 0,1 take a's lane 3; dst lanes 2,3
 *     take b's lane 3.
 *   vextractf32x4 256, lane 1 and vinsertf32x4 256, lane 1: the high half.
 *   vpalignr 256, imm 255: an offset of 255 bytes exceeds 32, so the result is
 *     all zero.
 */
#include <immintrin.h>
#include <stdio.h>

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

int main(void)
{
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw")
        || !__builtin_cpu_supports("avx512vl") || !__builtin_cpu_supports("avx512dq")) {
        printf("SKIP host lacks AVX-512 F/BW/VL/DQ\n");
        return 0;
    }

    float fa[16], fb[16], out[16];
    for (int i = 0; i < 16; i++) {
        fa[i] = (float)i;
        fb[i] = (float)(100 + i);
    }
    __m512 a = _mm512_loadu_ps(fa);
    __m512 b = _mm512_loadu_ps(fb);

    /* 8-bit immediate, largest value. */
    _mm512_storeu_ps(out, _mm512_permute_ps(a, 255));
    for (int i = 0; i < 16; i++)
        CHECK(out[i] == (float)((i / 4) * 4 + 3), "permute_ps 255 lane %d got %g", i, out[i]);

    _mm512_storeu_ps(out, _mm512_maskz_permute_ps(0xFFFF, a, 255));
    for (int i = 0; i < 16; i++)
        CHECK(out[i] == (float)((i / 4) * 4 + 3), "maskz_permute_ps 255 lane %d got %g", i, out[i]);

    /* 8-bit 128-bit-lane shuffle, largest value. */
    _mm512_storeu_ps(out, _mm512_shuffle_f32x4(a, b, 255));
    for (int i = 0; i < 16; i++) {
        float want = (i < 8) ? fa[12 + (i % 4)] : fb[12 + (i % 4)];
        CHECK(out[i] == want, "shuffle_f32x4 255 lane %d got %g want %g", i, out[i], want);
    }

    /* 2-bit lane shuffle at 256 bits, largest value (3): the low half is
     * a's lane 1 (imm bit 0), the high half is b's lane 1 (imm bit 1). */
    __m256 h = _mm256_loadu_ps(fa);
    __m256 k = _mm256_loadu_ps(fb);
    _mm256_storeu_ps(out, _mm256_shuffle_f32x4(h, k, 3));
    for (int i = 0; i < 4; i++) {
        CHECK(out[i] == fa[4 + i], "256 shuffle_f32x4 3 low lane %d got %g", i, out[i]);
        CHECK(out[4 + i] == fb[4 + i], "256 shuffle_f32x4 3 high lane %d got %g", i, out[4 + i]);
    }

    /* 1-bit lane extract and insert at 256 bits, largest value (1). */
    __m128 hi = _mm256_extractf32x4_ps(h, 1);
    float hv[4];
    _mm_storeu_ps(hv, hi);
    for (int i = 0; i < 4; i++)
        CHECK(hv[i] == fa[4 + i], "extractf32x4_ps 1 lane %d got %g", i, hv[i]);

    __m256 ins = _mm256_insertf32x4(h, _mm_loadu_ps(fb), 1);
    _mm256_storeu_ps(out, ins);
    for (int i = 0; i < 4; i++) {
        CHECK(out[i] == fa[i], "insertf32x4 1 keeps low lane %d got %g", i, out[i]);
        CHECK(out[4 + i] == fb[i], "insertf32x4 1 high lane %d got %g", i, out[4 + i]);
    }

    /* 8-bit byte alignr at 256 bits: an offset of 255 bytes leaves nothing. */
    __m256i zero = _mm256_alignr_epi8(_mm256_set1_epi8(1), _mm256_set1_epi8(2), 255);
    unsigned char bytes[32];
    _mm256_storeu_si256((__m256i *)bytes, zero);
    for (int i = 0; i < 32; i++)
        CHECK(bytes[i] == 0, "alignr_epi8 255 byte %d got %u", i, bytes[i]);

    if (failures == 0)
        printf("all checks passed\n");
    return failures ? 1 : 0;
}
