/* Software binary32 -> binary16 conversion under the dynamic rounding mode.
 *
 * No -mf16c: the conversion is the branchless software sequence. With
 * FENV_ACCESS on, the rounding mode is observable, so every result must follow
 * MXCSR.RC as GCC -O0 and Clang 23.1.7 do (verified by hand: the tie 1+2^-11 is
 * 0x3c00 under nearest and 0x3c01 under up). Before the fix this sequence
 * ignored MXCSR and returned nearest-even for every mode.
 *
 * Checked, each against tests/intrinsics/f16_softref.h (integer-only, derived
 * from the binary16 definition, never from a compiler):
 *
 *   grid    every exponent, both signs, a high-mantissa sweep, and the low-bit
 *           patterns that decide rounding at every shift the subnormal path
 *           can use: exact ties, just below and just above a tie, all-ones.
 *           Converted under all four modes, through a runtime input.
 *   edges   the named boundaries: 65504, 65519.99..., 65520, 65536, the largest
 *           subnormal, 2^-25 (tie to zero under nearest, up to the smallest
 *           subnormal under up), 2^-24, zero, infinity, NaN.
 *   hoist   a loop-invariant input converted once per iteration while the mode
 *           alternates. A compiler that hoists the conversion past the mode
 *           change returns the wrong value for the odd iterations.
 *
 * Prints one line per property and "soft_mxcsr_mismatches N" (the total).
 * Returns 1 when N is nonzero. MXCSR is restored to round-to-nearest on exit.
 */
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <xmmintrin.h>

#include "../intrinsics/f16_softref.h"

#pragma STDC FENV_ACCESS ON

static const unsigned mxcsr_rc[4] = {_MM_ROUND_NEAREST, _MM_ROUND_DOWN, _MM_ROUND_UP,
                                     _MM_ROUND_TOWARD_ZERO};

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

static uint16_t half_of(float f) {
    /* The conversion under test. Input and result are runtime values. */
    _Float16 h = (_Float16)f;
    uint16_t u;
    memcpy(&u, &h, sizeof u);
    return u;
}

static void set_rc(unsigned rc) { _mm_setcsr((_mm_getcsr() & ~_MM_ROUND_MASK) | rc); }

#define GRID_MAX (2 * 256 * 64 * 128)
static uint32_t grid[GRID_MAX];
static size_t grid_n;

static void build_grid(void) {
    /* Low-bit patterns: 0, then for each k in 0..22 the set {2^k - 1, 2^k,
     * 2^k + 1, 2^k | 2^(k+1)} clipped to the 23-bit significand. */
    uint32_t low[128];
    size_t nl = 0;
    low[nl++] = 0u;
    for (unsigned k = 0; k < 23; k++) {
        uint32_t p = 1u << k;
        uint32_t cand[4] = {p - 1u, p, p + 1u, p | (k + 1 < 23 ? (p << 1) : 0u)};
        for (size_t i = 0; i < 4; i++)
            if (cand[i] <= 0x7fffffu) low[nl++] = cand[i];
    }
    low[nl++] = 0x7fffffu;
    grid_n = 0;
    for (uint32_t s = 0; s < 2; s++)
        for (uint32_t e = 0; e < 256; e++)
            for (uint32_t hm = 0; hm < 64; hm++)
                for (size_t i = 0; i < nl; i++) {
                    uint32_t m = (hm << 17) | low[i];
                    grid[grid_n++] = (s << 31) | (e << 23) | (m & 0x7fffffu);
                }
}

static unsigned check_grid(void) {
    unsigned bad = 0;
    for (int m = 0; m < 4; m++) {
        set_rc(mxcsr_rc[m]);
        for (size_t i = 0; i < grid_n; i++) {
            uint32_t bits = grid[i];
            uint16_t got = half_of(float_of(bits));
            uint16_t want = ref_f2h_bits(bits, m);
            if (got != want)
                bad++;
        }
    }
    set_rc(_MM_ROUND_NEAREST);
    return bad;
}

static unsigned check_edges(void) {
    static const uint32_t edges[] = {
        0x00000000u, /* +0 */
        0x80000000u, /* -0 */
        0x33000000u, /* 2^-25: tie to zero under nearest, smallest subnormal under up */
        0x33000001u, /* just above 2^-25 */
        0x32ffffffu, /* just below 2^-25 */
        0x33800000u, /* 2^-24: smallest subnormal, exact */
        0x387fc000u, /* largest subnormal region value */
        0x38800000u, /* 2^-14: smallest normal, exact */
        0x477fe000u, /* 65504: largest finite, exact */
        0x477fe001u, /* just above 65504 */
        0x477ff000u, /* 65520 - tie: nearest overflows */
        0x477fefffu, /* just below 65520 */
        0x47800000u, /* 65536: overflow for every mode but toward zero */
        0x7f7fffffu, /* FLT_MAX */
        0x7f800000u, /* +inf */
        0xff800000u, /* -inf */
        0x7fc00000u, /* quiet NaN */
        0x7f800001u, /* signalling NaN */
    };
    unsigned bad = 0;
    for (int m = 0; m < 4; m++) {
        set_rc(mxcsr_rc[m]);
        for (size_t i = 0; i < sizeof edges / sizeof edges[0]; i++) {
            uint32_t bits = edges[i];
            uint16_t got = half_of(float_of(bits));
            uint16_t want = ref_f2h_bits(bits, m);
            /* NaN payloads are not ordered by the reference beyond the quiet
             * bit and sign: compare the class and the sign for NaN inputs. */
            int nan_in = (bits & 0x7f800000u) == 0x7f800000u && (bits & 0x007fffffu);
            if (nan_in) {
                if ((got & 0x7c00u) != 0x7c00u || (got & 0x03ffu) == 0 ||
                    ((got ^ want) & 0x8000u))
                    bad++;
            } else if (got != want) {
                bad++;
            }
        }
    }
    set_rc(_MM_ROUND_NEAREST);
    return bad;
}

/* Loop-invariant input, mode alternating per iteration. */
__attribute__((noinline)) static unsigned check_hoist(float x, int n) {
    unsigned bad = 0;
    uint32_t bits = bits_of(x);
    for (int i = 0; i < n; i++) {
        int m = (i & 1) ? REF_UP : REF_RN;
        set_rc(mxcsr_rc[m]);
        uint16_t got = half_of(x);
        uint16_t want = ref_f2h_bits(bits, m);
        bad += (got != want);
    }
    set_rc(_MM_ROUND_NEAREST);
    return bad;
}

int main(void) {
    build_grid();
    unsigned g = check_grid();
    unsigned e = check_edges();
    /* 1 + 2^-11 lies between two binary16 values (0x3c00 and 0x3c01); the
     * loop alternates nearest and up over an even trip count. */
    unsigned h = check_hoist(float_of(0x3f801000u), 8);
    printf("grid %s (%u mismatches over %zu inputs x 4 modes)\n", g ? "FAIL" : "PASS", g,
           grid_n);
    printf("edges %s (%u mismatches)\n", e ? "FAIL" : "PASS", e);
    printf("hoist %s (%u mismatches)\n", h ? "FAIL" : "PASS", h);
    unsigned total = g + e + h;
    printf("soft_mxcsr_mismatches %u\n", total);
    return total != 0;
}
