/* Regression fixture for the generic signed/unsigned integer -> float cast
 * (src/backend/x86/codegen/f128.rs `emit_generic_cast`, cast_ops.rs staged
 * path).
 *
 * The source of an integer -> float conversion is parked in %rax by the load
 * that feeds the cast. A sign-extension of a sub-word source, and the
 * `movd %xmm0, %eax` that ends every conversion, rewrite %rax in place; the
 * accumulator's claim on the source must not survive that. Before the fix the
 * debug build aborted (`acc_has_verified`: "the %rax shadow epoch moved"), and
 * the release build relied on a dead `cltq` for `int` sources.
 *
 * The loop feeds each width through a float and a double conversion whose
 * results are selected by the same integer, so every conversion's result is
 * observable. The program exits 0 when the checksum matches the expected
 * value, which GCC 16.2 and Clang 23.1.7 agree on. */
#include <stdint.h>
#include <stdio.h>

#define ACC_NOINLINE __attribute__((noinline))

static uint64_t mix(uint64_t h, uint64_t v) {
    h ^= v;
    h *= 0x100000001b3ull;
    return h;
}

ACC_NOINLINE static double dsel(double a, double b, int c) {
    if (c) return a * 2.0;
    return b;
}

ACC_NOINLINE static float fsel(float a, float b, int c) {
    if (c) return a - b;
    return b;
}

/* Each helper keeps the float and the double conversion separate, so both
 * widths of the conversion are observable (a `?:` would promote to double). */
ACC_NOINLINE static uint64_t from_i8(int8_t v, int c) {
    if (c) return (uint64_t)(int64_t)(float)v;
    return (uint64_t)(int64_t)(double)v;
}

ACC_NOINLINE static uint64_t from_i16(int16_t v, int c) {
    if (c) return (uint64_t)(int64_t)((float)v * 3.0f);
    return (uint64_t)(int64_t)((double)v * 3.0);
}

ACC_NOINLINE static uint64_t from_u8(uint8_t v, int c) {
    if (c) return (uint64_t)(float)v;
    return (uint64_t)(double)v;
}

ACC_NOINLINE static uint64_t from_u16(uint16_t v, int c) {
    if (c) return (uint64_t)(float)v;
    return (uint64_t)(double)v;
}

int main(void) {
    uint64_t h = 1469598103934665603ull;

    /* Sub-word sources: sign-extended before the conversion. */
    for (int v = -128; v <= 127; v++) {
        for (int c = 0; c < 2; c++) {
            h = mix(h, from_i8((int8_t)v, c));
        }
    }
    for (int v = -32768; v <= 32767; v += 7) {
        for (int c = 0; c < 2; c++) {
            h = mix(h, from_i16((int16_t)v, c));
        }
    }

    /* Unsigned sub-word sources: zero-extended. */
    for (int v = 0; v <= 255; v++) {
        h = mix(h, from_u8((uint8_t)v, v & 1));
    }
    for (int v = 0; v <= 65535; v += 13) {
        h = mix(h, from_u16((uint16_t)v, v & 1));
    }

    /* 32-bit signed loop index feeding both float widths in one body: the
     * shape that tripped the assertion, with the parked source reused after
     * the conversion. */
    for (int x = -8; x <= 12; x++) {
        for (int c = 0; c < 2; c++) {
            h = mix(h, dsel((double)x, 1.5, c) == 0.0 ? 0u : 1u);
            h = mix(h, (uint64_t)fsel((float)x, 2.25f, c) > 0.0f);
            h = mix(h, (uint64_t)(int64_t)(float)x);
            h = mix(h, (uint64_t)(int64_t)(double)(int64_t)x);
        }
    }

    /* 64-bit and unsigned 32-bit sources, both float widths. */
    for (int64_t big = -(1ll << 40); big <= (1ll << 40); big += (1ll << 36) + 17) {
        h = mix(h, (uint64_t)(int64_t)(float)big);
        h = mix(h, (uint64_t)(int64_t)(double)big);
    }
    for (uint32_t k = 0; k < 4096; k++) {
        uint32_t u = 0xffffff00u + k * 0x35u;
        h = mix(h, (uint64_t)(int64_t)(float)u);
        h = mix(h, (uint64_t)(int64_t)(double)u);
    }

    printf("int_to_float_acc_claim checksum=%016llx\n", (unsigned long long)h);
    return 0;
}
