/* Exhaustive binary16 -> binary32 widening through _cvtsh_ss.
 *
 * The oracle is decode_ref below: a plain C bit-construction of the IEEE
 * value that never calls the compiler's conversion, the F16C instruction, or
 * lccc's constant folder. Its rules are the ones Intel documents for
 * VCVTPH2PS (SDM Vol. 2C, VCVTPH2PS): a denormal half converts exactly to a
 * normal float; an infinity keeps its sign; a NaN keeps its sign and low
 * payload and has its quiet bit set (an SNaN is quieted, Invalid is masked).
 *
 * Checked: all 65536 patterns through a runtime (volatile) input, which takes
 * the hardware path, and the named corners through a literal constant, which
 * the front end may fold. Exit status 0 means zero mismatches. */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static uint32_t bits_of(float f) {
    uint32_t u;
    memcpy(&u, &f, sizeof u);
    return u;
}

/* Binary32 bits of the binary16 value `h`, built field by field. */
static uint32_t decode_ref(uint16_t h) {
    uint32_t sign = ((uint32_t)h & 0x8000u) << 16;
    uint32_t exp = (h >> 10) & 0x1fu;
    uint32_t mant = h & 0x3ffu;

    if (exp == 0x1fu) {
        if (mant == 0)
            return sign | 0x7f800000u;              /* +-infinity */
        return sign | 0x7f800000u | (mant << 13) | 0x00400000u; /* quieted NaN */
    }
    if (exp != 0) /* normal: rebias 15 -> 127, widen the 10-bit fraction */
        return sign | ((exp + 112u) << 23) | (mant << 13);
    if (mant == 0)
        return sign;                                /* +-0 */

    /* Denormal: value = mant * 2^-24. Normalise so the leading one is bit 10. */
    uint32_t p = 0;                                 /* index of the leading one */
    while ((mant >> p) > 1u)
        p++;
    /* value = 2^(p-24) * (1.f), so the binary32 exponent is p - 24 + 127. */
    return sign | ((p + 103u) << 23) | ((mant << (23u - p)) & 0x007fffffu);
}

static long failures;

static void report(const char *what, uint16_t h, uint32_t got, uint32_t want) {
    if (failures++ < 8)
        printf("%s h=0x%04x got=0x%08x want=0x%08x\n", what, (unsigned)h,
               (unsigned)got, (unsigned)want);
}

#define CHECK_CONST(H)                                                       \
    do {                                                                     \
        uint16_t c_ = (uint16_t)(H);                                         \
        uint32_t got_ = bits_of(_cvtsh_ss((uint16_t)(H)));                   \
        if (got_ != decode_ref(c_))                                          \
            report("const", c_, got_, decode_ref(c_));                       \
    } while (0)

int main(void) {
    /* Named corners through literal constants. */
    CHECK_CONST(0x0000);
    CHECK_CONST(0x8000);
    CHECK_CONST(0x0001);
    CHECK_CONST(0x8001);
    CHECK_CONST(0x03ff);
    CHECK_CONST(0x0400);
    CHECK_CONST(0x3c00);
    CHECK_CONST(0x7bff);
    CHECK_CONST(0x7c00);
    CHECK_CONST(0xfc00);
    CHECK_CONST(0x7c01);
    CHECK_CONST(0x7d01);
    CHECK_CONST(0xfd55);
    CHECK_CONST(0x7e00);
    CHECK_CONST(0xffff);

    /* Every pattern through the hardware path. */
    for (uint32_t h = 0; h <= 0xffffu; h++) {
        volatile uint16_t vin = (uint16_t)h;
        uint32_t got = bits_of(_cvtsh_ss(vin));
        uint32_t want = decode_ref((uint16_t)h);
        if (got != want)
            report("runtime", (uint16_t)h, got, want);
    }

    printf("f16c_cvtsh_ss_all_inputs: 65536 runtime + 15 constant, mismatches %ld\n",
           failures);
    return failures != 0;
}
