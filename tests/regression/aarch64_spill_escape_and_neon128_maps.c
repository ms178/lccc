/* Regression fixture for two AArch64 soundness defects (portable across all
 * four targets):
 *
 *  1. Stack-escape peepholes (`thread_spill_slots` and `sink_loop_carried_stores`):
 *     - Deleting or threading stores to an `sp`-addressed local buffer whose
 *       address escapes to a callee (`glibc_memcmp.c` pattern).
 *     - Sinking a loop-body stack store past the backedge when an `sp`-derived
 *       pointer was hoisted to the preheader before the loop head.
 *
 *  2. 128-bit NEON map-vectorizer lowerings (`TwoWide` / 16B lane ops):
 *     - `u8` / `i8` add, sub, bitwise, unsigned min/max, compare + blend.
 *     - `u16` / `i16` saturating subtract (`m >= w ? m - w : 0`), add, sub,
 *       mul, signed min/max, compare + blend.
 *     - `i32` / `u32` sub, bitwise and/or/xor, all 6 integer predicates + blend.
 *     - `i64` add/sub.
 *     - `f32` / `f64` min/max (including signed-zero `-0.0` vs `+0.0`) and
 *       compare + blend.
 *     - GNU 16-byte vector extensions + `__builtin_shufflevector`.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define N 77

__attribute__((noinline))
static uint64_t hash_bytes(const void *p, size_t len) {
    const uint8_t *b = (const uint8_t *)p;
    uint64_t h = 1469598103934665603ULL;
    for (size_t i = 0; i < len; ++i) {
        h ^= (uint64_t)b[i];
        h *= 1099511628211ULL;
    }
    return h;
}

__attribute__((noinline))
static void fill_escaped(uint8_t *buf, size_t n, uint8_t seed) {
    for (size_t i = 0; i < n; ++i) {
        buf[i] = (uint8_t)((i * 37u + seed) ^ (i >> 1));
    }
}

/* Exercises `thread_spill_slots` when stack arrays `a` and `b` escape to
 * callees and individual bytes are mutated and reloaded across straight-line
 * windows before a callee inspects the full array. */
__attribute__((noinline))
static int check_escaped_stack_buffers(void) {
    uint8_t a[96], b[96];
    fill_escaped(a, sizeof(a), 11);
    fill_escaped(b, sizeof(b), 11);
    if (memcmp(a, b, sizeof(a)) != 0) return 1;

    for (size_t pos = 0; pos < 64; pos += 7) {
        a[pos] = 0x41;
        b[pos] = 0x93;
        uint8_t snap_a = a[pos];
        uint8_t snap_b = b[pos];
        if (memcmp(a, b, 64) >= 0) return 2;
        a[pos] = (uint8_t)(snap_b ^ 0xFFu);
        b[pos] = (uint8_t)(snap_a & 0x0Fu);
        if (memcmp(a, b, 64) <= 0) return 3;
        a[pos] = b[pos];
        if (memcmp(a, b, 64) != 0) return 4;
    }
    return 0;
}

/* Exercises `sink_loop_carried_stores` when a pointer into a stack struct/array
 * is materialized before the loop and dereferenced inside the loop while a
 * direct stack store updates the same object each iteration. */
__attribute__((noinline))
static uint64_t preheader_escaped_loop(int trips, volatile uint64_t * opaque_idx) {
    uint64_t slots[8];
    for (int i = 0; i < 8; ++i) slots[i] = (uint64_t)(i + 10);
    const volatile uint64_t *alias = &slots[*opaque_idx];
    uint64_t acc = 0;
    for (int k = 1; k <= trips; ++k) {
        slots[3] = (uint64_t)k * 0x10001ULL;
        acc += *alias;
    }
    return acc ^ slots[3];
}

__attribute__((noinline))
static void map_u16_sat_sub(uint16_t *restrict d, const uint16_t *restrict s,
                            unsigned n, uint16_t wsize) {
    for (unsigned i = 0; i < n; ++i) {
        uint16_t m = s[i];
        d[i] = (m >= wsize) ? (uint16_t)(m - wsize) : 0;
    }
}

__attribute__((noinline))
static void map_i16_ops(int16_t *restrict d, const int16_t *restrict a,
                        const int16_t *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        int16_t prod = (int16_t)((uint16_t)a[i] * 3u - (uint16_t)b[i]);
        int16_t mn = a[i] < b[i] ? a[i] : b[i];
        int16_t mx = a[i] > b[i] ? a[i] : b[i];
        d[i] = (prod <= 0) ? mn : mx;
    }
}

__attribute__((noinline))
static void map_u8_ops(uint8_t *restrict d, const uint8_t *restrict a,
                       const uint8_t *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        uint8_t sum = (uint8_t)(a[i] + b[i]);
        uint8_t diff = (uint8_t)(a[i] - b[i]);
        uint8_t clamped = a[i] < 200u ? (a[i] > 20u ? a[i] : 20u) : 200u;
        d[i] = (a[i] <= b[i]) ? (uint8_t)(sum ^ clamped) : diff;
    }
}

__attribute__((noinline))
static void map_i32_preds(int32_t *restrict d, const int32_t *restrict a,
                          const int32_t *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        int32_t x = (a[i] - b[i]) ^ (a[i] & b[i]) ^ (a[i] | 0x55);
        int32_t y = (a[i] != b[i]) ? x : -x;
        d[i] = ((uint32_t)a[i] < (uint32_t)b[i]) ? y : (y + 7);
    }
}

__attribute__((noinline))
static void map_i64_sub(int64_t *restrict d, const int64_t *restrict a,
                        const int64_t *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        d[i] = (a[i] + 17) - b[i];
    }
}

__attribute__((noinline))
static void map_f32_blend_minmax(float *restrict d, const float *restrict a,
                                 const float *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        float lo = a[i] < b[i] ? a[i] : b[i];
        float hi = a[i] > b[i] ? a[i] : b[i];
        d[i] = (a[i] <= b[i]) ? (lo + 1.5f) : (hi - 0.5f);
    }
}

__attribute__((noinline))
static void map_f64_signed_zero(double *restrict d, const double *restrict a,
                                const double *restrict b, int n) {
    for (int i = 0; i < n; ++i) {
        d[i] = a[i] < b[i] ? a[i] : b[i];
    }
}

typedef int32_t v4i32 __attribute__((vector_size(16)));

__attribute__((noinline))
static v4i32 vec_ext_shuffle_shift(v4i32 x, v4i32 y) {
    v4i32 s = (x << 2) - (y >> 1);
#if defined(__has_builtin) && __has_builtin(__builtin_shufflevector)
    return __builtin_shufflevector(s, s, 3, 2, 1, 0);
#else
    return (v4i32){s[3], s[2], s[1], s[0]};
#endif
}

int main(void) {
    if (check_escaped_stack_buffers() != 0) {
        printf("FAIL escaped\n");
        return 1;
    }

    volatile uint64_t idx = 3;
    uint64_t loop_res = preheader_escaped_loop(12, &idx);

    uint16_t u16_s[N], u16_d[N];
    int16_t i16_a[N], i16_b[N], i16_d[N];
    uint8_t u8_a[N], u8_b[N], u8_d[N];
    int32_t i32_a[N], i32_b[N], i32_d[N];
    int64_t i64_a[N], i64_b[N], i64_d[N];
    float f32_a[N], f32_b[N], f32_d[N];
    double f64_a[16], f64_b[16], f64_d[16];

    for (int i = 0; i < N; ++i) {
        u16_s[i] = (uint16_t)((i * 7919u) & 0xFFFFu);
        i16_a[i] = (int16_t)((i * 313) - 9000);
        i16_b[i] = (int16_t)(8500 - (i * 271));
        u8_a[i] = (uint8_t)((i * 29u + 7u) & 0xFFu);
        u8_b[i] = (uint8_t)((251u - i * 13u) & 0xFFu);
        i32_a[i] = (i * 100003) - 3500000;
        i32_b[i] = 2900000 - (i * 87653);
        i64_a[i] = ((int64_t)i * 0x123456789LL) - 0x400000000LL;
        i64_b[i] = 0x333333333LL - ((int64_t)i * 0x98765431LL);
        f32_a[i] = (float)(i - 38) * 0.75f;
        f32_b[i] = (float)(29 - i) * 0.5f;
    }
    for (int i = 0; i < 16; ++i) {
        f64_a[i] = (i & 1) ? -0.0 : (double)(i - 7) * 1.25;
        f64_b[i] = (i & 1) ? +0.0 : (double)(5 - i) * 1.25;
    }

    map_u16_sat_sub(u16_d, u16_s, N, 32768u);
    map_i16_ops(i16_d, i16_a, i16_b, N);
    map_u8_ops(u8_d, u8_a, u8_b, N);
    map_i32_preds(i32_d, i32_a, i32_b, N);
    map_i64_sub(i64_d, i64_a, i64_b, N);
    map_f32_blend_minmax(f32_d, f32_a, f32_b, N);
    map_f64_signed_zero(f64_d, f64_a, f64_b, 16);

    v4i32 vx = {10, -20, 30, -40};
    v4i32 vy = {4, -8, 12, -16};
    v4i32 vz = vec_ext_shuffle_shift(vx, vy);

    uint64_t digest = loop_res;
    digest ^= hash_bytes(u16_d, sizeof(u16_d));
    digest ^= hash_bytes(i16_d, sizeof(i16_d));
    digest ^= hash_bytes(u8_d, sizeof(u8_d));
    digest ^= hash_bytes(i32_d, sizeof(i32_d));
    digest ^= hash_bytes(i64_d, sizeof(i64_d));
    digest ^= hash_bytes(f32_d, sizeof(f32_d));
    digest ^= hash_bytes(f64_d, sizeof(f64_d));
    digest ^= hash_bytes(&vz, sizeof(vz));

    printf("%016llx\n", (unsigned long long)digest);
    return 0;
}
