/* LLVM 244101: bounded one-hot OR algebra. Reports 238695 and 245520
 * remain value/refusal controls: scalar pricing rejected their rewrites.
 * No undefined shifts, signed overflow, target intrinsics or widened accesses.
 * The deliberately simple bit-by-bit oracle is independent of the rewrite.
 */
#include <stdint.h>

#define NOINLINE __attribute__((noinline))

NOINLINE uint32_t extract32(uint32_t x, uint32_t mask, unsigned n) {
    n &= 31;
    return (x & (mask << n)) >> n;
}
NOINLINE uint64_t extract64(uint64_t x, uint64_t mask, unsigned n) {
    n &= 63;
    return ((mask << n) & x) >> n;
}
NOINLINE uint32_t one_or32(unsigned n) {
    uint32_t p = 2u << (n & 31);
    return p | (0u - p);
}
NOINLINE uint64_t one_xor64(unsigned n) {
    uint64_t p = UINT64_C(1) << (n & 63);
    return (UINT64_C(0) - p) ^ p;
}
NOINLINE uint64_t high_or64(unsigned n) {
    uint64_t p = UINT64_C(0x8000000000000000) << (n & 63);
    return p | (UINT64_C(0) - p);
}
NOINLINE uint32_t shared32(uint32_t x, unsigned n, uint32_t *other) {
    n &= 31;
    uint32_t mask = 3u << n;
    uint32_t field = x & mask;
    *other = field ^ mask;
    return field >> n;
}
NOINLINE uint64_t multi_bit64(unsigned n) {
    uint64_t p = UINT64_C(3) << (n & 63);
    return p | (UINT64_C(0) - p);
}
NOINLINE uint32_t different_counts(uint32_t x, unsigned n, unsigned m) {
    return (x & (3u << (n & 31))) >> (m & 31);
}
NOINLINE uint32_t arithmetic_extract(uint32_t x, unsigned n) {
    n &= 31;
    int32_t v = (int32_t)(x & (3u << n));
    return (uint32_t)(v >> n);
}

static NOINLINE uint64_t reference(uint64_t x, uint64_t mask,
                                   unsigned n, unsigned width) {
    uint64_t answer = 0;
    for (unsigned bit = 0; bit < width - n; ++bit) {
        if (((mask >> bit) & 1) && ((x >> (bit + n)) & 1)) {
            answer |= UINT64_C(1) << bit;
        }
    }
    return answer;
}

static uint64_t rng = UINT64_C(0xf3b720859c164eda);
static uint64_t random_word(void) {
    rng ^= rng << 13;
    rng ^= rng >> 7;
    rng ^= rng << 17;
    return rng;
}

int main(void) {
    static const uint64_t masks[] = {
        0, 1, 3, 5, 0x81, UINT64_C(0xdeadbeefcafe1234), UINT64_MAX
    };
    static const uint64_t edges[] = {
        0, 1, 2, 3, 255, 256, UINT32_MAX, UINT64_C(0x100000000),
        UINT64_C(0x7fffffffffffffff), UINT64_C(0x8000000000000000), UINT64_MAX
    };
    for (unsigned n = 0; n < 64; ++n) {
        uint64_t p64 = UINT64_C(1) << n;
        uint64_t hi = n ? 0 : UINT64_C(0x8000000000000000);
        if (one_xor64(n) != (p64 ^ (UINT64_C(0) - p64))) return 1;
        if (high_or64(n) != hi) return 2;
        uint64_t multi = UINT64_C(3) << n;
        if (multi_bit64(n) != (multi | (UINT64_C(0) - multi))) return 3;
        if (n < 32) {
            uint32_t p32 = 2u << n;
            if (one_or32(n) != (p32 | (0u - p32))) return 4;
        }
        for (unsigned j = 0; j < sizeof masks / sizeof masks[0]; ++j) {
            for (unsigned i = 0; i < 128; ++i) {
                uint64_t x = i < sizeof edges / sizeof edges[0] ? edges[i] : random_word();
                if (extract64(x, masks[j], n) != reference(x, masks[j], n, 64)) return 5;
                if (n < 32) {
                    uint32_t y = (uint32_t)x, mask = (uint32_t)masks[j];
                    if (extract32(y, mask, n) != reference(y, mask, n, 32)) return 6;
                    uint32_t other = 0;
                    if (shared32(y, n, &other) != reference(y, 3, n, 32)) return 7;
                    if (other != ((y & (3u << n)) ^ (3u << n))) return 8;
                    unsigned m = (n + 13) & 31;
                    if (different_counts(y, n, m) != ((y & (3u << n)) >> m)) return 9;
                    uint32_t v = y & (3u << n), signed_answer = v >> n;
                    if (n && (v >> 31)) signed_answer |= UINT32_MAX << (32 - n);
                    if (arithmetic_extract(y, n) != signed_answer) return 10;
                }
            }
        }
    }
    /* Exhaust the narrow input domain across every legal 32-bit count. */
    for (unsigned x = 0; x < 65536; ++x) {
        for (unsigned n = 0; n < 32; ++n) {
            if (extract32(x, 3, n) != reference(x, 3, n, 32)) return 11;
        }
    }
    return 0;
}
