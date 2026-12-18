/* Guard-dependent invariant division: the loop is skipped when count is zero,
 * so the divide is not legal to hoist to the ordinary preheader.  Loop
 * rotation creates a once-per-executed-loop guarded preheader, where the
 * denominator is known to be safe for this workload.  This benchmark isolates
 * that runtime benefit and is automatically picked up by bench_kernels.py. */
#include <stdint.h>
#include "bench.h"

static int divisor;
static unsigned bound;

void bench_setup(void) {
    divisor = 7;
    bound = 4096;
}

unsigned long long bench_run(void) {
    unsigned sum = 0;
    for (unsigned i = 0; i < bound; ++i) {
        /* Unknown to the compiler at compile time, loop-invariant at runtime.
         * Division is intentionally observable through repeated accumulation. */
        sum += 1000003u / (unsigned)divisor;
    }
    return sum;
}
