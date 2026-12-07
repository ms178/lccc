/* Semantic regression for AVX2 / AVX-512 intrinsics added by PR #1238 whose
 * first implementation disagreed with the Intel SDM (and with GCC 16).
 *
 * Every expected value is computed by an independent scalar reference in this
 * file, so the test does not depend on any particular compiler's output.
 *
 *   - _mm512_mask_add_epi32 / _mm512_maskz_add_epi32: the mask helper wrote
 *     16 qwords into a 64-byte vector and mapped bits to qword lanes.
 *   - _mm512_unpacklo_ps / _mm512_unpackhi_ps: interleave per 128-bit lane.
 *   - _mm512_sll_epi32: one count from the low 64 bits; counts > 31 give 0.
 *   - _mm256_mul_epi32 / _mm512_mul_epi32: VPMULDQ (signed 32x32->64 of the
 *     even dwords). The odd dwords of the 64-bit product were lost.
 *   - _mm256_hadds_epi16, _mm256_hsub_epi16, _mm256_hsub_epi32,
 *     _mm256_hsubs_epi16: per-128-bit-lane pair layout, x pairs then y pairs.
 *   - _mm256_shufflelo_epi16 / _mm256_shufflehi_epi16: per-128-bit-lane.
 *   - _mm256_blend_epi16: 8-bit immediate applied to both 128-bit lanes.
 *
 * Compile with -mavx2 -mavx512f -O2; exit 0 means every check passed.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

static int failures;

#define CHECK(cond, ...)                                  \
    do {                                                  \
        if (!(cond)) {                                    \
            failures++;                                   \
            printf("FAIL %s:%d: ", __FILE__, __LINE__);   \
            printf(__VA_ARGS__);                          \
            printf("\n");                                 \
        }                                                 \
    } while (0)

static int sat16(int v) { return v > 32767 ? 32767 : (v < -32768 ? -32768 : v); }

static void test_mask_add(void) {
    int a[16], b[16], c[16], want_m[16], want_z[16], got_m[16], got_z[16];
    for (int i = 0; i < 16; i++) {
        a[i] = 1000 + i;
        b[i] = i + 1;
        c[i] = 7;
    }
    __mmask16 k = 0xAAAA;
    for (int i = 0; i < 16; i++) {
        int on = (k >> i) & 1;
        want_m[i] = on ? b[i] + c[i] : a[i];
        want_z[i] = on ? b[i] + c[i] : 0;
    }
    __m512i va = _mm512_loadu_si512(a), vb = _mm512_loadu_si512(b),
            vc = _mm512_loadu_si512(c);
    _mm512_storeu_si512(got_m, _mm512_mask_add_epi32(va, k, vb, vc));
    _mm512_storeu_si512(got_z, _mm512_maskz_add_epi32(k, vb, vc));
    CHECK(memcmp(got_m, want_m, sizeof want_m) == 0, "mask_add_epi32");
    CHECK(memcmp(got_z, want_z, sizeof want_z) == 0, "maskz_add_epi32");
}

static void test_unpack_ps(void) {
    float a[16], b[16], lo[16], hi[16], gl[16], gh[16];
    for (int i = 0; i < 16; i++) {
        a[i] = (float)i;
        b[i] = 100.0f + (float)i;
    }
    for (int l = 0; l < 4; l++)
        for (int j = 0; j < 2; j++) {
            lo[4 * l + 2 * j] = a[4 * l + j];
            lo[4 * l + 2 * j + 1] = b[4 * l + j];
            hi[4 * l + 2 * j] = a[4 * l + 2 + j];
            hi[4 * l + 2 * j + 1] = b[4 * l + 2 + j];
        }
    __m512 va = _mm512_loadu_ps(a), vb = _mm512_loadu_ps(b);
    _mm512_storeu_ps(gl, _mm512_unpacklo_ps(va, vb));
    _mm512_storeu_ps(gh, _mm512_unpackhi_ps(va, vb));
    CHECK(memcmp(gl, lo, sizeof lo) == 0, "unpacklo_ps");
    CHECK(memcmp(gh, hi, sizeof hi) == 0, "unpackhi_ps");
}

static void test_sll_epi32(void) {
    int a[16], got[16];
    for (int i = 0; i < 16; i++) a[i] = i * 3 - 7;
    __m512i va = _mm512_loadu_si512(a);
    for (int cnt = 0; cnt <= 40; cnt += 5) {
        __m128i c = _mm_set_epi64x(0, cnt);
        _mm512_storeu_si512(got, _mm512_sll_epi32(va, c));
        for (int i = 0; i < 16; i++) {
            unsigned want = cnt > 31 ? 0u : ((unsigned)a[i] << cnt);
            CHECK((unsigned)got[i] == want, "sll_epi32 cnt=%d lane=%d", cnt, i);
        }
    }
}

static void test_mul_epi32(void) {
    int a[16], b[16];
    long long want[8], got[8];
    for (int i = 0; i < 16; i++) {
        a[i] = (i % 3 == 0) ? -3 - i : 1000003 * (i + 1);
        b[i] = 7 - 5 * i;
    }
    for (int j = 0; j < 8; j++) want[j] = (long long)a[2 * j] * (long long)b[2 * j];
    _mm512_storeu_si512(got, _mm512_mul_epi32(_mm512_loadu_si512(a),
                                              _mm512_loadu_si512(b)));
    CHECK(memcmp(got, want, sizeof want) == 0, "mul_epi32 (512)");

    _mm256_storeu_si256((__m256i *)got, _mm256_mul_epi32(_mm256_loadu_si256((const __m256i *)a),
                                                         _mm256_loadu_si256((const __m256i *)b)));
    CHECK(memcmp(got, want, 4 * sizeof(long long)) == 0, "mul_epi32 (256)");
}

static void test_hpair16(void) {
    short x[16], y[16];
    for (int i = 0; i < 16; i++) {
        x[i] = (short)(i * 2000 - 15000);
        y[i] = (short)(30000 - i * 4000);
    }
    short want_s[16], want_d[16], want_ds[16];
    for (int l = 0; l < 2; l++)
        for (int i = 0; i < 4; i++) {
            int xa = x[8 * l + 2 * i], xb = x[8 * l + 2 * i + 1];
            int ya = y[8 * l + 2 * i], yb = y[8 * l + 2 * i + 1];
            want_s[8 * l + i] = (short)sat16(xa + xb);
            want_s[8 * l + 4 + i] = (short)sat16(ya + yb);
            want_d[8 * l + i] = (short)(xa - xb);
            want_d[8 * l + 4 + i] = (short)(ya - yb);
            want_ds[8 * l + i] = (short)sat16(xa - xb);
            want_ds[8 * l + 4 + i] = (short)sat16(ya - yb);
        }
    __m256i vx = _mm256_loadu_si256((const __m256i *)x),
            vy = _mm256_loadu_si256((const __m256i *)y);
    short got[16];
    _mm256_storeu_si256((__m256i *)got, _mm256_hadds_epi16(vx, vy));
    CHECK(memcmp(got, want_s, sizeof want_s) == 0, "hadds_epi16");
    _mm256_storeu_si256((__m256i *)got, _mm256_hsub_epi16(vx, vy));
    CHECK(memcmp(got, want_d, sizeof want_d) == 0, "hsub_epi16");
    _mm256_storeu_si256((__m256i *)got, _mm256_hsubs_epi16(vx, vy));
    CHECK(memcmp(got, want_ds, sizeof want_ds) == 0, "hsubs_epi16");
}

static void test_hsub_epi32(void) {
    int x[8] = {10, 3, -4, 9, 100, -100, 7, 2};
    int y[8] = {5, 1, 2, 2, -8, 8, 0, 6};
    int want[8] = {x[0] - x[1], x[2] - x[3], y[0] - y[1], y[2] - y[3],
                   x[4] - x[5], x[6] - x[7], y[4] - y[5], y[6] - y[7]};
    int got[8];
    _mm256_storeu_si256((__m256i *)got, _mm256_hsub_epi32(
        _mm256_loadu_si256((const __m256i *)x), _mm256_loadu_si256((const __m256i *)y)));
    CHECK(memcmp(got, want, sizeof want) == 0, "hsub_epi32");
}

static void test_shuffle_lohi(void) {
    short x[16], got[16];
    for (int i = 0; i < 16; i++) x[i] = (short)(i + 1);
    __m256i v = _mm256_loadu_si256((const __m256i *)x);
    const int imm = 0x1B; /* selects words 3,2,1,0 of each 64-bit half */
    short want_lo[16], want_hi[16];
    for (int l = 0; l < 2; l++)
        for (int j = 0; j < 8; j++) {
            int src = 8 * l + j;
            if (j < 4) src = 8 * l + ((imm >> (2 * j)) & 3);
            want_lo[8 * l + j] = x[j < 4 ? src : 8 * l + j];
            int srch = 8 * l + j;
            if (j >= 4) srch = 8 * l + 4 + ((imm >> (2 * (j - 4))) & 3);
            want_hi[8 * l + j] = x[srch];
        }
    _mm256_storeu_si256((__m256i *)got, _mm256_shufflelo_epi16(v, 0x1B));
    CHECK(memcmp(got, want_lo, sizeof want_lo) == 0, "shufflelo_epi16");
    _mm256_storeu_si256((__m256i *)got, _mm256_shufflehi_epi16(v, 0x1B));
    CHECK(memcmp(got, want_hi, sizeof want_hi) == 0, "shufflehi_epi16");
}

static void test_blend_epi16(void) {
    short a[16], b[16], got[16], want[16];
    for (int i = 0; i < 16; i++) {
        a[i] = (short)(100 + i);
        b[i] = (short)(-200 - i);
    }
    /* The 8-bit immediate applies to both 128-bit lanes. */
    const int imm = 0x5A;
    for (int i = 0; i < 16; i++)
        want[i] = ((imm >> (i & 7)) & 1) ? b[i] : a[i];
    _mm256_storeu_si256((__m256i *)got, _mm256_blend_epi16(
        _mm256_loadu_si256((const __m256i *)a), _mm256_loadu_si256((const __m256i *)b), 0x5A));
    CHECK(memcmp(got, want, sizeof want) == 0, "blend_epi16");
}

int main(void) {
    /* The AVX-512 lowering runs only where the host has these features; a
     * host without them reports a skip, the same convention as the other
     * runtime AVX-512 tests. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx512f")) {
        printf("SKIP host lacks AVX-512F\n");
        return 0;
    }
    test_mask_add();
    test_unpack_ps();
    test_sll_epi32();
    test_mul_epi32();
    test_hpair16();
    test_hsub_epi32();
    test_shuffle_lohi();
    test_blend_epi16();
    if (failures) {
        printf("%d check(s) failed\n", failures);
        return 1;
    }
    printf("pr1238 semantics: all checks passed\n");
    return 0;
}
