/* Regression tests for constant folding of:
 * - mixed integer/floating comparisons and binary ops (`long + float`, `ulong > double`)
 * - full-width integer-to-float cast (`(float)9223372036854775808ul`)
 * - mixed int/float conditional operators (`1 ? (unsigned)-1 : 1.0`, `1.5f ?: 0`)
 * - runtime cast of unsigned subword values to floating point (`(double)(unsigned short)-9`)
 * - switch promotion of literal controlling expressions (`switch (0)`)
 */
extern void abort(void);

static const int cmp_u64_gt_double = (18446744073709551615ul > 1.0);
static const int cmp_neg_long_lt_float = (((long)-1 + 0.0f) < 0.0f);
static const float u64_bit63_to_float = (float)9223372036854775808ul;
static const double cond_uint_or_dbl = (1 ? (unsigned int)-1 : 1.0);
static const double cond_sint_or_dbl = (0 ? 1.0 : -9);
static const float cond_gnu_f32_or_int = (1.5f ?: 0);

_Static_assert((18446744073709551615ul > 1.0) == 1, "u64 max > 1.0");
_Static_assert((((long)-1) + 0.0f) < 0.0f, "-1L + 0.0f < 0.0f");
_Static_assert((1 ? (unsigned int)-1 : 1.0) > 4e9, "cond uint vs double");
_Static_assert((0 ? 1.0 : -9) < 0.0, "cond double vs int");

__attribute__((noinline)) double runtime_u16_to_double(short s) {
    return (double)(unsigned short)s;
}

__attribute__((noinline)) float runtime_u8_to_float(signed char c) {
    return (float)(unsigned char)c;
}

__attribute__((noinline)) int switch_literal_zero(void) {
    switch (0) {
    case 0:
        return 42;
    default:
        return -1;
    }
}

int main(void) {
    if (cmp_u64_gt_double != 1) abort();
    if (cmp_neg_long_lt_float != 1) abort();
    if (!(u64_bit63_to_float > 9.2e18f && u64_bit63_to_float < 9.3e18f)) abort();
    if (!(cond_uint_or_dbl > 4294967294.0 && cond_uint_or_dbl < 4294967296.0)) abort();
    if (cond_sint_or_dbl != -9.0) abort();
    if (cond_gnu_f32_or_int != 1.5f) abort();
    if (runtime_u16_to_double(-9) != 65527.0) abort();
    if (runtime_u8_to_float(-9) != 247.0f) abort();
    if (switch_literal_zero() != 42) abort();
    return 0;
}
