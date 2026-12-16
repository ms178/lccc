/* i686 XMM vector register homes: the shapes that regressed when
 * %xmm3..%xmm7 became a live vector pool.
 *
 * Every kernel here is one of the paths the pool opened:
 *
 *   fold_lower   a two-operand destructive chain (paddb, then pcmpgtb/pand/
 *                paddb) whose intermediate must NOT be computed in the
 *                register the loop's source still occupies -- computing
 *                `c + 0x20 + 0xa0` in %xmm4 gave `a0 a1 a2 ...` for
 *                `c += 32` on 'A'..'Z'.
 *   w_union      a mask union whose destination home can collide with the
 *                SECOND operand's home; loading the left operand into it
 *                first degrades `mask1 | mask2` to `mask1 | mask1`.
 *   dot_i32      a loop-carried reduction accumulator: the accumulator's
 *                home is initialized by a Copy from the all-zero vector, and
 *                the phi edge copies it back into the loop slot. Emitting
 *                nothing for either left the accumulator summing whatever
 *                the register last held (nondeterministic results).
 *
 * The program is its own oracle: each kernel is compared against a scalar
 * reimplementation written below, and the checksum is printed so the gate
 * can diff it against GCC 16.2.
 */
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>

#define N 1031 /* prime: covers a vector body plus every remainder */
#define SWEEP 40

static unsigned char usrc[N + SWEEP], udst[N + SWEEP], uref[N + SWEEP];
static uint16_t wsrc[N + SWEEP], wdst[N + SWEEP], wref[N + SWEEP];
static int32_t dot_a[N + SWEEP], dot_b[N + SWEEP];

/* ---- kernels ---------------------------------------------------------- */

__attribute__((noinline))
void fold_lower(unsigned char *restrict d, const unsigned char *restrict s, unsigned long n) {
    for (unsigned long i = 0; i < n; ++i) {
        unsigned char c = s[i];
        if (c >= 'A' && c <= 'Z') c += 32;
        d[i] = c;
    }
}

__attribute__((noinline))
void w_union(uint16_t *restrict d, const uint16_t *restrict s, unsigned long n) {
    for (unsigned long i = 0; i < n; ++i) {
        uint16_t c = s[i];
        d[i] = (uint16_t)(((c >= 256u && c <= 300u) || (c >= 512u && c <= 556u)) ? 1 : 0);
    }
}

/* Loop-carried vector accumulator with an escaping counter. */
__attribute__((noinline))
int32_t dot_i32(const int32_t *restrict a, const int32_t *restrict b, unsigned long n) {
    int32_t acc = 0;
    for (unsigned long i = 0; i < n; ++i) acc += a[i] * b[i];
    return acc;
}

/* ---- scalar references (the oracle) ----------------------------------- */

static void fold_lower_ref(unsigned char *d, const unsigned char *s, unsigned long n) {
    for (unsigned long i = 0; i < n; ++i) {
        unsigned char c = s[i];
        if (c >= 'A' && c <= 'Z') c += 32;
        d[i] = c;
    }
}

static void w_union_ref(uint16_t *d, const uint16_t *s, unsigned long n) {
    for (unsigned long i = 0; i < n; ++i) {
        uint16_t c = s[i];
        d[i] = (uint16_t)(((c >= 256u && c <= 300u) || (c >= 512u && c <= 556u)) ? 1 : 0);
    }
}

static int32_t dot_i32_ref(const int32_t *a, const int32_t *b, unsigned long n) {
    int32_t acc = 0;
    for (unsigned long i = 0; i < n; ++i) acc += a[i] * b[i];
    return acc;
}

/* ---- harness ---------------------------------------------------------- */

static unsigned long fails = 0;

static void check_fold_lower(void) {
    for (unsigned long n = 0; n <= N; n += 17) {
        for (unsigned long i = 0; i < n; ++i)
            usrc[i] = (unsigned char)((i % 3 == 0) ? ('A' + i % 26) : ('a' + i % 26));
        for (unsigned long i = 0; i < n; ++i) { udst[i] = 0xAA; uref[i] = 0xAA; }
        fold_lower(udst, usrc, n);
        fold_lower_ref(uref, usrc, n);
        for (unsigned long i = 0; i < n; ++i) {
            if (udst[i] != uref[i]) {
                printf("FAIL fold_lower n=%lu i=%lu src=%02x got=%02x want=%02x\n",
                       n, i, usrc[i], udst[i], uref[i]);
                if (++fails > 8) exit(1);
                break;
            }
        }
    }
}

static void check_w_union(void) {
    for (unsigned long n = 0; n <= N; n += 23) {
        for (unsigned long i = 0; i < n; ++i)
            wsrc[i] = (uint16_t)(250u + (i * 37u) % 400u);
        for (unsigned long i = 0; i < n; ++i) { wdst[i] = 0xEEEE; wref[i] = 0xEEEE; }
        w_union(wdst, wsrc, n);
        w_union_ref(wref, wsrc, n);
        for (unsigned long i = 0; i < n; ++i) {
            if (wdst[i] != wref[i]) {
                printf("FAIL w_union n=%lu i=%lu src=%u got=%u want=%u\n",
                       n, i, (unsigned)wsrc[i], (unsigned)wdst[i], (unsigned)wref[i]);
                if (++fails > 8) exit(1);
                break;
            }
        }
    }
}

static void check_dot_i32(void) {
    /* Many short trip counts so the vector body, the remainder loop and the
     * empty loop are all exercised, and the accumulator is re-zeroed for
     * each -- the path that produced a nondeterministic answer. */
    for (unsigned long n = 0; n <= 128; n += 3) {
        for (unsigned long i = 0; i < n; ++i) {
            dot_a[i] = (int32_t)(i * 3) - 17;
            dot_b[i] = (int32_t)(i * 5) + 2;
        }
        int32_t got = dot_i32(dot_a, dot_b, n);
        int32_t want = dot_i32_ref(dot_a, dot_b, n);
        if (got != want) {
            printf("FAIL dot_i32 n=%lu got=%d want=%d\n", n, got, want);
            if (++fails > 8) exit(1);
        }
    }
    int32_t got = dot_i32(dot_a, dot_b, N);
    int32_t want = dot_i32_ref(dot_a, dot_b, N);
    if (got != want) {
        printf("FAIL dot_i32 N got=%d want=%d\n", got, want);
        ++fails;
    }
}

int main(void) {
    check_fold_lower();
    check_w_union();
    check_dot_i32();

    /* Fold the whole buffers into one checksum the gate compares across
     * compilers: it depends on every byte the kernels produced, including
     * the ones written by the vector bodies rather than the remainders. */
    unsigned long long h = 1469598103934665603ull;
    for (unsigned long i = 0; i < N; ++i) {
        h ^= (unsigned long long)udst[i];
        h *= 1099511628211ull;
        h ^= (unsigned long long)(wdst[i] & 0xffffu);
        h *= 1099511628211ull;
    }
    for (unsigned long i = 0; i <= 128; i += 3)
        h = h * 131 + (unsigned long long)(unsigned)dot_i32(dot_a, dot_b, i);

    printf("checksum=%016llx failures=%lu\n", h, fails);
    return fails ? 1 : 0;
}
