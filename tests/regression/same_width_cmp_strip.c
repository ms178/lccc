/* Same-width integer reinterpretation under a compare: a correctness oracle.
 *
 * `(int8_t)b < -64` on a byte `b` compares the same bits whichever signedness
 * the compare reads. This fixture pins every predicate's answer on every bit
 * pattern, with the constant on either side of the operator, and when the cast
 * is ALSO read elsewhere (so it stays live). The checksum covers all 256 byte
 * values, the 16-bit and 64-bit same-width cases, and both orientations of the
 * operator. GCC 16.2 and Clang 23.1.7 must print the same checksum at -O0 and
 * -O2, and lccc must match them.
 *
 * It does NOT assert a code shape: a same-width cast may be deleted only when
 * the sign bit is provably clear (scripts/check_same_width_cast_range.py), so a
 * compare of an unproven byte keeps its movsbl. */
#include <stdint.h>
#include <stdio.h>

#define NOINLINE __attribute__((noinline))

NOINLINE static uint32_t s8_preds(uint8_t b) {
    int8_t s = (int8_t)b;
    uint32_t r = 0;
    r |= (uint32_t)(s < -64) << 0;
    r |= (uint32_t)(s <= -64) << 1;
    r |= (uint32_t)(s > -64) << 2;
    r |= (uint32_t)(s >= -64) << 3;
    r |= (uint32_t)(s == -64) << 4;
    r |= (uint32_t)(s != -64) << 5;
    /* constant on the left: -64 > s is s < -64 */
    r |= (uint32_t)(-64 > s) << 6;
    r |= (uint32_t)(-1 >= s) << 7;
    return r;
}

NOINLINE static uint32_t u8_preds(uint8_t b) {
    /* Unsigned compares of a sign-reinterpreted byte: (uint8_t)(int8_t)... */
    uint8_t u = (uint8_t)(int8_t)b;
    uint32_t r = 0;
    r |= (uint32_t)(u < 0xC0u) << 0;
    r |= (uint32_t)(u >= 0x80u) << 1;
    r |= (uint32_t)(u == 0x80u) << 2;
    r |= (uint32_t)(0x7Fu < u) << 3;
    return r;
}

/* The cast stays live: it is read by the compare AND by the returned value. */
NOINLINE static int64_t live_cast(uint8_t b) {
    int8_t s = (int8_t)b;
    int64_t t = s;
    return (s < -64 ? 1 : 0) + (int64_t)s * 3 + t;
}

NOINLINE static uint32_t s16_preds(uint16_t h) {
    int16_t s = (int16_t)h;
    uint32_t r = 0;
    r |= (uint32_t)(s < -20000) << 0;
    r |= (uint32_t)(s >= 12345) << 1;
    r |= (uint32_t)(-1 == s) << 2;
    return r;
}

NOINLINE static uint32_t s64_preds(uint64_t v) {
    int64_t s = (int64_t)v;
    uint32_t r = 0;
    r |= (uint32_t)(s < -(1LL << 40)) << 0;
    r |= (uint32_t)(s > 0) << 1;
    return r;
}

static uint64_t mix(uint64_t h, uint64_t v) {
    h ^= v + 0x9e3779b97f4a7c15ull + (h << 6) + (h >> 2);
    return h;
}

int main(void) {
    uint64_t h = 0xcbf29ce484222325ull;
    for (unsigned b = 0; b < 256; b++) {
        h = mix(h, s8_preds((uint8_t)b));
        h = mix(h, u8_preds((uint8_t)b));
        h = mix(h, (uint64_t)live_cast((uint8_t)b));
    }
    /* Sixteen-bit and sixty-four-bit patterns at the edges and a stride. */
    for (unsigned k = 0; k < 65536; k += 257) {
        h = mix(h, s16_preds((uint16_t)k));
    }
    static const uint64_t edges[] = {
        0ull, 1ull, 0x7fffffffffffffffull, 0x8000000000000000ull,
        0xffffffffffffffffull, 0xffffff0000000000ull, 0x000000ff00000000ull,
    };
    for (unsigned i = 0; i < sizeof edges / sizeof edges[0]; i++) {
        h = mix(h, s64_preds(edges[i]));
    }
    printf("same_width_cmp_strip checksum=%016llx\n", (unsigned long long)h);
    return 0;
}
