/* Affine stencil guards: lossy index casts, narrow arithmetic, and zero trips.
 * These are defined C accesses, including the wrap at 128/256/65536. */
#include <stdint.h>
#include <limits.h>
#define NI __attribute__((noinline))

NI void stencil_wrap_u8(float *restrict d, const float *restrict a, int n) {
    for (int i = 0; i < n; ++i) d[i] = a[(uint8_t)i] + a[(uint8_t)(i + 1)];
}
NI void stencil_wrap_i8(float *restrict d, const float *restrict a, int n) {
    for (int i = 0; i < n; ++i) d[i] = a[(int8_t)i] + a[(int8_t)(i + 1)];
}
NI void stencil_wrap_u16(double *restrict d, const double *restrict a, int n) {
    for (int i = 0; i < n; ++i) d[i] = a[(uint16_t)i] + a[(uint16_t)(i + 1)];
}
NI void stencil_wrap_store(float *restrict d, const float *restrict a, int n) {
    for (int i = 0; i < n; ++i) d[(uint8_t)i] = a[i] + a[i + 1];
}
NI double stencil_recip_wrap(const double *a, int n) {
    double s = 0.0;
    for (int i = 0; i < n; ++i) {
        int denominator = ((i * 5 + 7) & 63) + 1;
        s += (1.0 / (double)denominator) * a[(uint8_t)i];
    }
    return s;
}
NI void stencil_linear(float *restrict d, const float *restrict a, int n) {
    for (int i = 1; i + 1 < n; ++i) d[i] = a[i - 1] + a[i + 1];
}
NI void stencil_unsigned(double *restrict d, const double *restrict a, unsigned n) {
    for (unsigned i = 1; i + 1 < n; ++i) d[i] = a[i - 1] + a[i + 1];
}
NI void stencil_bounded_u8(float *restrict d, const float *restrict a) {
    for (int i = 0; i < 64; ++i) d[i] = a[(uint8_t)i] + a[(uint8_t)(i + 1)];
}

#ifndef STENCIL_AFFINE_KERNELS_ONLY
#ifndef PREFIX_SCAN_FREESTANDING
#include <stdio.h>
#endif
static float input[2048], actual[1024], expected[1024];
static double wide_input[131200], wide_actual[65560];
static void check_at(int good, int line) {
    if (!good) {
#ifndef PREFIX_SCAN_FREESTANDING
        fprintf(stderr, "stencil-affine failure at line %d\n", line);
#else
        (void)line;
#endif
        __builtin_trap();
    }
}
#define check(good) check_at((good), __LINE__)
static void reset(void) {
    for (int i = 0; i < 1024; ++i) {
        actual[i] = -111.0f;
        ((volatile float *)expected)[i] = -111.0f;
    }
}
static void compare(int kind, int n) {
    for (int i = 0; i < 1024; ++i) {
        float want = ((const volatile float *)expected)[i];
#ifndef PREFIX_SCAN_FREESTANDING
        if (actual[i] != want) fprintf(stderr, "stencil-affine array kind=%d n=%d i=%d got=%.9g expected=%.9g\n", kind, n, i, (double)actual[i], (double)want);
#else
        (void)kind;
        (void)n;
#endif
        check(actual[i] == want);
    }
}
int main(void) {
    for (int i = 0; i < 2048; ++i) input[i] = (float)i;
    for (int i = 0; i < 131200; ++i) wide_input[i] = (double)i;
    for (int n = 0; n <= 513; ++n) {
        reset(); stencil_wrap_u8(actual, input, n);
        for (int i = 0; i < n; ++i) ((volatile float *)expected)[i] = ((const volatile float *)input)[(uint8_t)i] + ((const volatile float *)input)[(uint8_t)(i + 1)];
        compare(1, n);
        reset(); stencil_wrap_i8(actual, input + 128, n);
        for (int i = 0; i < n; ++i) ((volatile float *)expected)[i] = ((const volatile float *)input)[128 + (int8_t)i] + ((const volatile float *)input)[128 + (int8_t)(i + 1)];
        compare(2, n);
        reset(); stencil_wrap_store(actual, input, n);
        for (int i = 0; i < n; ++i) ((volatile float *)expected)[(uint8_t)i] = ((const volatile float *)input)[i] + ((const volatile float *)input)[i + 1];
        compare(3, n);
        reset(); stencil_linear(actual, input, n);
        for (int i = 1; i + 1 < n; ++i) ((volatile float *)expected)[i] = ((const volatile float *)input)[i - 1] + ((const volatile float *)input)[i + 1];
        compare(4, n);
        stencil_unsigned(wide_actual, wide_input, (unsigned)n);
        for (int i = 1; i + 1 < n; ++i) check(wide_actual[i] == ((const volatile double *)wide_input)[i - 1] + ((const volatile double *)wide_input)[i + 1]);
    }
    reset(); stencil_bounded_u8(actual, input);
    for (int i = 0; i < 64; ++i) ((volatile float *)expected)[i] = ((const volatile float *)input)[i] + ((const volatile float *)input)[i + 1];
    compare(5, 64);
    stencil_wrap_u16(wide_actual, wide_input, 65540);
    for (int i = 0; i < 65540; ++i) check(wide_actual[i] == ((const volatile double *)wide_input)[(uint16_t)i] + ((const volatile double *)wide_input)[(uint16_t)(i + 1)]);
    double sum = 0.0;
    for (int i = 0; i < 513; ++i) {
        int denominator = ((i * 5 + 7) & 63) + 1;
        sum += (1.0 / (double)denominator) * ((const volatile double *)wide_input)[(uint8_t)i];
    }
    double got_sum = stencil_recip_wrap(wide_input, 513);
#ifndef PREFIX_SCAN_FREESTANDING
    if (got_sum != sum) fprintf(stderr, "stencil-affine ordered sum got=%.17g expected=%.17g\n", got_sum, sum);
#endif
    check(got_sum == sum);
    /* The original loops do not access these pointers. Underflowing a vector
     * trip subtraction must not turn a zero-trip call into a memory access. */
    stencil_linear((float *)0, (const float *)0, INT_MIN);
    stencil_linear((float *)0, (const float *)0, -1);
    stencil_linear((float *)0, (const float *)0, 0);
    stencil_unsigned((double *)0, (const double *)0, 0);
    stencil_unsigned((double *)0, (const double *)0, 1);
#ifndef PREFIX_SCAN_FREESTANDING
    printf("stencil-affine ok\n");
#endif
    return 0;
}
#endif
