#include <stdio.h>

/* Constants wider than 64 bits in a 128-bit compare. None of these is
 * representable in i64, so a compiler that reads the low 64 bits of the
 * constant (2^64 as 0, 2^64 + 5 as 5) gets the compare wrong. The expected
 * results follow from the arithmetic value of x, which is in [0, 2^64).
 *
 * Exit status is 0 on success and 1 when any check fails (a raw count would
 * wrap at 256). */
__attribute__((noinline)) int eq_2p64(unsigned long long x) { return (__int128)x == ((__int128)1 << 64); }
__attribute__((noinline)) int ne_2p64(unsigned long long x) { return (__int128)x != ((__int128)1 << 64); }
__attribute__((noinline)) int lt_2p64(unsigned long long x) { return (__int128)x < ((__int128)1 << 64); }
__attribute__((noinline)) int ge_2p64(unsigned long long x) { return (__int128)x >= ((__int128)1 << 64); }
__attribute__((noinline)) int lt_neg(unsigned long long x) { return (__int128)x < -((__int128)1 << 63) - 1; }
__attribute__((noinline)) int gt_neg(unsigned long long x) { return (__int128)x > -((__int128)1 << 63) - 1; }
__attribute__((noinline)) int eq_zero_plus_2p64(unsigned long long x) { return (__int128)x == (((__int128)1 << 64) + 0); }

int main(void) {
    unsigned long long xs[] = {0, 1, 5, 0xffffffffffffffffULL};
    int bad = 0;
    for (unsigned i = 0; i < sizeof xs / sizeof xs[0]; i++) {
        unsigned long long x = xs[i];
        int want_eq = 0;                  /* x can never equal 2^64 */
        int want_lt = 1;                  /* x < 2^64 always */
        int want_ge = 0;
        int want_lt_neg = 0;              /* x < -2^63-1 never (x >= 0) */
        int want_gt_neg = 1;              /* x > -2^63-1 always */
        if (eq_2p64(x) != want_eq) { printf("eq_2p64 %llu got %d\n", x, eq_2p64(x)); bad++; }
        if (ne_2p64(x) != 1) { printf("ne_2p64 %llu got %d\n", x, ne_2p64(x)); bad++; }
        if (lt_2p64(x) != want_lt) { printf("lt_2p64 %llu got %d\n", x, lt_2p64(x)); bad++; }
        if (ge_2p64(x) != want_ge) { printf("ge_2p64 %llu got %d\n", x, ge_2p64(x)); bad++; }
        if (lt_neg(x) != want_lt_neg) { printf("lt_neg %llu got %d\n", x, lt_neg(x)); bad++; }
        if (gt_neg(x) != want_gt_neg) { printf("gt_neg %llu got %d\n", x, gt_neg(x)); bad++; }
        if (eq_zero_plus_2p64(x) != want_eq) { printf("eq_zero_plus_2p64 %llu got %d\n", x, eq_zero_plus_2p64(x)); bad++; }
    }
    printf("i128_wide_constant_compare: %d bad\n", bad);
    return bad != 0;
}
