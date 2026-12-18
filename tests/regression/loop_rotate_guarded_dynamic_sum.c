/* A guarded trapping invariant + unsigned reduction.
 *
 * Rotating the loop must preserve the zero-trip path (where d may be zero),
 * but on the nonzero path the invariant quotient is computed once and the
 * repeated unsigned sum is exactly q * n modulo 2^32. The closed-form fold
 * must not speculate the division across the guard. UINT32_MAX trips makes
 * the runtime check sensitive to retaining the scalar loop.
 */
#include <stdint.h>

#if defined(__GNUC__) || defined(__clang__)
__attribute__((noinline))
#endif
static uint32_t guarded_sum(uint32_t n, uint32_t d) {
    uint32_t sum = 0;
    for (uint32_t i = 0; i < n; ++i)
        sum += 1000003u / d;
    return sum;
}

static int check(uint32_t n, uint32_t d) {
    if (n == 0)
        return guarded_sum(n, d) == 0 ? 0 : 1;
    if (d == 0)
        return 2; /* The test never invokes the undefined nonempty case. */
    const uint32_t q = 1000003u / d;
    const uint32_t expected = (uint32_t)((uint64_t)q * n);
    return guarded_sum(n, d) == expected ? 0 : 3;
}

int main(void) {
    static const uint32_t counts[] = {0, 1, 2, 3, 17, 4096, UINT32_MAX};
    static const uint32_t divisors[] = {0, 1, 7, 65521, UINT32_MAX};
    for (unsigned i = 0; i < sizeof(counts) / sizeof(counts[0]); ++i) {
        for (unsigned j = 0; j < sizeof(divisors) / sizeof(divisors[0]); ++j) {
            if (counts[i] != 0 && divisors[j] == 0)
                continue;
            int rc = check(counts[i], divisors[j]);
            if (rc != 0)
                return (int)(10 * i + j + rc);
        }
    }
    return 0;
}
