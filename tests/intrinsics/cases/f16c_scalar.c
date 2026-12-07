// FLAGS: -mf16c
/* Scalar F16C converts: _cvtsh_ss (VCVTPH2PS) and _cvtss_sh (VCVTPS2PH).
 *
 * Every result is checked against the software reference in
 * tests/intrinsics/f16_softref.h, which is derived from the IEEE definitions
 * and not from any processor or compiler:
 *
 *   widen_all   all 65536 binary16 patterns through _cvtsh_ss
 *   narrow_grid a float grid (both signs, all 256 exponents, the high six
 *               mantissa bits, and the low-bit patterns that decide rounding:
 *               exact ties, just below and above a tie, all-ones) through
 *               _cvtss_sh under the four immediate rounding modes, plus the
 *               NaN payload patterns of every exponent-255 significand whose
 *               ten high bits differ
 *
 * Each digest is FNV-1a over the produced bits, so GCC 16.2 must print the same
 * digests as lccc at every optimization level. The MXCSR-controlled form
 * (imm8 bit 2) is not in this case: it is checked by
 * tests/regression/check_f16c_mxcsr_rounding.sh, because GCC 16.2 -O2 is wrong
 * on it (it hoists a loop-invariant conversion out of the MXCSR loop), so a
 * GCC differential would fail on GCC's defect rather than on lccc's.
 */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "../f16_softref.h"

#define FNV_BASIS 0xcbf29ce484222325ULL
#define FNV_PRIME 0x100000001b3ULL

static uint64_t fnv_u32(uint64_t h, uint32_t v) {
    for (unsigned i = 0; i < 4; i++) {
        h ^= (uint8_t)(v >> (8 * i));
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

static void widen_all(uint64_t *digest, unsigned *mismatches) {
    uint64_t h = FNV_BASIS;
    for (uint32_t x = 0; x < 0x10000; x++) {
        uint32_t got = bits_of(_cvtsh_ss((unsigned short)x));
        uint32_t want = ref_h2f_bits((uint16_t)x);
        if (got != want)
            (*mismatches)++;
        h = fnv_u32(h, got);
    }
    *digest = h;
}

/* One narrowing under immediate IMM, checked against the reference. */
#define NARROW_ONE(F, IMM, H, MISMATCHES)                                       \
    do {                                                                        \
        uint16_t got_ = (uint16_t)_cvtss_sh((F), (IMM));                        \
        uint16_t want_ = ref_f2h_bits(bits_of(F), (IMM));                       \
        if (got_ != want_)                                                      \
            (*(MISMATCHES))++;                                                  \
        (H) = fnv_u32((H), got_);                                               \
    } while (0)

static void narrow_grid(uint64_t *digest, unsigned *mismatches) {
    static const uint32_t lows[] = {0x0000, 0x0800, 0x07ff, 0x0fff,
                                    0x1000, 0x1001, 0x17ff, 0x1fff};
    uint64_t h = FNV_BASIS;
    for (uint32_t sign = 0; sign < 2; sign++)
        for (uint32_t exp = 0; exp < 256; exp++)
            for (uint32_t hi = 0; hi < 64; hi++)
                for (unsigned li = 0; li < sizeof lows / sizeof lows[0]; li++) {
                    float f = float_of((sign << 31) | (exp << 23) | (hi << 17) | lows[li]);
                    NARROW_ONE(f, 0, h, mismatches);
                    NARROW_ONE(f, 1, h, mismatches);
                    NARROW_ONE(f, 2, h, mismatches);
                    NARROW_ONE(f, 3, h, mismatches);
                }
    /* NaN payloads: top ten significand bits 1..1023 (both quiet and signaling),
     * both signs, with the low 13 bits zero or all ones. Top ten bits 0 are the
     * infinity pattern and the all-ones NaN with a zero top, which the grid
     * above already covers. */
    for (uint32_t sign = 0; sign < 2; sign++)
        for (uint32_t top = 1; top < 1024; top++)
            for (uint32_t low = 0; low < 2; low++) {
                uint32_t bits = (sign << 31) | 0x7f800000u | (top << 13) | (low ? 0x1fffu : 0u);
                float f = float_of(bits);
                NARROW_ONE(f, 0, h, mismatches);
                NARROW_ONE(f, 3, h, mismatches);
            }
    *digest = h;
}

int main(void) {
    uint64_t widen_digest = 0, narrow_digest = 0;
    unsigned widen_mismatches = 0, narrow_mismatches = 0;
    widen_all(&widen_digest, &widen_mismatches);
    narrow_grid(&narrow_digest, &narrow_mismatches);
    printf("widen_all %016llx\n", (unsigned long long)widen_digest);
    printf("narrow_grid %016llx\n", (unsigned long long)narrow_digest);
    printf("internal_mismatches %u\n", widen_mismatches + narrow_mismatches);
    return widen_mismatches + narrow_mismatches ? 1 : 0;
}
