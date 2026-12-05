#include <stdint.h>
#include <stdio.h>

/*
 * Regression for i686 XMM map forwarding when %ebp is allocated as a data
 * register. The peephole's data_ebp_view intentionally substitutes a fake
 * base for analysis; emitted memory operands must retain the original base.
 */
typedef uint8_t v16u8 __attribute__((vector_size(16), may_alias));

__attribute__((noinline)) static void packed_or_factor(void *out,
                                                         const void *a,
                                                         const void *b,
                                                         const void *c) {
    const v16u8 A = *(const v16u8 *)a;
    const v16u8 B = *(const v16u8 *)b;
    const v16u8 C = *(const v16u8 *)c;
    *(v16u8 *)out = (A | B) & (A | C);
}

int main(void) {
    _Alignas(16) uint8_t a[16], b[16], c[16], out[16];
    uint64_t digest = UINT64_C(1469598103934665603);
    for (unsigned i = 0; i < 16; ++i) {
        a[i] = (uint8_t)(i + 1);
        b[i] = (uint8_t)(0x33 + i);
        c[i] = (uint8_t)(0x80 + i);
    }
    packed_or_factor(out, a, b, c);
    for (unsigned i = 0; i < 16; ++i) {
        const uint8_t expected = (uint8_t)((a[i] | b[i]) & (a[i] | c[i]));
        if (out[i] != expected) {
            fprintf(stderr, "packed_or_factor mismatch at lane %u\n", i);
            return 1;
        }
        digest = (digest * UINT64_C(0x100000001b3)) ^ out[i];
    }
    printf("%llu\n", (unsigned long long)digest);
    return 0;
}
