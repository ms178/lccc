/* Software reference for IEEE binary16 <-> binary32 conversion.
 *
 * Independent of the processor: every result is derived from the bit fields
 * of the operand, so a hardware result is checked against the definition, not
 * against another compiler's code. Used by the F16C differential cases and by
 * tests/regression/check_f16c_mxcsr_rounding.sh and the software-path fixture
 * tests/regression/f16_soft_mxcsr_rounding.c.
 *
 * Semantics (Intel SDM, VCVTPH2PS and VCVTPS2PH):
 *   - binary16 -> binary32 is exact except for NaN: an SNaN is quieted (the
 *     sign is kept, the payload is widened into the top mantissa bits, and the
 *     quiet bit is set). The denormal inputs are exact.
 *   - binary32 -> binary16 rounds the exact value under one of four modes. The
 *     mode numbering is the imm8[1:0] encoding, which is also the MXCSR.RC
 *     encoding: 00 nearest-even, 01 toward -inf, 10 toward +inf, 11 toward 0.
 *     Overflow gives infinity where the mode rounds magnitudes up, and the
 *     largest finite value (65504) where it rounds them down.
 *   - NaN input: sign kept, payload truncated to its top 10 bits, quiet bit set.
 *
 * All arithmetic is on integers. No shift count reaches 32 bits.
 */
#ifndef LCCC_TESTS_F16_SOFTREF_H
#define LCCC_TESTS_F16_SOFTREF_H

#include <stdint.h>

enum { REF_RN = 0, REF_DOWN = 1, REF_UP = 2, REF_TZ = 3 };

/* binary16 bits -> binary32 bits. */
static uint32_t ref_h2f_bits(uint16_t h) {
    uint32_t sign = (uint32_t)(h & 0x8000u) << 16;
    uint32_t e = (h >> 10) & 0x1fu;
    uint32_t m = h & 0x3ffu;
    if (e == 0x1f) {
        if (m == 0)
            return sign | 0x7f800000u;
        return sign | 0x7f800000u | (m << 13) | 0x00400000u; /* quieted */
    }
    if (e == 0) {
        if (m == 0)
            return sign;
        /* Subnormal: value = m * 2^-24. Normalize m into a binary32 significand. */
        int k = 0;
        for (uint32_t t = m; t > 1; t >>= 1)
            k++;
        uint32_t frac = (m - (1u << k)) << (23 - k);
        return sign | (uint32_t)(k + 103) << 23 | frac;
    }
    return sign | (e + 112) << 23 | (m << 13);
}

/* binary32 bits -> binary16 bits under rounding mode MODE (REF_*). */
static uint16_t ref_f2h_bits(uint32_t f, int mode) {
    uint16_t sign = (uint16_t)((f >> 16) & 0x8000u);
    uint32_t e = (f >> 23) & 0xffu;
    uint32_t m = f & 0x7fffffu;
    if (e == 0xff) {
        if (m == 0)
            return (uint16_t)(sign | 0x7c00u);
        return (uint16_t)(sign | 0x7c00u | 0x200u | (m >> 13)); /* quieted */
    }
    /* The exact magnitude is M * 2^E. */
    uint32_t M;
    int E;
    if (e == 0) {
        M = m;
        E = -149;
    } else {
        M = m | 0x800000u;
        E = (int)e - 150;
    }
    if (M == 0)
        return sign;
    int lead = 0; /* floor(log2(M)) */
    for (uint32_t t = M; t > 1; t >>= 1)
        lead++;
    int x_exp = E + lead; /* |x| is in [2^x_exp, 2^(x_exp+1)) */
    int negative = sign != 0;
    if (x_exp >= 16) {
        /* Beyond 65536: every mode but the one that rounds magnitudes down
         * (and the nearest mode, which rounds to infinity) gives max finite. */
        int to_inf = mode == REF_RN || (mode == REF_UP && !negative) ||
                     (mode == REF_DOWN && negative);
        return (uint16_t)(sign | (to_inf ? 0x7c00u : 0x7bffu));
    }
    uint32_t n;      /* kept units of the quantum */
    uint32_t rem;    /* dropped bits, compared against the half quantum */
    uint32_t half;
    uint32_t base;   /* bit pattern at n == 0 (subnormal) or n == 1024 (normal) */
    int normal = x_exp >= -14;
    if (normal) {
        /* M is a normal binary32 significand here, so lead == 23. */
        n = M >> 13;
        rem = M & 0x1fffu;
        half = 0x1000u;
        base = (uint32_t)(x_exp + 15) << 10;
    } else {
        int s = E + 24; /* quantum is 2^-24 */
        if (s >= 0) {
            n = M << s;
            rem = 0;
            half = 1; /* unused: no rounding */
        } else if (-s >= 25) {
            /* M < 2^24 <= half: the value is below half a quantum. */
            n = 0;
            rem = M;
            half = 0xffffffffu; /* > rem */
        } else {
            n = M >> -s;
            rem = M & ((1u << -s) - 1u);
            half = 1u << (-s - 1);
        }
        base = 0;
    }
    int inc;
    switch (mode) {
    case REF_RN:
        inc = rem > half || (rem == half && (n & 1u));
        break;
    case REF_DOWN:
        inc = negative && rem != 0;
        break;
    case REF_UP:
        inc = !negative && rem != 0;
        break;
    default: /* REF_TZ */
        inc = 0;
        break;
    }
    n += (uint32_t)inc;
    /* A carry out of the significand bumps the exponent: the additive form
     * covers it (n == 2048 gives base + 1024, the next binade; for the largest
     * binade that is infinity, and directed modes never reach it unless they
     * should). */
    uint32_t bits = normal ? base + (n - 1024u) : n;
    return (uint16_t)(sign | bits);
}

#endif /* LCCC_TESTS_F16_SOFTREF_H */
