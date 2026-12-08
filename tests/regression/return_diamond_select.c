/* Regression fixture for return-diamond if-conversion
 * (src/passes/if_convert/return_diamond.rs).
 *
 *   if (c) return a;  return b;      ->  one select and one ret
 *
 * The fixture pins two things at run time, against GCC 16.2:
 *
 *  1. Every shape the converter ADMITS computes the same value on every input
 *     it is swept over: integer, unsigned, pointer, float and double returns,
 *     constant arms, arms that are a single-predecessor chain, and nested
 *     return diamonds.
 *  2. Every shape it must REFUSE keeps its guard: a division by zero, a load
 *     through a null pointer, a call and a store in an arm, a struct return
 *     through a hidden pointer, a 128-bit and a long double return.  Each of
 *     these would crash, or change an observable effect, if the arm were
 *     executed on the path the guard excludes.
 *
 * The inputs are swept exhaustively where the domain is small, so the checksum
 * covers both outcomes of every branch.  The program exits 0 on success and
 * prints a checksum that must match GCC.
 */
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

/* Each helper is noinline so its own body is the shape the gate inspects. */
#define RD_NOINLINE __attribute__((noinline))

static unsigned calls;
static unsigned stores;

/* utf8 continuation-byte shape: a signed compare, then a masked return. */
RD_NOINLINE static int utf8_tgt(uint8_t byte) {
    if ((int8_t)byte < -64) {
        return byte & 63;
    }
    return 0;
}

/* Constant arms: the diamond is a boolean. */
RD_NOINLINE static int above_five(int x) {
    if (x > 5) return 1;
    return 0;
}

/* Pointer arms: both returns are parameters. */
RD_NOINLINE static int *pick_ptr(int *a, int *b, int c) {
    if (c) return a;
    return b;
}

/* Double arms, one of them computed. */
RD_NOINLINE static double dsel(double a, double b, int c) {
    if (c) return a * 2.0;
    return b;
}

/* Float arms. */
RD_NOINLINE static float fsel(float a, float b, int c) {
    if (c) return a - b;
    return b;
}

/* 64-bit unsigned arms with a shift. */
RD_NOINLINE static uint64_t u64sel(uint64_t x, int c) {
    if (c) return (x >> 7) | 1u;
    return x;
}

/* A single-predecessor chain in the true arm: the arm is two blocks. */
RD_NOINLINE static int chain_arm(int x, int c) {
    if (c) {
        int t = x * 3;
        t += 1;
        return t;
    }
    return x;
}

/* Nested return diamond: the inner one converts, the outer keeps its shape. */
RD_NOINLINE static int nested(int a, int b, int x, int y, int z) {
    if (a) {
        if (b) return x;
        return y;
    }
    return z;
}

/* Division guarded by the same test: speculating it would trap on d == 0. */
RD_NOINLINE static int guarded_div(int n, int d) {
    if (d) return n / d;
    return 0;
}

/* Load guarded by a null test: speculating it would fault on p == NULL. */
RD_NOINLINE static int guarded_load(const int *p) {
    if (p) return *p;
    return -1;
}

/* A call in the arm: an observable effect, so the arm must not run unguarded. */
RD_NOINLINE static int bump(int x) {
    calls++;
    return x + 1;
}
RD_NOINLINE static int call_arm(int x, int c) {
    if (c) return bump(x);
    return 0;
}

/* A store in the arm: a side effect. */
RD_NOINLINE static int store_arm(int c) {
    if (c) {
        stores++;
        return 1;
    }
    return 0;
}

/* Struct return through a hidden pointer (sret): not a scalar return. */
struct big {
    long a, b, c;
};
RD_NOINLINE static struct big mk_big(int c) {
    struct big s = {1, 2, 3};
    struct big t = {0, 0, 0};
    if (c) return s;
    return t;
}

/* 128-bit return: refused (Select has no two-register form). */
RD_NOINLINE static __int128 i128sel(__int128 a, int c) {
    if (c) return a;
    return 0;
}

/* Long double return: refused (x87 80-bit). */
RD_NOINLINE static long double ldsel(long double x, int c) {
    if (c) return x * 2.0L;
    return 0.0L;
}

RD_NOINLINE static uint64_t mix(uint64_t h, uint64_t v) {
    h ^= v;
    h *= 0x100000001b3ull;
    return h;
}

int main(void) {
    uint64_t h = 1469598103934665603ull;
    int x_store[4] = {11, -7, 0, 42};
    int a = 5, b = 9;

    for (unsigned v = 0; v < 256; v++) {
        h = mix(h, (uint64_t)utf8_tgt((uint8_t)v));
    }
    for (int x = -8; x <= 12; x++) {
        h = mix(h, (uint64_t)above_five(x));
        h = mix(h, (uint64_t)chain_arm(x, x & 1));
        h = mix(h, (uint64_t)call_arm(x, x & 2));
        h = mix(h, (uint64_t)store_arm(x & 4));
        h = mix(h, (uint64_t)(int64_t)guarded_div(x * 7, x & 3));
        for (int c = 0; c < 2; c++) {
            h = mix(h, (uint64_t)*pick_ptr(&a, &b, c));
            h = mix(h, (uint64_t)u64sel((uint64_t)x * 0x9e3779b97f4a7c15ull, c));
            h = mix(h, dsel((double)x, 1.5, c) == 0.0 ? 0u : 1u);
            h = mix(h, (uint64_t)fsel((float)x, 2.25f, c) > 0.0f);
            for (int d = 0; d < 2; d++) {
                h = mix(h, (uint64_t)nested(c, d, x, x + 1, x + 2));
            }
        }
    }
    for (int i = 0; i < 4; i++) {
        h = mix(h, (uint64_t)(int64_t)guarded_load(&x_store[i]));
    }
    h = mix(h, (uint64_t)(int64_t)guarded_load(NULL));

    /* Scalar and aggregate returns whose arms are refused. */
    for (int c = 0; c < 2; c++) {
        struct big s = mk_big(c);
        h = mix(h, (uint64_t)s.a ^ (uint64_t)s.b ^ (uint64_t)s.c);
        __int128 w = i128sel(((__int128)1) << 70, c);
        h = mix(h, (uint64_t)(w >> 64) ^ (uint64_t)w);
        long double ld = ldsel(3.25L, c);
        h = mix(h, (uint64_t)(ld * 4.0L));
    }

    /* The effects counted: the guarded arms ran exactly on their paths. */
    h = mix(h, calls);
    h = mix(h, stores);

    printf("return_diamond_select checksum=%016llx calls=%u stores=%u\n",
           (unsigned long long)h, calls, stores);
    return 0;
}
