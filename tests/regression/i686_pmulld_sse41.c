/* i686 four-lane int32 product: SSE4.1 `pmulld` vs the SSE2 reconstruction.
 *
 * `VecMulI32x4` has two lowerings on i686:
 *
 *   SSE4.1 present : `pmulld` -- one instruction, the exact answer.
 *   SSE2 only      : `pmuludq` x2 + `pshufd` x3 + `shufps` -- six instructions
 *                    reconstructing the same four low halves (`shufps` gathers
 *                    the four low dwords of the two products, then one
 *                    `pshufd` puts them back in lane order).
 *
 * The SSE2 sequence is only *sound* because a C int32 multiply keeps the low
 * 32 bits of each lane's product and `pmuludq` gives unsigned 32x32 -> 64,
 * whose low half is the same bits for signed and unsigned operands. Both
 * lowerings must therefore agree with a scalar reference computed with
 * `(int)((unsigned)a * (unsigned)b)` -- unsigned to dodge the C UB that a
 * signed multiply overflowing int32 would otherwise have.
 *
 * The inputs are chosen for the places the two lowerings could diverge, not
 * for round numbers:
 *   - -1 and INT32_MIN, where the product's sign bit is set;
 *   - 46341, the first value whose square exceeds INT32_MAX (so the high half
 *     of the 64-bit product is non-zero and the low-dword selection matters);
 *   - 65536 / 65535, the 16-bit boundaries;
 *   - 0xDEADBEEF, an arbitrary bit pattern with the top bit set.
 *
 * Every lane is compared, so a lowering that got lane 0 right and lane 1
 * wrong (the classic `pmuludq` high-half-in-the-odd-dword bug) fails here.
 *
 * Output is a checksum plus a pass/fail count; `check_i686_pmulld_sse41.py`
 * builds this file with several -m flags and requires an identical, zero
 * failure count from each, then diffs the compiled lane results against GCC.
 */
#include <stdio.h>

typedef int v4si __attribute__((vector_size(16)));

static int ref_mul(int a, int b) { return (int)((unsigned)a * (unsigned)b); }

int main(void) {
    /* Boundary values that stress the low-32-bits-of-a-64-bit-product
     * property the SSE2 reconstruction depends on. */
    static const int vals[] = {
        0,          1,          -1,        2,          -2,
        46341,      -46341,     65535,     65536,      -65536,
        0x7FFFFFFF, (int)0x80000000, (int)0xDEADBEEF, 12345, -99999,
    };
    const int n = (int)(sizeof vals / sizeof vals[0]);

    unsigned checksum = 0;
    int bad = 0;
    int bad_lane = -1;

    for (int i = 0; i < n; i++) {
        for (int j = 0; j < n; j++) {
            /* Four lanes covering: distinct operands, a square, and the
             * negation of one operand (sign flip in the second factor). */
            v4si a = {vals[i], vals[j], vals[i], vals[j]};
            v4si b = {vals[j], -vals[i], vals[i], vals[j]};
            v4si c = a * b;

            int expect[4] = {
                ref_mul(vals[i], vals[j]),
                ref_mul(vals[j], -vals[i]),
                ref_mul(vals[i], vals[i]),
                ref_mul(vals[j], vals[j]),
            };

            for (int k = 0; k < 4; k++) {
                if (c[k] != expect[k]) {
                    if (bad == 0) {
                        bad_lane = k;
                        printf("first mismatch: lane %d a=%d b=%d got=%d want=%d\n",
                               k, k == 1 ? vals[j] : vals[i],
                               k == 1 ? -vals[i] : (k == 2 ? vals[i] : vals[j]),
                               c[k], expect[k]);
                    }
                    bad++;
                }
                checksum = checksum * 31u + (unsigned)c[k];
            }
        }
    }

    printf("lanes=%d bad=%d first_bad_lane=%d checksum=%08x\n",
           n * n * 4, bad, bad_lane, checksum);
    return bad != 0;
}
