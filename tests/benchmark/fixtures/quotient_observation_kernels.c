/* Isolated expressions and streaming consumers of LLVM #238952/#244101.
 * One case per object keeps unrelated function layout out of the comparison.
 */
#include <stddef.h>
#include <stdint.h>

static uint64_t expression(uint64_t x, uint64_t y) {
#if BENCH_CASE == 0
    return x / ((uint64_t)(uint32_t)y | 1) > 1;
#elif BENCH_CASE == 1
    return x / (y | 1) >= 2;
#elif BENCH_CASE == 2
    (void)x;
    uint32_t p = 2u << ((unsigned)y & 31);
    return p | (0u - p);
#elif BENCH_CASE == 4
    return x / (((uint64_t)(uint32_t)y & ~UINT64_C(1)) | 2) > 1;
#elif BENCH_CASE == 5
    return x / ((y & ~UINT64_C(1)) | 2) >= 2;
#else
    return (x + y) ^ UINT64_C(0xa071cd381b293e46);
#endif
}

#if BATCH_MODE
__attribute__((noinline, aligned(64)))
void kernel(const uint64_t *x, const uint64_t *y, uint64_t *out, size_t n) {
    for (size_t i = 0; i < n; ++i) out[i] = expression(x[i], y[i]);
}
#else
__attribute__((noinline, aligned(64)))
uint64_t kernel(uint64_t x, uint64_t y) {
    return expression(x, y);
}
#endif
