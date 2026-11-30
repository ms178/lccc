/* What a recurrence costs by which product is fused into its add.
 *
 * `s = s * a + x[i] * y[i]` carries `s` round the loop.  One iteration
 * cannot start its `s * a` before the previous iteration's `s` exists, so
 * the loop runs at the latency of whatever stands between two values of
 * `s`: one fused multiply-add when `s * a` is the fused product, a multiply
 * and a second instruction otherwise.  Ten loops over 4096 elements, each
 * timed alone:
 *
 *     gcc -O2 -march=x86-64-v3 fma_recurrence.c && taskset -c 1 ./a.out
 *
 * Measured on an Ice Lake Xeon (2.6 GHz nominal), ns per iteration, minimum
 * of nine rounds; lccc before and with `fma_chain_order` and
 * `recurrence_product`, GCC 16.2, Clang 23.1.5, all `-O2 -march=x86-64-v3`:
 *
 *                                        before    now    gcc   clang
 *   ema_first     s = s*a + x*y            2.42   1.21   1.20    1.20
 *   ema_second    s = x*y + s*a            1.21   1.21   2.39    2.39
 *   ema_float     the same in float        2.41   1.21   1.20    1.20
 *   minus_first   s = s*a - x*y            2.41   1.21   1.20    1.20
 *   minus_second  s = x*y - s*a            2.41   1.21   2.39    2.39
 *   affine        s = s*a + x              1.21   1.21   1.19    1.19
 *   affine_sub    s = s*a - x              2.42   1.21   1.19    1.19
 *   integrator    vel = vel*d + f*dt;      2.55   1.43   1.30    1.36
 *                 pos = pos + vel*dt
 *   dot           s += x*y                 1.20   1.20   1.19    1.19
 *   horner        r = r*x + c              1.21   1.21   1.19    1.19
 *
 * 1.2 ns is four cycles at the 3.3 GHz the core runs at, the latency of one
 * fused multiply-add; 2.4 ns is eight.  GCC and Clang fuse the product that
 * is written first, whichever it is, which is why `ema_second` and
 * `minus_second` cost them eight cycles; lccc fuses the one that carries.
 *
 * Without FMA3 (`-O2`) there is nothing to fuse: a multiply and an add
 * stand between two values of `s` whichever way the statement is written,
 * and every row but `dot` (one add on the chain, 1.20) is 2.39 to 2.64 ns
 * for all three compilers.  This file does not move those.
 *
 * Run the binaries one after another: two at once on a two-core machine
 * measure each other. */
#include <stdio.h>
#include <time.h>

#define NOINLINE __attribute__((noinline))
#define N 4096

static double X[N], Y[N];
static float XF[N], YF[N];

NOINLINE double ema_first(const double *x, const double *y, int n, double a)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = s * a + x[i] * y[i];
    return s;
}

NOINLINE double ema_second(const double *x, const double *y, int n, double a)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] + s * a;
    return s;
}

NOINLINE float ema_float(const float *x, const float *y, int n, float a)
{
    float s = 1.0f;
    for (int i = 0; i < n; i++)
        s = s * a + x[i] * y[i];
    return s;
}

NOINLINE double minus_first(const double *x, const double *y, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a - x[i] * y[i];
    return s;
}

NOINLINE double minus_second(const double *x, const double *y, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] - s * a;
    return s;
}

NOINLINE double affine(const double *x, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a + x[i];
    return s;
}

NOINLINE double affine_sub(const double *x, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a - x[i];
    return s;
}

NOINLINE double integrator(const double *f, int n, double dt)
{
    double pos = 0.0, vel = 1.0;
    for (int i = 0; i < n; i++) {
        vel = vel * 0.98 + f[i] * dt;
        pos = pos + vel * dt;
    }
    return pos;
}

NOINLINE double dot(const double *x, const double *y, int n)
{
    double s = 0.0;
    for (int i = 0; i < n; i++)
        s += x[i] * y[i];
    return s;
}

NOINLINE double horner(const double *c, int n, double x)
{
    double r = 0.0;
    for (int i = 0; i < n; i++)
        r = r * x + c[i];
    return r;
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

/* `e` changes with every call, so that no compiler computes a kernel once
 * and reuses the result (the kernels have no side effects). */
#define TIME(name, call)                                                   \
    do {                                                                   \
        double best = 1e9;                                                 \
        volatile double sink = 0;                                          \
        for (int round = 0; round < 9; round++) {                          \
            double t0 = now();                                             \
            for (int k = 0; k < 4000; k++) {                               \
                double e = k * 1e-13;                                      \
                sink += call;                                              \
            }                                                              \
            double t1 = now();                                             \
            if (t1 - t0 < best)                                            \
                best = t1 - t0;                                            \
        }                                                                  \
        printf("%-13s %6.2f ns/iteration\n", name, best * 1e9 / (4000.0 * N)); \
    } while (0)

int main(void)
{
    for (int i = 0; i < N; i++) {
        X[i] = 1.0 / (i + 3);
        Y[i] = (i % 7) * 0.3 - 0.9;
        XF[i] = (float)X[i];
        YF[i] = (float)Y[i];
    }
    TIME("ema_first", ema_first(X, Y, N, 0.999 + e));
    TIME("ema_second", ema_second(X, Y, N, 0.999 + e));
    TIME("ema_float", ema_float(XF, YF, N, 0.999f + (float)e));
    TIME("minus_first", minus_first(X, Y, N, 0.7 + e));
    TIME("minus_second", minus_second(X, Y, N, 0.7 + e));
    TIME("affine", affine(X, N, 0.7 + e));
    TIME("affine_sub", affine_sub(X, N, 0.7 + e));
    TIME("integrator", integrator(Y, N, 0.01 + e));
    TIME("dot", dot(X, Y, N - (k & 1)));
    TIME("horner", horner(X, N, 0.5 + e));
    return 0;
}
