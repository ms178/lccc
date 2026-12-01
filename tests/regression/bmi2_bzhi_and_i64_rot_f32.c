#include <stdint.h>
#include <stdio.h>

__attribute__((noinline)) uint64_t bzhi_add_bound64(uint64_t x, uint32_t step, int flag) {
    uint32_t n = (step & 15u) + 3u;
    if (flag) {
        x ^= 0x9e3779b97f4a7c15ULL;
    } else {
        x += 0xbf58476d1ce4e5b9ULL;
    }
    return x & ((1ULL << n) - 1ULL);
}

__attribute__((noinline)) uint64_t bzhi_not_neg_shl64(uint64_t x, unsigned n) {
    unsigned k = n & 63u;
    return x & ~(~0ULL << k);
}

__attribute__((noinline)) uint32_t bzhi_xor_neg_shl32(uint32_t x, unsigned n) {
    unsigned k = (n & 7u) + 5u;
    return x & ((~0u << k) ^ ~0u);
}

/* Negative boundary: static known-bits of `k = n & 63u` allow 32..63 on a
 * 32-bit mask (bit 5 is not statically zero), even though callers pass `n < 32`.
 * Must not mis-fold to bzhil. */
__attribute__((noinline)) uint32_t mask32_static_unbounded63(uint32_t x, unsigned n) {
    unsigned k = n & 63u;
    return x & ((1u << k) - 1u);
}

#if defined(__x86_64__)
__attribute__((noinline, target("no-bmi2")))
#else
__attribute__((noinline))
#endif
uint64_t bzhi_forbidden_no_bmi2(uint64_t x, uint32_t step) {
    uint32_t n = (step & 15u) + 3u;
    return x & ((1ULL << n) - 1ULL);
}

__attribute__((noinline)) uint64_t rotl64_var(uint64_t x, unsigned k) {
    k &= 63u;
    return (x << k) | (x >> ((-k) & 63u));
}

__attribute__((noinline)) uint64_t rotr64_var(uint64_t x, unsigned k) {
    k &= 63u;
    return (x >> k) | (x << ((-k) & 63u));
}

__attribute__((noinline)) uint64_t rot64_consts(uint64_t x) {
    uint64_t a = (x << 13) | (x >> 51);
    uint64_t b = (x << 32) | (x >> 32);
    uint64_t c = (x << 49) | (x >> 15);
    return a ^ b ^ c;
}

__attribute__((noinline)) uint64_t shift64_var_mix(uint64_t u, int64_t s, unsigned k) {
    unsigned c = k & 63u;
    return (u << c) ^ (u >> c) ^ (uint64_t)(s >> c);
}

__attribute__((noinline)) int clz64_guarded_val(uint64_t x) {
    return x ? __builtin_clzll(x) : 64;
}

__attribute__((noinline)) int ctz64_ugt_guarded_val(uint64_t x) {
    return (x > 0ULL) ? __builtin_ctzll(x) : 64;
}

__attribute__((noinline)) int clz64_total_eq64(uint64_t x) {
    return (x ? __builtin_clzll(x) : 64) == 64;
}

__attribute__((noinline)) int ctz64_total_lt64(uint64_t x) {
    return (x ? __builtin_ctzll(x) : 64) < 64;
}

__attribute__((noinline)) float f32_stencil_and_signed_zero(const float *p, float scale) {
    float a = p[0] + p[1];
    float b = p[2] - p[3];
    float c = (a * b) / (p[4] + 2.0f);
    float z = (-0.0f) + (-0.0f);
    float sign = __builtin_copysignf(1.0f, z);
    return (c + 0.0f) * scale + sign;
}

int main(void) {
    uint64_t acc = 0;
    const uint64_t samples[8] = {
        0ULL,
        1ULL,
        0x80000000ULL,
        0x100000000ULL,
        0x8000000000000000ULL,
        0x0123456789abcdefULL,
        0xfedcba9876543210ULL,
        ~0ULL,
    };

    for (unsigned i = 0; i < 64; i++) {
        uint64_t x = samples[i & 7] ^ ((uint64_t)i * 0x2545f4914f6cdd1dULL);
        acc ^= bzhi_add_bound64(x, i, (int)(i & 1u));
        acc = rotl64_var(acc ^ bzhi_not_neg_shl64(x, i), i);
        acc ^= rotr64_var(x, i);
        acc ^= rot64_consts(x);
        acc ^= shift64_var_mix(x, (int64_t)(x ^ 0x8000000000000000ULL), i);
        acc += bzhi_xor_neg_shl32((uint32_t)x, i);
        acc += mask32_static_unbounded63((uint32_t)(x >> 11), i & 31u);
        acc ^= bzhi_forbidden_no_bmi2(x, i);
    }

    for (unsigned i = 0; i < 8; i++) {
        uint64_t s = samples[i];
        int clz = clz64_guarded_val(s);
        int ctz = ctz64_ugt_guarded_val(s);
        int eq64 = clz64_total_eq64(s);
        int lt64 = ctz64_total_lt64(s);
        if (eq64 != (s == 0ULL) || lt64 != (s != 0ULL)) {
            printf("FAIL guard pred i=%u eq64=%d lt64=%d\n", i, eq64, lt64);
            return 1;
        }
        acc = (acc * 1315423911ULL) ^ (uint64_t)(clz * 97 + ctz * 31 + eq64 * 7 + lt64);
    }

    float fbuf[5] = {1.5f, -0.25f, 3.75f, 1.25f, 2.0f};
    float fres = f32_stencil_and_signed_zero(fbuf, 4.0f);
    /* a=1.25, b=2.5, c=(3.125)/4.0 = 0.78125; *4.0 = 3.125; + (-1.0) = 2.125 */
    if (fres != 2.125f) {
        printf("FAIL f32 fres=%.8f\n", (double)fres);
        return 1;
    }

    printf("acc=%016llx fres=%.3f\n", (unsigned long long)acc, (double)fres);
    return 0;
}
