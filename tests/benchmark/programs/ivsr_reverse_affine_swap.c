/* In-place reversal with a DOUBLE-USE reverse index.
 *
 * `p[n - 1 - i]` is spelled twice, so the front end's CSE leaves one
 * subtraction plus a COPY of it behind.  That copy is dead, and a dead copy
 * must not keep the narrow subtraction live: the reverse-affine IVSR arm
 * then replaces the per-iteration 32-bit subtract plus sign extension with
 * a descending 64-bit recurrence.
 *
 * The loop body goes from 21 instructions to 20, and the address chain
 * shortens from three dependent operations
 *
 *     movl %edx, %r10d ; subl %r9d, %r10d ; movslq %r10d, %r10
 *
 * to one
 *
 *     movslq %edx, %r9   (hoisted, loop invariant) ; ... ; subq $1, %r9
 *
 * The array is one 4 KiB buffer, so the reversal stays cache resident and
 * the measured loop is the one the transform rewrites, not memory traffic.
 * The counter `n` is read from a global so the anchor `n - 1` stays a
 * loop-invariant VALUE rather than a folded constant (the reverse-affine
 * matcher needs a value anchor).  The checksum is printed so a miscompile
 * shows up as a changed line, not just a changed exit status.
 */
#include <stdio.h>

#ifndef ARRAY_N
#define ARRAY_N 1024
#endif
#ifndef REPS
#define REPS 100000
#endif

static int a[ARRAY_N];
static int b[ARRAY_N];
static int nn = ARRAY_N;

__attribute__((noinline)) static void reverse(int *p, int n)
{
    int i;
    for (i = 0; i < n / 2; i++) {
        int t = p[i];
        p[i] = p[n - 1 - i];
        p[n - 1 - i] = t;
    }
}

int main(void)
{
    unsigned long long h = 0;
    int i, r;

    for (i = 0; i < ARRAY_N; i++) {
        a[i] = i * 7 + 1;
        b[i] = a[i];
    }
    for (r = 0; r < REPS; r++) {
        reverse(a, nn);
        reverse(b, nn);
    }
    for (i = 0; i < ARRAY_N; i++)
        h = h * 1000003ULL + (unsigned)a[i] + (unsigned)b[i];
    printf("%llu\n", h);
    return 0;
}
