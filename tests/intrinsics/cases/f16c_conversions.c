// FLAGS: -mavx2 -mf16c
/* F16C half-precision conversions, differential against GCC 16.2.
 *
 * Widening: every binary16 pattern (0x0000..0xffff) through the 256-bit form
 * (eight halves to eight floats). The 128-bit form must agree with it lane
 * for lane: the low four halves through lanes 0..3, the high four through
 * lanes 4..7.
 *
 * Narrowing: a float grid covering both signs, all 256 exponents, the high
 * six mantissa bits, and the low-bit patterns that decide rounding (exact
 * ties, just below and above a tie, all-ones). Each is converted under the
 * eight immediate rounding modes with imm bit 2 clear, so the mode comes
 * from the immediate and not from MXCSR. The 256-bit form must agree with
 * the 128-bit form on each half.
 *
 * MXCSR-controlled rounding (imm bit 2 set) is deliberately not compared
 * here: GCC 16.2 at -O1 and above hoists that conversion out of the
 * _mm_setcsr loop and disagrees with its own -O0, so this differential would
 * fail on GCC's defect rather than on lccc's.
 *
 * Each digest is FNV-1a over the produced bits. Lane disagreements are
 * counted and printed. Both compilers must print identical digests and zero
 * mismatches at every optimization level.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define FNV_BASIS 0xcbf29ce484222325ULL
#define FNV_PRIME 0x100000001b3ULL

static uint64_t fnv_bytes(uint64_t h, const void *p, unsigned n) {
    const unsigned char *b = p;
    for (unsigned i = 0; i < n; i++) {
        h ^= b[i];
        h *= FNV_PRIME;
    }
    return h;
}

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

/* Widening over all 65536 halves, eight per call. */
static void widen_all(uint64_t *digest, unsigned *mismatches) {
    uint64_t h = FNV_BASIS;
    for (uint32_t base = 0; base < 0x10000; base += 8) {
        uint16_t src[8];
        for (unsigned i = 0; i < 8; i++)
            src[i] = (uint16_t)(base + i);
        __m128i halves = _mm_loadu_si128((const __m128i *)src);

        float wide[8];
        _mm256_storeu_ps(wide, _mm256_cvtph_ps(halves));
        h = fnv_bytes(h, wide, sizeof wide);

        float low[4], high[4];
        _mm_storeu_ps(low, _mm_cvtph_ps(halves));
        _mm_storeu_ps(high, _mm_cvtph_ps(_mm_srli_si128(halves, 8)));
        for (unsigned i = 0; i < 4; i++) {
            if (bits_of(low[i]) != bits_of(wide[i]))
                (*mismatches)++;
            if (bits_of(high[i]) != bits_of(wide[4 + i]))
                (*mismatches)++;
        }
    }
    *digest = h;
}

/* One narrowing under immediate IMM: the 256-bit result folds into the
 * digest, and each of its halves must equal the 128-bit form's result. */
#define NARROW_CHECK(X, IMM, H, MISMATCHES)                                     \
    do {                                                                        \
        __m128i r256 = _mm256_cvtps_ph((X), (IMM));                             \
        __m128i r_lo = _mm_cvtps_ph(_mm256_castps256_ps128((X)), (IMM));        \
        __m128i r_hi = _mm_cvtps_ph(_mm256_extractf128_ps((X), 1), (IMM));      \
        uint16_t w256[8], wlo[8], whi[8];                                       \
        _mm_storeu_si128((__m128i *)w256, r256);                                \
        _mm_storeu_si128((__m128i *)wlo, r_lo);                                 \
        _mm_storeu_si128((__m128i *)whi, r_hi);                                 \
        for (unsigned j = 0; j < 4; j++) {                                      \
            if (w256[j] != wlo[j])                                              \
                (MISMATCHES)++;                                                 \
            if (w256[4 + j] != whi[j])                                          \
                (MISMATCHES)++;                                                 \
        }                                                                       \
        (H) = fnv_bytes((H), w256, sizeof w256);                                \
    } while (0)

/* Narrowing: each immediate mode, folded into one digest. */
static void narrow_grid(uint64_t *digest, unsigned *mismatches) {
    static const uint32_t lows[] = {0x0000, 0x0800, 0x07ff, 0x0fff,
                                    0x1000, 0x1001, 0x17ff, 0x1fff};
    uint64_t h = FNV_BASIS;
    float lane[8];
    for (uint32_t sign = 0; sign < 2; sign++)
        for (uint32_t exp = 0; exp < 256; exp++)
            for (uint32_t hi = 0; hi < 64; hi++)
                for (unsigned li = 0; li < sizeof lows / sizeof lows[0]; li++) {
                    uint32_t base = (sign << 31) | (exp << 23) | (hi << 17) | lows[li];
                    for (unsigned i = 0; i < 8; i++)
                        lane[i] = float_of(base + i);
                    __m256 v = _mm256_loadu_ps(lane);
                    NARROW_CHECK(v, 0, h, *mismatches);
                    NARROW_CHECK(v, 1, h, *mismatches);
                    NARROW_CHECK(v, 2, h, *mismatches);
                    NARROW_CHECK(v, 3, h, *mismatches);
                    NARROW_CHECK(v, 8, h, *mismatches);
                    NARROW_CHECK(v, 9, h, *mismatches);
                    NARROW_CHECK(v, 10, h, *mismatches);
                    NARROW_CHECK(v, 11, h, *mismatches);
                }
    *digest = h;
}

int main(void) {
    uint64_t wide_digest = 0, narrow_digest = 0;
    unsigned wide_mismatches = 0, narrow_mismatches = 0;
    widen_all(&wide_digest, &wide_mismatches);
    narrow_grid(&narrow_digest, &narrow_mismatches);
    printf("widen_all_halves %016llx\n", (unsigned long long)wide_digest);
    printf("narrow_grid %016llx\n", (unsigned long long)narrow_digest);
    printf("internal_mismatches %u\n", wide_mismatches + narrow_mismatches);
    return wide_mismatches + narrow_mismatches ? 1 : 0;
}
