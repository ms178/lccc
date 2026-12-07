/* Regression: semantics of AVX-512 and AVX2 intrinsics whose bodies were wrong
 * before this change (abs, broadcast, byte shifts, cast/extract, mullox,
 * movedup/movehdup/moveldup, unpack, 128-bit lane shuffles, set_epi16, masked
 * ps/pd load and store, alignr, packus_epi32, srai_epi64).
 *
 * Every expected value comes from a scalar model of the Intel SDM definition,
 * written out below. Nothing here uses another intrinsic as its oracle.
 * Immediates are compile-time literals, as GCC requires.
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

static uint64_t rng = 0x9e3779b97f4a7c15ULL;
static uint64_t next64(void)
{
    rng ^= rng << 13;
    rng ^= rng >> 7;
    rng ^= rng << 17;
    return rng;
}

/* ---- abs ---------------------------------------------------------------- */
static void test_abs(void)
{
    double d[8] = {-1.5, 2.25, -0.0, 0.0, -1e300, 1e-300, -3.0, 4.0};
    float f[16];
    for (int i = 0; i < 16; i++) f[i] = (i & 1) ? -(float)i - 0.5f : (float)i;
    f[4] = -0.0f;

    __m512d rd = _mm512_abs_pd(_mm512_loadu_pd(d));
    double od[8];
    _mm512_storeu_pd(od, rd);
    for (int i = 0; i < 8; i++) {
        uint64_t got, want;
        double w = d[i] < 0 || (d[i] == 0 && 1 / d[i] < 0) ? -d[i] : d[i];
        memcpy(&got, &od[i], 8);
        memcpy(&want, &w, 8);
        CHECK(got == want, "abs_pd lane %d", i);
    }

    __m512 rf = _mm512_abs_ps(_mm512_loadu_ps(f));
    float of[16];
    _mm512_storeu_ps(of, rf);
    for (int i = 0; i < 16; i++) {
        uint32_t got, want;
        float w = (f[i] < 0 || (f[i] == 0 && 1 / f[i] < 0)) ? -f[i] : f[i];
        memcpy(&got, &of[i], 4);
        memcpy(&want, &w, 4);
        CHECK(got == want, "abs_ps lane %d", i);
    }
}

/* ---- broadcast and mask broadcast --------------------------------------- */
static void test_broadcast(void)
{
    long long s[4] = {10, -20, 30, -40};
    __m256i v = _mm256_loadu_si256((const __m256i *)s);
    long long out[8];
    _mm512_storeu_si512((void *)out, _mm512_broadcast_i64x4(v));
    for (int i = 0; i < 8; i++)
        CHECK(out[i] == s[i & 3], "broadcast_i64x4 qword %d", i);

    long long mb[8];
    _mm512_storeu_si512((void *)mb, _mm512_broadcastmb_epi64((__mmask8)0xA5));
    for (int i = 0; i < 8; i++)
        CHECK(mb[i] == 0xA5, "broadcastmb_epi64 qword %d", i);

    int mw[16];
    _mm512_storeu_si512((void *)mw, _mm512_broadcastmw_epi32((__mmask16)0xBEEF));
    for (int i = 0; i < 16; i++)
        CHECK(mw[i] == 0xBEEF, "broadcastmw_epi32 dword %d", i);
}

/* ---- byte shifts within 128-bit lanes ----------------------------------- */
static void byte_shift_model(const unsigned char in[64], unsigned char out[64],
                             int n, int left)
{
    for (int lane = 0; lane < 64; lane += 16)
        for (int j = 0; j < 16; j++) {
            int src = left ? j - n : j + n;
            out[lane + j] = (src >= 0 && src < 16) ? in[lane + src] : 0;
        }
}

static void test_byte_shifts(void)
{
    unsigned char in[64], got[64], want[64];
    for (int i = 0; i < 64; i++) in[i] = (unsigned char)(next64() & 0xff);
    __m512i v = _mm512_loadu_si512((const void *)in);

    _mm512_storeu_si512((void *)got, _mm512_bslli_epi128(v, 3));
    byte_shift_model(in, want, 3, 1);
    CHECK(memcmp(got, want, 64) == 0, "bslli_epi128 by 3");

    _mm512_storeu_si512((void *)got, _mm512_bsrli_epi128(v, 5));
    byte_shift_model(in, want, 5, 0);
    CHECK(memcmp(got, want, 64) == 0, "bsrli_epi128 by 5");

    _mm512_storeu_si512((void *)got, _mm512_bslli_epi128(v, 15));
    byte_shift_model(in, want, 15, 1);
    CHECK(memcmp(got, want, 64) == 0, "bslli_epi128 by 15");

    _mm512_storeu_si512((void *)got, _mm512_bsrli_epi128(v, 16));
    memset(want, 0, 64);
    CHECK(memcmp(got, want, 64) == 0, "bsrli_epi128 by 16 clears lanes");
}

/* ---- cast and extract --------------------------------------------------- */
static void test_cast_extract(void)
{
    float f[16];
    for (int i = 0; i < 16; i++) f[i] = (float)(i * 3 - 7);
    __m512 a = _mm512_loadu_ps(f);

    /* Low elements of a narrower source are preserved; the upper elements of
     * the cast result are not specified and are not checked. */
    __m128 c128 = _mm_loadu_ps(f);
    float o[16];
    _mm512_storeu_ps(o, _mm512_castps128_ps512(c128));
    for (int i = 0; i < 4; i++) CHECK(o[i] == f[i], "castps128_ps512 lane %d", i);
    __m256 c256 = _mm256_loadu_ps(f);
    _mm512_storeu_ps(o, _mm512_castps256_ps512(c256));
    for (int i = 0; i < 8; i++) CHECK(o[i] == f[i], "castps256_ps512 lane %d", i);

    double d[8] = {1.5, -2.5, 3.5, -4.5, 5.5, -6.5, 7.5, -8.5};
    __m512d dv = _mm512_loadu_pd(d);
    double od[8];
    _mm512_storeu_pd(od, _mm512_castpd128_pd512(_mm_loadu_pd(d)));
    CHECK(od[0] == d[0] && od[1] == d[1], "castpd128_pd512");
    _mm512_storeu_pd(od, _mm512_castpd256_pd512(_mm256_loadu_pd(d)));
    for (int i = 0; i < 4; i++) CHECK(od[i] == d[i], "castpd256_pd512 lane %d", i);

    /* extract: 128-bit lane selected by imm. */
    float e[4];
    _mm_storeu_ps(e, _mm512_extractf32x4_ps(a, 0));
    CHECK(e[0] == f[0] && e[3] == f[3], "extractf32x4 imm 0");
    _mm_storeu_ps(e, _mm512_extractf32x4_ps(a, 2));
    for (int i = 0; i < 4; i++) CHECK(e[i] == f[8 + i], "extractf32x4 imm 2 lane %d", i);
    _mm_storeu_ps(e, _mm512_extractf32x4_ps(a, 3));
    for (int i = 0; i < 4; i++) CHECK(e[i] == f[12 + i], "extractf32x4 imm 3 lane %d", i);

    __m512d dd = dv;
    double p[2];
    _mm_storeu_pd(p, _mm512_extractf64x2_pd(dd, 1));
    CHECK(p[0] == d[2] && p[1] == d[3], "extractf64x2 imm 1");
    _mm_storeu_pd(p, _mm512_extractf64x2_pd(dd, 3));
    CHECK(p[0] == d[6] && p[1] == d[7], "extractf64x2 imm 3");
}

/* ---- mullox ------------------------------------------------------------- */
static void test_mullox(void)
{
    long long x[8] = {3, -7, 0x123456789LL, -1, (long long)0x7fffffffffffffffLL,
                      (long long)0x8000000000000000ULL, 12345678901LL, -9};
    long long y[8] = {5, 11, 0x987654321LL, -1, 2, 3, -4444444LL, 1LL << 40};
    long long o[8];
    _mm512_storeu_si512((void *)o,
        _mm512_mullox_epi64(_mm512_loadu_si512((const void *)x),
                            _mm512_loadu_si512((const void *)y)));
    for (int i = 0; i < 8; i++) {
        uint64_t want = (uint64_t)x[i] * (uint64_t)y[i];
        CHECK((uint64_t)o[i] == want, "mullox_epi64 lane %d", i);
    }
}

/* ---- movedup / movehdup / moveldup -------------------------------------- */
static void test_moves(void)
{
    double d[8] = {1, 2, 3, 4, 5, 6, 7, 8};
    double od[8];
    _mm512_storeu_pd(od, _mm512_movedup_pd(_mm512_loadu_pd(d)));
    double wd[8] = {1, 1, 3, 3, 5, 5, 7, 7};
    CHECK(memcmp(od, wd, sizeof wd) == 0, "movedup_pd");

    float f[16];
    for (int i = 0; i < 16; i++) f[i] = (float)(i + 1);
    float of[16];
    _mm512_storeu_ps(of, _mm512_movehdup_ps(_mm512_loadu_ps(f)));
    for (int i = 0; i < 16; i += 2) {
        CHECK(of[i] == f[i + 1] && of[i + 1] == f[i + 1], "movehdup_ps pair %d", i);
    }
    _mm512_storeu_ps(of, _mm512_moveldup_ps(_mm512_loadu_ps(f)));
    for (int i = 0; i < 16; i += 2) {
        CHECK(of[i] == f[i] && of[i + 1] == f[i], "moveldup_ps pair %d", i);
    }
}

/* ---- unpack ------------------------------------------------------------- */
static void test_unpack(void)
{
    double a[8] = {10, 11, 12, 13, 14, 15, 16, 17};
    double b[8] = {20, 21, 22, 23, 24, 25, 26, 27};
    double o[8];
    __m512d va = _mm512_loadu_pd(a), vb = _mm512_loadu_pd(b);
    _mm512_storeu_pd(o, _mm512_unpackhi_pd(va, vb));
    double wh[8] = {11, 21, 13, 23, 15, 25, 17, 27};
    CHECK(memcmp(o, wh, sizeof wh) == 0, "unpackhi_pd");
    _mm512_storeu_pd(o, _mm512_unpacklo_pd(va, vb));
    double wl[8] = {10, 20, 12, 22, 14, 24, 16, 26};
    CHECK(memcmp(o, wl, sizeof wl) == 0, "unpacklo_pd");
}

/* ---- 128-bit lane shuffles ---------------------------------------------- */
static void test_shuffles(void)
{
    /* Lane L of a 512-bit vector holds 4 dwords: 4*L .. 4*L+3. */
    int a[16], b[16], o[16];
    for (int i = 0; i < 16; i++) { a[i] = 100 + i; b[i] = 200 + i; }
    __m512i va = _mm512_loadu_si512((const void *)a);
    __m512i vb = _mm512_loadu_si512((const void *)b);

    /* imm 0x1B = 00 01 10 11: a-lane 3, a-lane 2, b-lane 1, b-lane 0. */
    _mm512_storeu_si512((void *)o, _mm512_shuffle_i32x4(va, vb, 0x1B));
    for (int k = 0; k < 4; k++) {
        CHECK(o[k] == a[12 + k], "shuffle_i32x4 0x1B lane0 %d", k);
        CHECK(o[4 + k] == a[8 + k], "shuffle_i32x4 0x1B lane1 %d", k);
        CHECK(o[8 + k] == b[4 + k], "shuffle_i32x4 0x1B lane2 %d", k);
        CHECK(o[12 + k] == b[0 + k], "shuffle_i32x4 0x1B lane3 %d", k);
    }

    /* imm 0xE4 = identity selection on each lane: a0 a1 b2 b3. */
    _mm512_storeu_si512((void *)o, _mm512_shuffle_i32x4(va, vb, 0xE4));
    for (int k = 0; k < 4; k++) {
        CHECK(o[k] == a[k], "shuffle_i32x4 0xE4 lane0 %d", k);
        CHECK(o[4 + k] == a[4 + k], "shuffle_i32x4 0xE4 lane1 %d", k);
        CHECK(o[8 + k] == b[8 + k], "shuffle_i32x4 0xE4 lane2 %d", k);
        CHECK(o[12 + k] == b[12 + k], "shuffle_i32x4 0xE4 lane3 %d", k);
    }

    float fa[16], fb[16], fo[16];
    for (int i = 0; i < 16; i++) { fa[i] = (float)i; fb[i] = (float)(i + 50); }
    _mm512_storeu_ps(fo, _mm512_shuffle_f32x4(_mm512_loadu_ps(fa), _mm512_loadu_ps(fb), 0x4E));
    /* 0x4E = 01 00 11 10: a-lane 2, a-lane 3, b-lane 0, b-lane 1. */
    for (int k = 0; k < 4; k++) {
        CHECK(fo[k] == fa[8 + k], "shuffle_f32x4 0x4E lane0 %d", k);
        CHECK(fo[4 + k] == fa[12 + k], "shuffle_f32x4 0x4E lane1 %d", k);
        CHECK(fo[8 + k] == fb[0 + k], "shuffle_f32x4 0x4E lane2 %d", k);
        CHECK(fo[12 + k] == fb[4 + k], "shuffle_f32x4 0x4E lane3 %d", k);
    }

    double da[8], db[8], dob[8];
    for (int i = 0; i < 8; i++) { da[i] = i + 0.5; db[i] = i + 100.5; }
    /* f64x2: 2-element lanes. 0x2D = 00 10 11 01: a-lane 1, a-lane 3, b-lane 2, b-lane 0. */
    _mm512_storeu_pd(dob, _mm512_shuffle_f64x2(_mm512_loadu_pd(da), _mm512_loadu_pd(db), 0x2D));
    CHECK(dob[0] == da[2] && dob[1] == da[3], "shuffle_f64x2 lane0");
    CHECK(dob[2] == da[6] && dob[3] == da[7], "shuffle_f64x2 lane1");
    CHECK(dob[4] == db[4] && dob[5] == db[5], "shuffle_f64x2 lane2");
    CHECK(dob[6] == db[0] && dob[7] == db[1], "shuffle_f64x2 lane3");

    long long la[8], lb[8], lo[8];
    for (int i = 0; i < 8; i++) { la[i] = 1000 + i; lb[i] = 2000 + i; }
    _mm512_storeu_si512((void *)lo, _mm512_shuffle_i64x2(_mm512_loadu_si512((const void *)la),
                                                        _mm512_loadu_si512((const void *)lb), 0x1B));
    CHECK(lo[0] == la[6] && lo[1] == la[7], "shuffle_i64x2 0x1B lane0");
    CHECK(lo[2] == la[4] && lo[3] == la[5], "shuffle_i64x2 0x1B lane1");
    CHECK(lo[4] == lb[2] && lo[5] == lb[3], "shuffle_i64x2 0x1B lane2");
    CHECK(lo[6] == lb[0] && lo[7] == lb[1], "shuffle_i64x2 0x1B lane3");

#if defined(__AVX512VL__)
    /* 256-bit form: result lane 0 from a (imm bit 0 picks a's lane),
     * result lane 1 from b (imm bit 1 picks b's lane). */
    float ya[8], yb[8], yo[8];
    for (int i = 0; i < 8; i++) { ya[i] = (float)i; yb[i] = (float)(i + 40); }
    _mm256_storeu_ps(yo, _mm256_shuffle_f32x4(_mm256_loadu_ps(ya), _mm256_loadu_ps(yb), 0x01));
    CHECK(yo[0] == ya[4] && yo[3] == ya[7], "256 shuffle_f32x4 imm 1 lane0");
    CHECK(yo[4] == yb[0] && yo[7] == yb[3], "256 shuffle_f32x4 imm 1 lane1");
    _mm256_storeu_ps(yo, _mm256_shuffle_f32x4(_mm256_loadu_ps(ya), _mm256_loadu_ps(yb), 0x02));
    CHECK(yo[0] == ya[0] && yo[3] == ya[3], "256 shuffle_f32x4 imm 2 lane0");
    CHECK(yo[4] == yb[4] && yo[7] == yb[7], "256 shuffle_f32x4 imm 2 lane1");
#endif
}

/* ---- set_epi16 ---------------------------------------------------------- */
static void test_set_epi16(void)
{
    short o[32];
    /* Argument order is highest element first: e31 is element 31. */
    __m512i v = _mm512_set_epi16(31, 30, 29, 28, 27, 26, 25, 24,
                                 23, 22, 21, 20, 19, 18, 17, 16,
                                 15, 14, 13, 12, 11, 10, 9, 8,
                                 7, 6, 5, 4, 3, 2, 1, 0);
    _mm512_storeu_si512((void *)o, v);
    for (int i = 0; i < 32; i++)
        CHECK(o[i] == i, "set_epi16 element %d = %d", i, o[i]);
}

/* ---- masked ps/pd load and store ---------------------------------------- */
static void test_masked_ps_pd(void)
{
    /* Memory outside the mask must not be read into the result, and must
     * not be written by the store forms. */
    float src[16], dst[16];
    for (int i = 0; i < 16; i++) { src[i] = (float)(i * 2 + 1); dst[i] = -777.0f; }
    __m512 base = _mm512_set1_ps(9.0f);

    __mmask16 k = 0xA96B;
    float o[16];
    _mm512_storeu_ps(o, _mm512_mask_loadu_ps(base, k, src));
    for (int i = 0; i < 16; i++) {
        float want = ((k >> i) & 1) ? src[i] : 9.0f;
        CHECK(o[i] == want, "mask_loadu_ps lane %d", i);
    }
    _mm512_storeu_ps(o, _mm512_maskz_loadu_ps(k, src));
    for (int i = 0; i < 16; i++) {
        float want = ((k >> i) & 1) ? src[i] : 0.0f;
        CHECK(o[i] == want, "maskz_loadu_ps lane %d", i);
    }

    _mm512_mask_storeu_ps(dst, k, _mm512_loadu_ps(src));
    for (int i = 0; i < 16; i++) {
        float want = ((k >> i) & 1) ? src[i] : -777.0f;
        CHECK(dst[i] == want, "mask_storeu_ps lane %d", i);
    }

    double ds[8], dd[8], od[8];
    for (int i = 0; i < 8; i++) { ds[i] = i * 1.25; dd[i] = -99.0; }
    __mmask8 km = 0x5C;
    _mm512_storeu_pd(od, _mm512_mask_loadu_pd(_mm512_set1_pd(4.0), km, ds));
    for (int i = 0; i < 8; i++) {
        double want = ((km >> i) & 1) ? ds[i] : 4.0;
        CHECK(od[i] == want, "mask_loadu_pd lane %d", i);
    }
    _mm512_storeu_pd(od, _mm512_maskz_loadu_pd(km, ds));
    for (int i = 0; i < 8; i++) {
        double want = ((km >> i) & 1) ? ds[i] : 0.0;
        CHECK(od[i] == want, "maskz_loadu_pd lane %d", i);
    }
    _mm512_mask_storeu_pd(dd, km, _mm512_loadu_pd(ds));
    for (int i = 0; i < 8; i++) {
        double want = ((km >> i) & 1) ? ds[i] : -99.0;
        CHECK(dd[i] == want, "mask_storeu_pd lane %d", i);
    }
}

/* ---- AVX2 alignr, packus, srai ------------------------------------------ */
static void alignr_model(const unsigned char a[32], const unsigned char b[32],
                         int n, unsigned char out[32])
{
    /* Per 128-bit lane: the 32-byte value (a:b), with b as the low half,
     * shifted right by n bytes; a count of 32 or more gives zero. */
    for (int lane = 0; lane < 32; lane += 16)
        for (int j = 0; j < 16; j++) {
            int t = j + n;
            if (t < 16)       out[lane + j] = b[lane + t];
            else if (t < 32) out[lane + j] = a[lane + t - 16];
            else              out[lane + j] = 0;
        }
}

static void test_alignr(void)
{
    unsigned char a[32], b[32], got[32], want[32];
    for (int i = 0; i < 32; i++) { a[i] = (unsigned char)(0xA0 + i); b[i] = (unsigned char)(i + 1); }
    __m256i va = _mm256_loadu_si256((const __m256i *)a);
    __m256i vb = _mm256_loadu_si256((const __m256i *)b);

    _mm256_storeu_si256((__m256i *)got, _mm256_alignr_epi8(va, vb, 4));
    alignr_model(a, b, 4, want);
    CHECK(memcmp(got, want, 32) == 0, "alignr_epi8 by 4");

    _mm256_storeu_si256((__m256i *)got, _mm256_alignr_epi8(va, vb, 16));
    alignr_model(a, b, 16, want);
    CHECK(memcmp(got, want, 32) == 0, "alignr_epi8 by 16");

    _mm256_storeu_si256((__m256i *)got, _mm256_alignr_epi8(va, vb, 31));
    alignr_model(a, b, 31, want);
    CHECK(memcmp(got, want, 32) == 0, "alignr_epi8 by 31");

    _mm256_storeu_si256((__m256i *)got, _mm256_alignr_epi8(va, vb, 32));
    memset(want, 0, 32);
    CHECK(memcmp(got, want, 32) == 0, "alignr_epi8 by 32 is zero");
}

static void test_packus(void)
{
    int a[8] = {-5, 0, 1, 65535, 65536, 70000, 32767, 40000};
    int b[8] = {-1, 2, 300, 99999, 123, -70000, 65535, 0};
    unsigned short got[16];
    _mm256_storeu_si256((__m256i *)got,
        _mm256_packus_epi32(_mm256_loadu_si256((const __m256i *)a),
                            _mm256_loadu_si256((const __m256i *)b)));
    /* Per 128-bit lane: a's four dwords, then b's four dwords. */
    for (int lane = 0; lane < 2; lane++)
        for (int j = 0; j < 4; j++) {
            int va = a[4 * lane + j], vb = b[4 * lane + j];
            unsigned short wa = (unsigned short)(va < 0 ? 0 : va > 65535 ? 65535 : va);
            unsigned short wb = (unsigned short)(vb < 0 ? 0 : vb > 65535 ? 65535 : vb);
            CHECK(got[8 * lane + j] == wa, "packus a lane %d elem %d", lane, j);
            CHECK(got[8 * lane + 4 + j] == wb, "packus b lane %d elem %d", lane, j);
        }
}

static void test_srai64(void)
{
    long long x[4] = {(long long)0x8000000000001234LL, 0x7fffffffffff0000LL, -1LL, 987654321987LL};
    long long o[4];
    __m256i v = _mm256_loadu_si256((const __m256i *)x);

    _mm256_storeu_si256((__m256i *)o, _mm256_srai_epi64(v, 1));
    for (int i = 0; i < 4; i++) CHECK(o[i] == (x[i] >> 1), "srai_epi64 by 1 lane %d", i);

    _mm256_storeu_si256((__m256i *)o, _mm256_srai_epi64(v, 63));
    for (int i = 0; i < 4; i++) CHECK(o[i] == (x[i] >> 63), "srai_epi64 by 63 lane %d", i);

    _mm256_storeu_si256((__m256i *)o, _mm256_srai_epi64(v, 64));
    for (int i = 0; i < 4; i++) CHECK(o[i] == (x[i] < 0 ? -1LL : 0LL), "srai_epi64 by 64 lane %d", i);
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
    test_abs();
    test_broadcast();
    test_byte_shifts();
    test_cast_extract();
    test_mullox();
    test_moves();
    test_unpack();
    test_shuffles();
    test_set_epi16();
    test_masked_ps_pd();
    test_alignr();
    test_packus();
    test_srai64();

    if (failures == 0)
        printf("all checks passed\n");
    else
        printf("%d failures\n", failures);
    return failures != 0;
}
