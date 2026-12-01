#include <stdint.h>
#include <stddef.h>

/* 1. 3-block switch LUT boolean classifier (exercises <2 block gate + ILP32 single BitTest). */
__attribute__((noinline))
int reg_is_vowel(int c) {
    switch (c) {
        case 'a': case 'e': case 'i': case 'o': case 'u':
        case 'A': case 'E': case 'I': case 'O': case 'U':
            return 1;
        default:
            return 0;
    }
}

/* 2. Asymmetric wide 2-value switch (span 58 <= 64, lo32 != hi32 on ILP32). */
__attribute__((noinline))
int reg_wide_twoval(int c) {
    switch (c) {
        case 'A': case 'Z': case 'b': case 'q': case 'z':
            return 7;
        default:
            return -3;
    }
}

/* 3. Struct constant-offset GEP folding across signed/unsigned/FP/unscaled offsets. */
struct MixedOffsets {
    int8_t   s8;
    uint8_t  u8;
    int16_t  s16;
    uint16_t u16;
    int32_t  s32;
    uint32_t u32;
    int64_t  s64;
    uint64_t u64;
    float    f32;
    double   f64;
};

#pragma pack(push, 1)
struct UnalignedOffsets {
    uint8_t  tag;
    int32_t  u_s32;
    int64_t  u_s64;
    double   u_f64;
};
#pragma pack(pop)

__attribute__((noinline))
int64_t reg_mixed_roundtrip(struct MixedOffsets *m, struct UnalignedOffsets *u, int delta) {
    m->s8  = (int8_t)(m->s8 - delta);
    m->u8  = (uint8_t)(m->u8 + (unsigned)delta);
    m->s16 = (int16_t)(m->s16 - delta * 3);
    m->u16 = (uint16_t)(m->u16 + (unsigned)delta * 5u);
    m->s32 = m->s32 - delta * 7;
    m->u32 = m->u32 + (uint32_t)delta * 11u;
    m->s64 = m->s64 - (int64_t)delta * 13;
    m->u64 = m->u64 + (uint64_t)(unsigned)delta * 17ULL;
    m->f32 = m->f32 + 1.5f;
    m->f64 = m->f64 + 2.25;

    /* Negative pointer offset load/store (ldur/stur on AArch64, -imm(base) on RISC-V). */
    int32_t *mid = &m->s32;
    int16_t prev_s16 = *(const int16_t *)((const char *)mid - (offsetof(struct MixedOffsets, s32) - offsetof(struct MixedOffsets, s16)));

    u->u_s32 += delta;
    u->u_s64 -= (int64_t)delta * 19;
    u->u_f64 += 0.5;

    return (int64_t)m->s8 + (int64_t)m->u8 + (int64_t)prev_s16 + (int64_t)m->u16
         + (int64_t)m->s32 + (int64_t)m->u32 + m->s64 + (int64_t)m->u64
         + (int64_t)(m->f32 * 4.0f) + (int64_t)(m->f64 * 4.0)
         + (int64_t)u->u_s32 + u->u_s64 + (int64_t)(u->u_f64 * 2.0);
}

/* 4. Vectorized reduction across odd tail lengths (exercises scalar remainder loop). */
__attribute__((noinline))
uint64_t reg_sum_u64(const uint64_t *a, size_t n) {
    uint64_t acc = 0;
    for (size_t i = 0; i < n; i++) {
        acc += a[i];
    }
    return acc;
}

int main(void) {
    int v_cnt = 0;
    int w_acc = 0;
    for (int c = -10; c < 140; c++) {
        v_cnt += reg_is_vowel(c);
        w_acc += reg_wide_twoval(c);
    }
    if (v_cnt != 10) return 1;
    /* 5 hits * 7 + 145 misses * (-3) = 35 - 435 = -400 */
    if (w_acc != -400) return 2;

    struct MixedOffsets m = { -5, 200, -1000, 50000, -100000, 3000000000u, -9000000000LL, 123456789ULL, 3.25f, -7.5 };
    struct UnalignedOffsets u = { 0x5a, -42, 9876543210LL, 12.5 };
    int64_t got = reg_mixed_roundtrip(&m, &u, 3);
    struct MixedOffsets m2 = { -5, 200, -1000, 50000, -100000, 3000000000u, -9000000000LL, 123456789ULL, 3.25f, -7.5 };
    if (m.s8 != (int8_t)(m2.s8 - 3) || m.u8 != 203 || m.s16 != -1009 || m.u16 != 50015) return 3;
    if (got != -399882765LL) {
        /* Verify exact arithmetic deterministically against step-by-step computation: */
        int64_t exp = (int64_t)(-8) + 203 + (-1009) + 50015
                    + (-100021) + (int64_t)3000000033ULL + (-9000000039LL) + 123456840LL
                    + (int64_t)(4.75f * 4.0f) + (int64_t)(-5.25 * 4.0)
                    + (-39) + (9876543210LL - 57) + (int64_t)(13.0 * 2.0);
        if (got != exp) return 4;
    }

    uint64_t buf[67];
    for (size_t i = 0; i < 67; i++) buf[i] = (uint64_t)(i * 131 + 7);
    for (size_t n = 0; n <= 67; n++) {
        uint64_t exp = 0;
        for (size_t i = 0; i < n; i++) exp += buf[i];
        if (reg_sum_u64(buf, n) != exp) return 5;
    }
    return 0;
}
