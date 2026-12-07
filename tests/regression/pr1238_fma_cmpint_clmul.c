/* Regression: the public names the PR #1238 header rewrite dropped from
 * origin/main, plus the carry-less multiply forms it re-split.
 *
 * Every expected value is computed by an independent scalar reference that
 * follows the Intel SDM definitions. No other compiler is consulted, so the
 * test stays meaningful when GCC or Clang change their behaviour. */
#include <immintrin.h>
#include <stdio.h>
#include <stdint.h>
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

/* Small integers and halves: every product and sum below is exact in
 * binary32/binary64, so exact equality is the correct test. */
static float fa[16], fb[16], fc[16];
static double da[8], db[8], dc[8];

static void init_inputs(void) {
    for (int i = 0; i < 16; i++) {
        fa[i] = (float)(i - 5);
        fb[i] = (float)((i % 4) - 1) + 0.5f;
        fc[i] = 0.25f * (float)i - 1.0f;
    }
    for (int i = 0; i < 8; i++) {
        da[i] = (double)(i - 3);
        db[i] = (double)((i % 3) - 1) + 0.5;
        dc[i] = 0.5 * (double)i - 2.0;
    }
}

/* Lane i of each Intel FMA form, scalar, single rounding-free (exact) math. */
static float ref_ps(int form, int i, float a, float b, float c) {
    float p = a * b;
    int even = (i & 1) == 0;
    switch (form) {
    case 0: return p + c;                          /* fmadd            */
    case 1: return even ? p - c : p + c;           /* fmaddsub         */
    case 2: return even ? p + c : p - c;           /* fmsubadd         */
    case 3: return p - c;                          /* fmsub            */
    case 4: return -p + c;                         /* fnmadd           */
    default: return -p - c;                        /* fnmsub           */
    }
}

static double ref_pd(int form, int i, double a, double b, double c) {
    double p = a * b;
    int even = (i & 1) == 0;
    switch (form) {
    case 0: return p + c;
    case 1: return even ? p - c : p + c;
    case 2: return even ? p + c : p - c;
    case 3: return p - c;
    case 4: return -p + c;
    default: return -p - c;
    }
}

static void test_fma_ps(void) {
    __m512 a = _mm512_loadu_ps(fa), b = _mm512_loadu_ps(fb), c = _mm512_loadu_ps(fc);
    __m512 r[6] = {
        _mm512_fmadd_ps(a, b, c),  _mm512_fmaddsub_ps(a, b, c),
        _mm512_fmsubadd_ps(a, b, c), _mm512_fmsub_ps(a, b, c),
        _mm512_fnmadd_ps(a, b, c), _mm512_fnmsub_ps(a, b, c),
    };
    for (int form = 0; form < 6; form++) {
        float out[16];
        _mm512_storeu_ps(out, r[form]);
        for (int i = 0; i < 16; i++) {
            float want = ref_ps(form, i, fa[i], fb[i], fc[i]);
            CHECK(out[i] == want, "fma_ps form %d lane %d: got %g want %g",
                  form, i, (double)out[i], (double)want);
        }
    }
}

static void test_fma_pd(void) {
    __m512d a = _mm512_loadu_pd(da), b = _mm512_loadu_pd(db), c = _mm512_loadu_pd(dc);
    __m512d r[6] = {
        _mm512_fmadd_pd(a, b, c),    _mm512_fmaddsub_pd(a, b, c),
        _mm512_fmsubadd_pd(a, b, c), _mm512_fmsub_pd(a, b, c),
        _mm512_fnmadd_pd(a, b, c),   _mm512_fnmsub_pd(a, b, c),
    };
    for (int form = 0; form < 6; form++) {
        double out[8];
        _mm512_storeu_pd(out, r[form]);
        for (int i = 0; i < 8; i++) {
            double want = ref_pd(form, i, da[i], db[i], dc[i]);
            CHECK(out[i] == want, "fma_pd form %d lane %d: got %g want %g",
                  form, i, out[i], want);
        }
    }
}

/* _MM_CMPINT_* values are architectural (Intel SDM, VPCMP imm8). The
 * predicate names below are the spellings GCC 16 defines.
 * FALSE and TRUE are lccc/SDM names: GCC spells imm 3 UNUSED and has no
 * TRUE, so those two cases use the literal immediates to stay portable. */
static void test_cmpint_values(void) {
    CHECK(_MM_CMPINT_EQ == 0, "EQ=%d", _MM_CMPINT_EQ);
    CHECK(_MM_CMPINT_LT == 1, "LT=%d", _MM_CMPINT_LT);
    CHECK(_MM_CMPINT_LE == 2, "LE=%d", _MM_CMPINT_LE);
    CHECK(_MM_CMPINT_NE == 4, "NE=%d", _MM_CMPINT_NE);
    CHECK(_MM_CMPINT_NLT == 5, "NLT=%d", _MM_CMPINT_NLT);
    CHECK(_MM_CMPINT_NLE == 6, "NLE=%d", _MM_CMPINT_NLE);
    CHECK(_MM_CMPINT_UNUSED == 3, "UNUSED=%d", _MM_CMPINT_UNUSED);
    CHECK(_MM_CMPINT_GE == 5, "GE=%d", _MM_CMPINT_GE);
    CHECK(_MM_CMPINT_GT == 6, "GT=%d", _MM_CMPINT_GT);
}

static int ref_cmp(int pred, unsigned a, unsigned b) {
    switch (pred) {
    case 0: return a == b;
    case 1: return a < b;
    case 2: return a <= b;
    case 3: return 0;
    case 4: return a != b;
    case 5: return !(a < b);
    case 6: return !(a <= b);
    default: return 1;
    }
}

static void test_cmp_epu8_mask(void) {
    /* Bytes chosen so every predicate has both true and false lanes,
     * including the unsigned boundary 0x7f/0x80 that a signed compare gets
     * wrong. */
    uint8_t av[16], bv[16];
    for (int i = 0; i < 16; i++) {
        av[i] = (uint8_t)(i * 37u + 11u);
        bv[i] = (uint8_t)(i * 19u + 0x7fu);
    }
    av[0] = 0x7f; bv[0] = 0x80;
    av[1] = 0x80; bv[1] = 0x7f;
    av[2] = bv[2];
    __m128i a = _mm_loadu_si128((const __m128i *)av);
    __m128i b = _mm_loadu_si128((const __m128i *)bv);
    for (int pred = 0; pred < 8; pred++) {
        unsigned got;
        switch (pred) {
        case 0: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_EQ); break;
        case 1: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_LT); break;
        case 2: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_LE); break;
        case 3: got = _mm_cmp_epu8_mask(a, b, 3); break;   /* FALSE */
        case 4: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_NE); break;
        case 5: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_NLT); break;
        case 6: got = _mm_cmp_epu8_mask(a, b, _MM_CMPINT_NLE); break;
        default: got = _mm_cmp_epu8_mask(a, b, 7); break;  /* TRUE */
        }
        unsigned want = 0;
        for (int i = 0; i < 16; i++)
            if (ref_cmp(pred, av[i], bv[i])) want |= 1u << i;
        CHECK(got == want, "cmp_epu8_mask pred %d: got %#x want %#x", pred, got, want);
    }
}

/* Scalar carry-less multiply of two 64-bit operands into a 128-bit result. */
static void ref_clmul(uint64_t a, uint64_t b, uint64_t out[2]) {
    out[0] = out[1] = 0;
    for (int i = 0; i < 64; i++) {
        if (!((b >> i) & 1)) continue;
        out[0] ^= a << i;
        if (i) out[1] ^= a >> (64 - i);
    }
}

/* VPCLMULQDQ/PCLMULQDQ imm8: bit 0 selects the qword of the first operand,
 * bit 4 the qword of the second. Checked for all four immediates. */
static void test_clmul(void) {
    static const uint64_t xs[4] = {0x0123456789abcdefULL, 0xfedcba9876543210ULL,
                                   0x8000000000000001ULL, 0xffffffffffffffffULL};
    static const uint64_t ys[4] = {0x3ULL, 0x5ULL, 0x8000000000000000ULL,
                                   0x0f0f0f0f0f0f0f0fULL};
    __m128i va = _mm_set_epi64x((long long)xs[1], (long long)xs[0]);
    __m128i vb = _mm_set_epi64x((long long)ys[1], (long long)ys[0]);
    static const int imms[4] = {0x00, 0x01, 0x10, 0x11};
    for (int k = 0; k < 4; k++) {
        int imm = imms[k];
        uint64_t ea = (imm & 0x01) ? xs[1] : xs[0];
        uint64_t eb = (imm & 0x10) ? ys[1] : ys[0];
        uint64_t want[2], got[2];
        ref_clmul(ea, eb, want);
        __m128i r;
        switch (imm) {
        case 0x00: r = _mm_clmulepi64_si128(va, vb, 0x00); break;
        case 0x01: r = _mm_clmulepi64_si128(va, vb, 0x01); break;
        case 0x10: r = _mm_clmulepi64_si128(va, vb, 0x10); break;
        default:   r = _mm_clmulepi64_si128(va, vb, 0x11); break;
        }
        _mm_storeu_si128((__m128i *)got, r);
        CHECK(got[0] == want[0] && got[1] == want[1],
              "clmul imm %#x: got %#llx:%#llx want %#llx:%#llx", imm,
              (unsigned long long)got[1], (unsigned long long)got[0],
              (unsigned long long)want[1], (unsigned long long)want[0]);
    }
}

int main(void) {
    /* The AVX-512 lowering runs only where the host has these features; a
     * host without them reports a skip, the same convention as the other
     * runtime AVX-512 tests. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512bw") || !__builtin_cpu_supports("avx512vl") || !__builtin_cpu_supports("vpclmulqdq") || !__builtin_cpu_supports("pclmul")) {
        printf("SKIP host lacks AVX-512F AVX-512BW AVX-512VL VPCLMULQDQ PCLMUL\n");
        return 0;
    }
    init_inputs();
    test_fma_ps();
    test_fma_pd();
    test_cmpint_values();
    test_cmp_epu8_mask();
    test_clmul();
    if (failures) {
        printf("%d check(s) failed\n", failures);
        return 1;
    }
    printf("pr1238 fma/cmpint/clmul: all checks passed\n");
    return 0;
}
