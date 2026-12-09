/* Literal _cvtsh_ss folds to a constant; a runtime widen keeps its instruction.
 *
 * check_f16c_mxcsr_rounding.sh compiles this at -O1 and -O2 with -mf16c and
 * checks the assembly: each lit_* function contains no vcvtph2ps, and the
 * runtime control contains exactly one. The program then checks the values
 * against bit patterns written out by hand (Intel SDM, VCVTPH2PS): 1.0h is
 * 0x3f800000, the smallest denormal 2^-24 is 0x33800000, a quiet NaN keeps its
 * payload, and an SNaN is quieted. Exit status 0 means every value matches. */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static uint32_t bits_of(float f) {
    uint32_t u;
    memcpy(&u, &f, sizeof u);
    return u;
}

__attribute__((noinline)) float lit_one(void) { return _cvtsh_ss(0x3c00); }
__attribute__((noinline)) float lit_min_denormal(void) { return _cvtsh_ss(0x0001); }
__attribute__((noinline)) float lit_neg_zero(void) { return _cvtsh_ss(0x8000); }
__attribute__((noinline)) float lit_quiet_nan(void) { return _cvtsh_ss(0x7e01); }
__attribute__((noinline)) float lit_snan_quieted(void) { return _cvtsh_ss(0x7d01); }
__attribute__((noinline)) float runtime_widen(uint16_t h) { return _cvtsh_ss(h); }

int main(void) {
    int bad = 0;
    /* Volatile: the control widen must see a value the compiler cannot fold. */
    volatile uint16_t vin = 0x3c00;
    struct { const char *name; uint32_t got, want; } t[] = {
        {"lit_one", bits_of(lit_one()), 0x3f800000u},
        {"lit_min_denormal", bits_of(lit_min_denormal()), 0x33800000u},
        {"lit_neg_zero", bits_of(lit_neg_zero()), 0x80000000u},
        {"lit_quiet_nan", bits_of(lit_quiet_nan()), 0x7fc02000u},
        {"lit_snan_quieted", bits_of(lit_snan_quieted()), 0x7fe02000u},
        {"runtime_widen", bits_of(runtime_widen(vin)), 0x3f800000u},
    };
    for (size_t i = 0; i < sizeof t / sizeof t[0]; i++) {
        if (t[i].got != t[i].want) {
            printf("%s got=0x%08x want=0x%08x\n", t[i].name, (unsigned)t[i].got,
                   (unsigned)t[i].want);
            bad++;
        }
    }
    printf("f16c_literal_widen_fold: %zu values, mismatches %d\n",
           sizeof t / sizeof t[0], bad);
    return bad != 0;
}
