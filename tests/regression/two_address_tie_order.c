/* Commutative operations in both spellings.
 *
 * x86 computes `d = a op b` in place of one of the operands, and which one
 * used to follow the way the expression was written.  The compiler now
 * exchanges the operands of `+ * & | ^` so that the result overwrites the
 * operand that is not read again (src/passes/tie_order.rs).  Exchanging the
 * operands of a commutative operation changes no value, and this file is
 * the proof by exhaustion over the shapes the pass tells apart:
 *
 *   - the left operand read again, the right one dying, and the reverse;
 *   - both dying, one of them on a loop's recurrence;
 *   - a carried value read once, twice, and after the loop;
 *   - an operand that is the address of a local, or a load;
 *   - integer and floating point, 32 and 64 bits, 128-bit integers;
 *   - values that live across a call, a branch, a second loop.
 *
 * Floating-point inputs are small dyadic numbers and the loops are short,
 * so no operation rounds: a compiler that contracts `a * b + c` and one
 * that does not print the same, and the output is compared with the
 * reference compiler's at every option set of the variants.  (Signed zeros
 * and infinities are in; NaNs are not -- which of two NaN payloads an
 * addition returns is the one thing operand order does change, and C does
 * not say.)  check_two_address_tie_order.py checks the code. */
#include <stdio.h>

#define NOINLINE __attribute__((noinline))

static const double X[16] = {3, -1, 4, 1, -5, 9, 2, -6, 5, 3, -5, 8, 9, -7, 9, 3};
static const double Y[16] = {2, 7, -1, 8, 2, -8, 1, 8, -2, 8, 4, -5, 9, 0, 4, 5};
static const float XF[16] = {3, -1, 4, 1, -5, 9, 2, -6, 5, 3, -5, 8, 9, -7, 9, 3};
static const unsigned U[16] = {0x9e3779b9u, 0x7f4a7c15u, 0xf39cc060u, 0x5cedc834u,
                               0x1082276bu, 0xf3a95f02u, 0x65363604u, 0x6c078965u,
                               0x00000001u, 0xffffffffu, 0x80000000u, 0x7fffffffu,
                               0x0f0f0f0fu, 0x12345678u, 0xdeadbeefu, 0x00c0ffeeu};
static const unsigned long long W[8] = {0x9e3779b97f4a7c15ull, 0xf39cc0605cedc834ull,
                                        0x1082276bf3a95f02ull, 0x6536360465363604ull,
                                        1ull, ~0ull, 0x8000000000000000ull, 0x0123456789abcdefull};

static long probes;
NOINLINE static void probe(void) { probes++; }

/* ── straight-line: which operand is read again ──────────────────────────── */

NOINLINE double left_lives(double a, double b, double c) { return (a + b * c) * a; }
NOINLINE double right_lives(double a, double b, double c) { return (b * c + a) * a; }
NOINLINE double both_live(double a, double b, double c) { double t = b * c; return (a + t) * (a * t); }
NOINLINE double chain(double a, double b, double c, double d) { return a + (b + (c + d * a)); }
NOINLINE float left_lives_f(float a, float b, float c) { return (a + b * c) * a; }
NOINLINE double zeros(double a, double b) { return (a + b) + (b * a + a); }

NOINLINE unsigned and_left(unsigned a, unsigned b, unsigned c) { return (a & (b * c)) ^ a; }
NOINLINE unsigned and_right(unsigned a, unsigned b, unsigned c) { return ((b * c) & a) ^ a; }
NOINLINE unsigned long or_add(unsigned long a, unsigned long b, unsigned long c)
{
    return (a | (b >> 3)) + (a ^ c);
}
NOINLINE unsigned long long mul_left(unsigned long long a, unsigned long long b)
{
    return (a * (b + 5)) ^ (a * 3);
}
#ifdef __SIZEOF_INT128__
NOINLINE __int128 wide(__int128 a, __int128 b) { return (a + b * 3) * a + (a ^ (b | 1)); }
#endif

/* The left operand is the address of a local; the right one dies. */
NOINLINE unsigned long address_left(unsigned long a, unsigned long b)
{
    unsigned long local[4] = {a, b, a ^ b, a + b};
    unsigned long p = (unsigned long)&local[1];
    unsigned long q = (p ^ (a * 0)) - p; /* 0: the address cancels */
    return q + local[2] + (((unsigned long)local & 0) | (a & b));
}

/* The right operand is a load. */
NOINLINE double load_right(double a, const double *p) { return (a * p[1] + a) + p[0] * a; }
NOINLINE unsigned load_right_i(unsigned a, const unsigned *p) { return ((a & p[1]) | a) ^ (p[0] * a); }

/* A value across a call. */
NOINLINE double across_call(double a, double b)
{
    double t = a * b;
    probe();
    return (a + t) * b + t;
}

/* ── recurrences, carried operand on the right ───────────────────────────── */

NOINLINE double ema(const double *x, const double *y, int n, double a)
{
    double s = 1;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] + s * a;
    return s;
}

NOINLINE double ema_both(const double *x, const double *y, int n, double a)
{
    double s = 1;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] + a * s;
    return s;
}

NOINLINE double affine(const double *x, int n, double a)
{
    double s = 2;
    for (int i = 0; i < n; i++)
        s = a * s + x[i];
    return s;
}

NOINLINE float affine_f(const float *x, int n, float a)
{
    float s = 2;
    for (int i = 0; i < n; i++)
        s = a * s + x[i];
    return s;
}

NOINLINE double sum_right(const double *x, int n)
{
    double s = 0;
    for (int i = 0; i < n; i++)
        s = x[i] + s;
    return s;
}

NOINLINE double product_right(const double *x, int n)
{
    double p = 1;
    for (int i = 0; i < n; i++)
        p = x[i] * 0.5 * p;
    return p;
}

/* The carried value read twice in one trip, and once more after the loop. */
NOINLINE double read_twice(const double *x, int n, double *before)
{
    double s = 1, last = 0;
    for (int i = 0; i < n; i++) {
        last = s;
        s = x[i] + s * 0.5 + s * 0.25;
    }
    *before = last;
    return s;
}

/* Two carried values that trade places. */
NOINLINE double trade(const double *x, int n, double *other)
{
    double a = 1, b = 2;
    for (int i = 0; i < n; i++) {
        double t = x[i] + b * 0.5;
        b = a;
        a = t;
    }
    *other = b;
    return a;
}

NOINLINE unsigned i_and(const unsigned *x, int n)
{
    unsigned h = ~0u;
    for (int i = 0; i < n; i++)
        h = (x[i] | 1) & (h * 3);
    return h;
}

NOINLINE unsigned i_or(const unsigned *x, int n)
{
    unsigned h = 0;
    for (int i = 0; i < n; i++)
        h = (x[i] >> 1) | (h + h);
    return h;
}

NOINLINE unsigned i_xor(const unsigned *x, int n)
{
    unsigned h = 0;
    for (int i = 0; i < n; i++)
        h = x[i] ^ (h << 5);
    return h;
}

NOINLINE unsigned i_mul(const unsigned *x, int n)
{
    unsigned h = 1;
    for (int i = 0; i < n; i++)
        h = (x[i] | 1) * h;
    return h;
}

NOINLINE unsigned long long i_mix(const unsigned long long *x, int n)
{
    unsigned long long h = 1;
    for (int i = 0; i < n; i++)
        h = (x[i] + 7) ^ (h >> 3) ^ (h << 7);
    return h;
}

/* The accumulator of `parade` in zmm_home_control_flow.c: the exclusive-or
 * is written with the temporary on the left, the carried value on the right. */
NOINLINE unsigned parade(unsigned acc)
{
    for (unsigned n = 1; n <= 20; n++) {
        unsigned t = acc + n;
        unsigned u = t ^ acc;
        acc = u - t;
    }
    return acc;
}

/* A recurrence with a branch: each arm has its own tie. */
NOINLINE unsigned arms(const unsigned *x, int n)
{
    unsigned h = 7;
    for (int i = 0; i < n; i++) {
        if (x[i] & 1)
            h = (x[i] >> 2) | (h * 5);
        else
            h = x[i] ^ (h & 0x00ffff00u);
    }
    return h;
}

/* Nested: the outer carried value is an invariant of the inner loop. */
NOINLINE double nested(const double *x, int n)
{
    double outer = 1;
    for (int j = 0; j < 3; j++) {
        double inner = 0;
        for (int i = 0; i < n; i++)
            inner = outer * x[i] + inner * 0.5;
        outer = inner * 0.25 + outer;
    }
    return outer;
}

int main(void)
{
    printf("line   %a %a %a %a %a\n", left_lives(1.5, -2.25, 3.0), right_lives(1.5, -2.25, 3.0),
           both_live(1.5, -2.25, 3.0), chain(1.5, -2.25, 3.0, 0.5),
           (double)left_lives_f(1.5f, -2.25f, 3.0f));
    printf("zeros  %a %a %a %a\n", zeros(0.0, -0.0), zeros(-0.0, 0.0), zeros(-0.0, -0.0),
           zeros(1.0 / 0.0, 2.0));
    printf("int    %x %x %lx %llx\n", and_left(0xf0f0f0f0u, 0x1234567u, 77u),
           and_right(0xf0f0f0f0u, 0x1234567u, 77u), or_add(0xf0f0f0f0ul, 0x12345678ul, 0xfful),
           mul_left(0x9e3779b97f4a7c15ull, 0x0123456789abcdefull));
#ifdef __SIZEOF_INT128__
    {
        __int128 w = wide(((__int128)0x1234 << 70) + 5, ((__int128)7 << 65) - 9);
        printf("wide   %llx %llx\n", (unsigned long long)(w >> 64), (unsigned long long)w);
    }
#endif
    printf("addr   %lx\n", address_left(0x1122334455667788ul, 0x0f0f0f0f0f0f0f0ful));
    printf("load   %a %x\n", load_right(1.5, X), load_right_i(0xdeadbeefu, U));
    printf("call   %a\n", across_call(1.5, -2.25));
    for (int n = 0; n <= 16; n += 4) {
        double before = 0, other = 0;
        printf("n=%d\n", n);
        printf(" ema    %a %a %a\n", ema(X, Y, n, 0.5), ema_both(X, Y, n, 0.5), ema(X, Y, n, -0.25));
        printf(" affine %a %a\n", affine(X, n, 0.5), (double)affine_f(XF, n < 12 ? n : 12, 0.5f));
        printf(" fold   %a %a\n", sum_right(X, n), product_right(X, n));
        printf(" twice  %a", read_twice(X, n, &before));
        printf(" %a\n", before);
        printf(" trade  %a", trade(X, n, &other));
        printf(" %a\n", other);
        printf(" int    %x %x %x %x %llx\n", i_and(U, n), i_or(U, n), i_xor(U, n), i_mul(U, n),
               i_mix(W, n / 2));
        printf(" arms   %x\n", arms(U, n));
        printf(" nested %a\n", nested(X, n));
    }
    printf("parade %x %x %x\n", parade(0), parade(0x9e3779b9u), parade(~0u));
    printf("probes %ld\n", probes);
    return 0;
}
