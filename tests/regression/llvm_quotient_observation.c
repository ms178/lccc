/* LLVM #238952: observe a private unsigned quotient at power-of-two bounds.
 * The oracle multiplies only after a checked bound. It never divides and
 * cannot accidentally exercise the rewrite being checked.
 */
#include <stdint.h>

#define NOINLINE __attribute__((noinline))

NOINLINE uint64_t quotient_ge2(uint64_t x, uint64_t y) {
    return x / (y | 1) >= 2;
}
NOINLINE uint64_t quotient_gt7(uint64_t x, uint64_t y) {
    return x / (y | 1) > 7;
}
NOINLINE uint64_t quotient_lt4(uint64_t x, uint64_t y) {
    return x / (y | 1) < 4;
}
NOINLINE uint64_t quotient_le15(uint64_t x, uint64_t y) {
    return x / (y | 1) <= 15;
}
NOINLINE uint32_t quotient32(uint32_t x, uint32_t y) {
    return 1 < x / (y | 1u);
}
NOINLINE uint64_t quotient_high(uint64_t x, uint64_t y) {
    return x / (y | 1) >= UINT64_C(0x8000000000000000);
}
NOINLINE uint64_t quotient_shared(uint64_t x, uint64_t y, uint64_t *out) {
    uint64_t q = x / (y | 1);
    *out = q;
    return q >= 2;
}
NOINLINE uint64_t quotient_unknown(uint64_t x, uint64_t y) {
    return x / y >= 2;
}
NOINLINE uint64_t quotient_nonpower(uint64_t x, uint64_t y) {
    return x / (y | 1) >= 3;
}
NOINLINE uint64_t quotient_signed(int32_t x, int32_t y) {
    /* Neither negation nor signed division overflow is needed for this test. */
    return (int64_t)x / ((int64_t)y | 1) >= 2;
}

static NOINLINE int at_least(uint64_t x, uint64_t y, uint64_t n) {
    uint64_t product;
    if (__builtin_mul_overflow(y, n, &product)) return 0;
    return x >= product;
}

static int check(uint64_t x, uint64_t y) {
    uint64_t divisor = y | 1, q = 0;
    int twice = at_least(x, divisor, 2);
    if (quotient_ge2(x, y) != (uint64_t)twice) return 1;
    if (quotient_gt7(x, y) != (uint64_t)at_least(x, divisor, 8)) return 2;
    if (quotient_lt4(x, y) != (uint64_t)!at_least(x, divisor, 4)) return 3;
    if (quotient_le15(x, y) != (uint64_t)!at_least(x, divisor, 16)) return 4;
    if (quotient32((uint32_t)x, (uint32_t)y) !=
        (uint32_t)at_least((uint32_t)x, (uint32_t)y | 1u, 2)) return 5;
    if (quotient_high(x, y) !=
        (uint64_t)at_least(x, divisor, UINT64_C(0x8000000000000000))) return 6;
    if (quotient_unknown(x, divisor) != (uint64_t)twice) return 7;
    if (quotient_nonpower(x, y) != (uint64_t)at_least(x, divisor, 3)) return 8;
    if (quotient_shared(x, y, &q) != (uint64_t)twice) return 9;
    if (q != x / divisor) return 10;
    int64_t a = (int32_t)x, b = (int64_t)(int32_t)y | 1;
    /* Signed x/y >= 2 means same signs and |x| >= 2*|y|. */
    uint64_t ax = (uint64_t)(a < 0 ? -a : a);
    uint64_t by = (uint64_t)(b < 0 ? -b : b);
    int signed_expected = (a < 0) == (b < 0) && ax >= by * 2;
    if (quotient_signed((int32_t)x, (int32_t)y) != (uint64_t)signed_expected) return 11;
    return 0;
}

int main(void) {
    static const uint64_t edges[] = {
        0, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 255, 256, 65535, 65536,
        UINT32_MAX, UINT64_C(0x100000000), UINT64_C(0x7fffffffffffffff),
        UINT64_C(0x8000000000000000), UINT64_MAX - 1, UINT64_MAX
    };
    for (unsigned i = 0; i < sizeof edges / sizeof edges[0]; ++i) {
        for (unsigned j = 0; j < sizeof edges / sizeof edges[0]; ++j) {
            int result = check(edges[i], edges[j]);
            if (result) return result;
        }
    }
    for (unsigned x = 0; x < 256; ++x) {
        for (unsigned y = 0; y < 256; ++y) {
            int result = check(x, y);
            if (result) return result;
        }
    }
    uint64_t state = UINT64_C(0xb3f751289e4a60cd);
    for (unsigned i = 0; i < 16384; ++i) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        uint64_t x = state;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        int result = check(x, state);
        if (result) return result;
    }
    return 0;
}
