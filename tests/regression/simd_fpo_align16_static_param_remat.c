/* Regression check for FPO 16-byte slot congruence, static-param alignment
 * propagation (aligned-only vs mixed aligned/unaligned callers, including VLA
 * callers), and hoisted Setzero128/SetzeroPs128 remat in cvtsi2ss/cvtsi2sd. */
#include <emmintrin.h>
#include <stdint.h>
#include <stdio.h>

static uint32_t g_key[16] = {
    1u, 2u, 3u, 4u, 5u, 6u, 7u, 8u,
    9u, 10u, 11u, 12u, 13u, 14u, 15u, 16u
};

static uint64_t g_key64[8] = {
    11ULL, 22ULL, 33ULL, 44ULL, 55ULL, 66ULL, 77ULL, 88ULL
};

__attribute__((noinline))
static void vec_add_aligned(uint32_t *dst, const uint32_t *src) {
    for (int i = 0; i < 16; i += 4) {
        __m128i d = _mm_loadu_si128((const __m128i *)(dst + i));
        __m128i s = _mm_loadu_si128((const __m128i *)(src + i));
        _mm_storeu_si128((__m128i *)(dst + i), _mm_add_epi32(d, s));
    }
}

__attribute__((noinline))
static void vec_add_mixed(uint32_t *dst, const uint32_t *src) {
    for (int i = 0; i < 16; i += 4) {
        __m128i d = _mm_loadu_si128((const __m128i *)(dst + i));
        __m128i s = _mm_loadu_si128((const __m128i *)(src + i));
        _mm_storeu_si128((__m128i *)(dst + i), _mm_add_epi32(d, s));
    }
}

__attribute__((noinline))
static void vec_loop_aligned(uint32_t * __restrict dst, const uint32_t * __restrict src) {
    for (int i = 0; i < 16; i++) {
        dst[i] += src[i];
    }
}

__attribute__((noinline))
static void vec_loop_mixed(uint32_t * __restrict dst, const uint32_t * __restrict src) {
    for (int i = 0; i < 16; i++) {
        dst[i] += src[i];
    }
}

__attribute__((noinline))
static void vec_loop_i64_aligned(uint64_t * __restrict dst, const uint64_t * __restrict src) {
    for (int i = 0; i < 8; i++) {
        dst[i] += src[i];
    }
}

__attribute__((noinline))
static void vec_loop_i64_mixed(uint64_t * __restrict dst, const uint64_t * __restrict src) {
    for (int i = 0; i < 8; i++) {
        dst[i] += src[i];
    }
}

__attribute__((noinline))
static uint32_t vla_caller(int n) {
    volatile uint8_t pad[3];
    pad[0] = (uint8_t)n;
    uint32_t vla[n > 0 ? n : 1];
    vla[0] = pad[0];
    uint32_t local_arr[16];
    for (int i = 0; i < 16; i++) {
        local_arr[i] = (uint32_t)(i * 3 + n);
    }
    vec_add_aligned(local_arr, g_key);
    vec_loop_aligned(local_arr, g_key);
    return local_arr[0] + local_arr[15] + vla[0];
}

__attribute__((noinline))
static float sum_cvtsi2ss(int n) {
    float acc = 0.0f;
    for (int i = 0; i < n; i++) {
        __m128 z = _mm_setzero_ps();
        __m128 v = _mm_cvtsi32_ss(z, i + 1);
        acc += _mm_cvtss_f32(v);
    }
    return acc;
}

__attribute__((noinline))
static double sum_cvtsi2sd_and_shared_zero(int n) {
    double acc = 0.0;
    for (int i = 0; i < n; i++) {
        __m128d z = _mm_setzero_pd();
        __m128d v = _mm_cvtsi32_sd(z, i + 2);
        /* Also consume zeroed lane via unpack to verify non-cvt reader keeps zero. */
        __m128d z2 = _mm_unpacklo_pd(z, v);
        double lo = _mm_cvtsd_f64(v);
        double hi = _mm_cvtsd_f64(_mm_unpackhi_pd(z2, z2));
        acc += lo + hi * 0.5;
    }
    return acc;
}

int main(void) {
    uint32_t local_a[16];
    uint32_t local_b[16];
    struct {
        uint8_t misalign;
        uint8_t raw[64];
    } unaligned_wrap;

    for (int i = 0; i < 16; i++) {
        local_a[i] = (uint32_t)(i + 10);
        local_b[i] = (uint32_t)(i * 7);
        uint32_t v = (uint32_t)(i + 100);
        for (int b = 0; b < 4; b++) {
            unaligned_wrap.raw[i * 4 + b] = (uint8_t)((v >> (b * 8)) & 0xffu);
        }
    }
    unaligned_wrap.misalign = 1;

    vec_add_aligned(local_a, local_b);
    vec_add_aligned(local_a, g_key);
    vec_add_mixed(local_a, local_b);
    vec_add_mixed(local_a, (const uint32_t *)(const void *)unaligned_wrap.raw);
    vec_loop_aligned(local_a, local_b);
    vec_loop_aligned(local_a, g_key);
    vec_loop_mixed(local_a, local_b);
    vec_loop_mixed(local_a, (const uint32_t *)(const void *)unaligned_wrap.raw);

    uint64_t local64_a[8];
    uint64_t local64_b[8];
    uint64_t local64_odd[9];
    for (int i = 0; i < 8; i++) {
        local64_a[i] = (uint64_t)(i + 5);
        local64_b[i] = (uint64_t)(i * 13 + 1);
        local64_odd[i + 1] = (uint64_t)(i + 200);
    }
    local64_odd[0] = 999ULL;
    vec_loop_i64_aligned(local64_a, local64_b);
    vec_loop_i64_aligned(local64_a, g_key64);
    vec_loop_i64_mixed(local64_a, local64_b);
    vec_loop_i64_mixed(local64_odd + 1, g_key64);

    uint32_t sum = 0;
    for (int i = 0; i < 16; i++) {
        sum = sum * 131u + local_a[i];
    }
    for (int i = 0; i < 8; i++) {
        sum = sum * 131u + (uint32_t)local64_a[i];
        sum = sum * 131u + (uint32_t)local64_odd[i + 1];
    }
    sum += vla_caller(5);

    float fs = sum_cvtsi2ss(32);
    double ds = sum_cvtsi2sd_and_shared_zero(32);
    printf("%u %.1f %.1f\n", sum, (double)fs, ds);
    return 0;
}
