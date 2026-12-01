#include <math.h>
#include <stdint.h>
#include <stdio.h>

__attribute__((noinline)) int exact_ctz_shift32(uint32_t x) {
    return x ? ((x >> __builtin_ctz(x)) != 0) : 0;
}

__attribute__((noinline)) int exact_clz_shift32(uint32_t x) {
    return x ? ((x << __builtin_clz(x)) == 0) : 1;
}

__attribute__((noinline)) int exact_ctz_shift64(uint64_t x) {
    return x ? ((x >> __builtin_ctzll(x)) != 0) : 0;
}

__attribute__((noinline)) int exact_clz_shift64(uint64_t x) {
    return x ? ((x << __builtin_clzll(x)) != 0) : 0;
}

__attribute__((noinline)) int clz_gt_24_u32(uint32_t x) {
    return x < 256u ? (__builtin_clz(x | 1u) > 24) : 1;
}

__attribute__((noinline)) int clz_le_56_u64(uint64_t x) {
    return __builtin_clzll(x | 1ull) <= 56;
}

__attribute__((noinline)) uint32_t fallthrough_byte_scan(const unsigned char *buf, size_t n) {
    uint32_t acc = 2166136261u;
    for (size_t i = 0; i < n; i++) {
        unsigned char c = buf[i];
        if (c == '<') {
            acc = (acc ^ 0x3cu) * 16777619u;
            continue;
        }
        if (c == '&') {
            acc = (acc ^ 0x26u) * 16777619u;
            continue;
        }
        if (c >= 0x80u) {
            acc = (acc ^ ((uint32_t)c + 17u)) * 16777619u;
            continue;
        }
        acc = (acc ^ (uint32_t)c) * 16777619u;
    }
    return acc;
}

__attribute__((noinline)) double serial_fp_copysign_sum(const double *xs, size_t n) {
    double sum = 0.0;
    for (size_t i = 0; i < n; i++) {
        double x = xs[i];
        double f = floor(x);
        double c = ceil(x);
        double t = trunc(x);
        double r = rint(x);
        double cs = copysign(t, x);
        sum += (f * 0.5 + c) + (r - t) + cs;
    }
    return sum;
}

int main(void) {
    const uint32_t v32[] = {
        0u, 1u, 2u, 126u, 127u, 128u, 129u, 254u, 255u, 256u,
        0x7fffffffU, 0x80000000U, 0xffffffffU
    };
    for (size_t i = 0; i < sizeof(v32) / sizeof(v32[0]); i++) {
        uint32_t x = v32[i];
        if (exact_ctz_shift32(x) != (x != 0)) return 1;
        if (exact_clz_shift32(x) != (x == 0)) return 2;
        int want_gt24 = (x < 256u) ? ((x | 1u) < 128u) : 1;
        if (clz_gt_24_u32(x) != want_gt24) return 3;
    }

    const uint64_t v64[] = {
        0ull, 1ull, 126ull, 127ull, 128ull, 255ull, 256ull,
        (1ull << 32), (1ull << 63), ~0ull
    };
    for (size_t i = 0; i < sizeof(v64) / sizeof(v64[0]); i++) {
        uint64_t x = v64[i];
        if (exact_ctz_shift64(x) != (x != 0)) return 4;
        if (exact_clz_shift64(x) != (x != 0)) return 5;
        int want_le56 = (x | 1ull) >= 128ull;
        if (clz_le_56_u64(x) != want_le56) return 6;
    }

    static const unsigned char sample[] = "<a>hello &amp; \xc3\xa9 world</a>";
    if (fallthrough_byte_scan(sample, sizeof(sample) - 1) != 0x2a893157u) {
        printf("got %#x\n", fallthrough_byte_scan(sample, sizeof(sample) - 1));
        return 7;
    }

    static const double vals[8] = {-3.75, -2.5, -0.0, 0.0, 0.25, 1.5, 2.75, -0.125};
    double s = serial_fp_copysign_sum(vals, 8);
    if (!(s > -2.5 - 1e-12 && s < -2.5 + 1e-12)) {
        printf("sum = %.17g\n", s);
        return 8;
    }
    return 0;
}
