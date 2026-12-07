/*
 * __builtin_convertvector over 8 x i32 <-> 8 x f32, the 256-bit pair.
 *
 * With AVX in the function this is one packed instruction each way
 * (vcvtdq2ps / vcvttps2dq on a ymm). Without AVX the same builtin converts
 * lane by lane, as it always did, so this file must print identical bits in
 * both builds. Each converted lane is printed as its raw 32-bit pattern, so
 * a rounding or truncation difference changes the output and cannot hide
 * behind a formatted float.
 *
 * Inputs stay inside each conversion's defined range: no float -> int
 * overflow and no NaN, so GCC 16.2 is a valid oracle for every line.
 * The i32 -> f32 inputs include 2^24 + 1, which must round to even
 * (16777216), and values past 2^24 whose spacing is 2 or 4.
 */
#include <stdio.h>
#include <string.h>

typedef int v8si __attribute__((vector_size(32)));
typedef unsigned int v8su __attribute__((vector_size(32)));
typedef float v8sf __attribute__((vector_size(32)));

static void print_bits32(const char *tag, const void *lanes_ptr) {
    unsigned int w[8];
    memcpy(w, lanes_ptr, sizeof w);
    printf("%s", tag);
    for (int i = 0; i < 8; i++) {
        printf(" %08x", w[i]);
    }
    printf("\n");
}

__attribute__((noinline)) static v8sf to_float(v8si a) {
    return __builtin_convertvector(a, v8sf);
}

__attribute__((noinline)) static v8si to_int(v8sf a) {
    return __builtin_convertvector(a, v8si);
}

int main(void) {
    /* i32 -> f32: sign, rounding boundary, and large magnitudes. */
    const v8si ints[] = {
        {0, 1, -1, 7, -8, 16777215, 16777216, 16777217},
        {-16777217, 33554435, -33554433, 123456789, -987654321, 2147483520, -2147483520, 65537},
        {2, 3, 5, 9, -2, -3, -5, -9},
    };
    for (unsigned k = 0; k < sizeof ints / sizeof ints[0]; k++) {
        v8sf f = to_float(ints[k]);
        print_bits32("i2f", &f);
    }

    /* f32 -> i32: truncation toward zero, both signs, and exact integers. */
    const v8sf floats[] = {
        {0.0f, 0.9f, -0.9f, 2.5f, -2.5f, 1000.75f, -1000.75f, 16777215.0f},
        {-16777215.0f, 1.0f, -1.0f, 2147483520.0f, -2147483520.0f, 3.99999f, -3.99999f, 0.5f},
    };
    for (unsigned k = 0; k < sizeof floats / sizeof floats[0]; k++) {
        v8si n = to_int(floats[k]);
        print_bits32("f2i", &n);
    }

    /* Round trip through both directions on a value mix. */
    v8si seed = {11, -22, 33, -44, 55, -66, 77, -88};
    v8si back = to_int(to_float(seed));
    print_bits32("rt", &back);
    return 0;
}
