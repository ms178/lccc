/* `%rbp` as a value register.
 *
 * With the frame pointer omitted the allocator hands out `%rbp` as the
 * sixth callee-saved register.  Which value gets it is the allocator's
 * order, so every lowering has to treat it like the other five:
 *
 *  - a pointer homed in it is dereferenced through `disp(%rbp)`, which is
 *    memory behind a pointer and not a frame slot (`many_pointers`);
 *  - the result of a comparison homed in it is made in `%bpl`
 *    (`count_carries`, the shape of lib_count_n in carry_chain_adders.c);
 *  - a counter homed in it in a leaf that leaves `%r11` free moves there
 *    and the save goes (`limb_add`, the shape of hdr_addn);
 *  - with a frame pointer (a variable-length array) it is none of these
 *    (`with_frame_pointer`).
 *
 * The output is compared with the reference compiler's. */
#include <stdio.h>

typedef unsigned long long u64;

#define NOINLINE __attribute__((noinline))

static long calls;
NOINLINE static void ext(void) { calls++; }

/* Six pointers and a sum live across calls: more values than the five
 * other callee-saved registers hold. */
NOINLINE static long many_pointers(long *a, long *b, long *c, long *d, long *e, long *f, long n)
{
    long s = 0;
    for (long i = 0; i < n; i++) {
        ext();
        a[1] = i;
        b[1] = i + 1;
        c[1] = i + 2;
        d[1] = i + 3;
        e[1] = i + 4;
        f[1] = i + 5;
        ext();
        s += a[0] + b[0] + c[0] + d[0] + e[0] + f[0];
        a[0] += 1;
        b[0] += 2;
        c[0] += 3;
        d[0] += 4;
        e[0] += 5;
        f[0] += 6;
    }
    return s;
}

/* Two comparison results and five other values in a leaf loop. */
NOINLINE static u64 count_carries(u64 *r, const u64 *a, const u64 *b, const u64 *w, long n)
{
    u64 c = 0;
    for (long i = 0; i < n; i++) {
        u64 s = a[i] + b[i];
        u64 t = s + w[i];
        r[i] = t ^ c;
        c = (s < a[i]) + (t < s);
    }
    return c;
}

/* A limb loop: the carry, the index, the count and three pointers. */
NOINLINE static unsigned limb_add(u64 *r, const u64 *a, const u64 *b, long n)
{
    unsigned c = 0;
    for (long i = 0; i < n; i++) {
        u64 s = a[i] + c;
        unsigned c1 = s < a[i];
        u64 t = s + b[i];
        unsigned c2 = t < s;
        r[i] = t;
        c = c1 | c2;
    }
    return c;
}

/* Every comparison of a pair, kept in registers until the end. */
NOINLINE static unsigned all_predicates(long x, long y, u64 p, u64 q)
{
    unsigned lt = x < y, le = x <= y, gt = x > y, ge = x >= y;
    unsigned eq = x == y, ne = x != y;
    unsigned b = p < q, be = p <= q, a = p > q, ae = p >= q;
    ext();
    return lt | le << 1 | gt << 2 | ge << 3 | eq << 4 | ne << 5 | b << 6 | be << 7 | a << 8 | ae << 9;
}

/* A variable-length array: `%rbp` is the frame pointer here. */
NOINLINE static long with_frame_pointer(long *a, long *b, long *c, long *d, long *e, long *f, long n)
{
    long v[n];
    long s = 0;
    for (long i = 0; i < n; i++)
        v[i] = a[i & 1] + b[i & 1] + c[i & 1];
    ext();
    for (long i = 0; i < n; i++)
        s += v[i] * (d[i & 1] + e[i & 1] + f[i & 1]);
    return s;
}

int main(void)
{
    long a[2] = {1, 0}, b[2] = {2, 0}, c[2] = {3, 0};
    long d[2] = {4, 0}, e[2] = {5, 0}, f[2] = {6, 0};
    long s = many_pointers(a, b, c, d, e, f, 5);
    printf("many_pointers %ld %ld | %ld %ld %ld %ld %ld %ld | %ld %ld %ld %ld %ld %ld\n", s, calls,
           a[0], b[0], c[0], d[0], e[0], f[0], a[1], b[1], c[1], d[1], e[1], f[1]);

    u64 x[6] = {~0ull, 1, ~0ull, 0, 0x8000000000000000ull, 7};
    u64 y[6] = {1, ~0ull, ~0ull, 0, 0x8000000000000000ull, 9};
    u64 w[6] = {~0ull, ~0ull, 2, 0, 1, ~0ull};
    u64 r[6];
    for (long n = 0; n <= 6; n++) {
        u64 cc = count_carries(r, x, y, w, n);
        printf("count_carries %ld: %llu", n, cc);
        for (long i = 0; i < n; i++)
            printf(" %llx", r[i]);
        printf("\n");
        unsigned lc = limb_add(r, x, y, n);
        printf("limb_add %ld: %u", n, lc);
        for (long i = 0; i < n; i++)
            printf(" %llx", r[i]);
        printf("\n");
    }

    static const long pairs[][2] = {{0, 0}, {1, 2}, {2, 1}, {-1, 1}, {1, -1}, {-5, -5}};
    for (unsigned i = 0; i < sizeof pairs / sizeof pairs[0]; i++)
        printf("all_predicates %ld %ld: %03x\n", pairs[i][0], pairs[i][1],
               all_predicates(pairs[i][0], pairs[i][1], (u64)pairs[i][0], (u64)pairs[i][1]));

    s = with_frame_pointer(a, b, c, d, e, f, 7);
    printf("with_frame_pointer %ld %ld\n", s, calls);
    return 0;
}
