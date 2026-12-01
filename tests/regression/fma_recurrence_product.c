/* Recurrences whose step is a product plus (or minus) something:
 *
 *     s = s * a + x[i] * y[i];        an exponential moving average
 *     s = s * a - x[i];               a one-pole filter
 *     vel = vel * d + f[i] * dt;      a damped integrator
 *
 * With a fused multiply-add the compiler chooses which product goes into the
 * fused instruction, and the choice sets the speed of the loop: `s * a`
 * cannot start before the previous `s` exists, the other operand can.  Fusing
 * `s * a` leaves one fused instruction between two values of `s`; fusing
 * anything else leaves a multiply and the fused instruction.  lccc used to
 * fuse whichever product was written second, and refused every subtraction
 * into a carried value.  (src/passes/fma_chain_order.rs; generation.rs,
 * `recurrence_product`.)
 *
 * This file is about the VALUES: every shape the rewrite touches or must
 * leave alone, at every level, with and without the instruction.  Which
 * product was fused is checked by check_fma_recurrence_product.py.
 *
 * Every input is a small dyadic number and every loop is short enough that
 * no intermediate result is rounded.  A fused and an unfused evaluation are
 * then the same number, so the output does not depend on what a compiler
 * contracts, and it is compared with the reference compiler's. */
#include <stdio.h>

#define NOINLINE __attribute__((noinline))

static const double X[16] = {3, -1, 4, 1, -5, 9, 2, -6, 5, 3, -5, 8, 9, -7, 9, 3};
static const double Y[16] = {2, 7, -1, 8, 2, -8, 1, 8, -2, 8, 4, -5, 9, 0, 4, 5};
static const float XF[16] = {3, -1, 4, 1, -5, 9, 2, -6, 5, 3, -5, 8, 9, -7, 9, 3};
static const float YF[16] = {2, 7, -1, 8, 2, -8, 1, 8, -2, 8, 4, -5, 9, 0, 4, 5};

static long probes;
NOINLINE static void probe(void) { probes++; }

/* ── a sum of two products ───────────────────────────────────────────────── */

NOINLINE double sum_carried_first(const double *x, const double *y, int n, double a)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = s * a + x[i] * y[i];
    return s;
}

NOINLINE double sum_carried_second(const double *x, const double *y, int n, double a)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] + s * a;
    return s;
}

NOINLINE float sum_float(const float *x, const float *y, int n, float a)
{
    float s = 1.0f;
    for (int i = 0; i < n; i++)
        s = s * a + x[i] * y[i];
    return s;
}

/* The carried value reaches the product through an addition. */
NOINLINE double sum_through_an_add(const double *x, const double *y, int n)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = (s + 1.0) * 0.5 + x[i] * y[i];
    return s;
}

/* Both products read the carried value: neither is the better one. */
NOINLINE double sum_both_carried(const double *x, int n)
{
    double s = 1.0;
    for (int i = 0; i < n; i++)
        s = s * x[i] + s * 0.25;
    return s;
}

/* Neither does: the sum is added to the carried value afterwards. */
NOINLINE double sum_neither_carried(const double *x, const double *y, int n)
{
    double s = 0.0;
    for (int i = 0; i < n; i++)
        s += x[i] * 0.5 + y[i] * 0.25;
    return s;
}

/* ── a difference ────────────────────────────────────────────────────────── */

NOINLINE double diff_carried_first(const double *x, const double *y, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a - x[i] * y[i];
    return s;
}

NOINLINE double diff_carried_second(const double *x, const double *y, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] - s * a;
    return s;
}

NOINLINE float diff_float(const float *x, const float *y, int n, float a)
{
    float s = 2.0f;
    for (int i = 0; i < n; i++)
        s = x[i] * y[i] - s * a;
    return s;
}

/* ── one product, one plain operand ──────────────────────────────────────── */

NOINLINE double filter_add(const double *x, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a + x[i];
    return s;
}

NOINLINE double filter_sub(const double *x, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = s * a - x[i];
    return s;
}

NOINLINE double filter_reverse_sub(const double *x, int n, double a)
{
    double s = 2.0;
    for (int i = 0; i < n; i++)
        s = x[i] - s * a;
    return s;
}

/* The reduction step: the carried value is what the product is added to, or
 * subtracted from.  Not the rewrite's business, and it must stay right. */
NOINLINE double reduce_add(const double *x, const double *y, int n)
{
    double s = 0.5;
    for (int i = 0; i < n; i++)
        s += x[i] * y[i];
    return s;
}

NOINLINE double reduce_sub(const double *x, const double *y, int n)
{
    double s = 0.5;
    for (int i = 0; i < n; i++)
        s -= x[i] * y[i];
    return s;
}

/* ── more than one carried value ─────────────────────────────────────────── */

NOINLINE double integrator(const double *f, int n, double dt, double *vel_out)
{
    double pos = 0.0, vel = 1.0;
    for (int i = 0; i < n; i++) {
        vel = vel * 0.5 + f[i] * dt;
        pos = pos + vel * dt;
    }
    *vel_out = vel;
    return pos;
}

NOINLINE double coupled(const double *x, int n, double *v_out)
{
    double u = 1.0, v = 0.5;
    for (int i = 0; i < n; i++) {
        double t = u * 0.5 + x[i] * v;
        v = v * 0.5 - x[i] * u;
        u = t;
    }
    *v_out = v;
    return u;
}

/* A value that advances by a constant is carried, but it is a counter. */
NOINLINE double with_fp_counter(const double *x, int n)
{
    double t = 0.0, s = 1.0;
    for (int i = 0; i < n; i++) {
        s = s * 0.5 + t * x[i];
        t += 0.5;
    }
    return s + t;
}

/* The carried value of the outer loop is a constant of the inner one. */
NOINLINE double nested(const double *x, const double *y, int n)
{
    double outer = 1.0;
    for (int j = 0; j < 3; j++) {
        double inner = 0.0;
        for (int i = 0; i < n; i++)
            inner = inner * 0.5 + outer * x[i];
        outer = outer * 0.25 + inner * y[j];
    }
    return outer;
}

/* ── things that stand between the two products ──────────────────────────── */

/* A call: the product written first has to be computed in front of it. */
NOINLINE double call_between(const double *x, const double *y, int n)
{
    double s = 1.0;
    for (int i = 0; i < n; i++) {
        double p = s * 0.5;
        probe();
        s = p + x[i] * y[i];
    }
    return s;
}

/* A store through a pointer that may alias the inputs. */
NOINLINE double store_between(double *x, const double *y, int n, double *out)
{
    double s = 1.0;
    for (int i = 0; i < n; i++) {
        double p = s * 0.5;
        out[i] = p;
        s = p * 2.0 * 0.5 + x[i] * y[i];
    }
    return s;
}

/* The product on the recurrence has a second reader. */
NOINLINE double product_read_twice(const double *x, const double *y, int n, double *last)
{
    double s = 1.0, p = 0.0;
    for (int i = 0; i < n; i++) {
        p = s * 0.5;
        s = p + x[i] * y[i];
    }
    *last = p;
    return s;
}

/* Two arms, each with its own step. */
NOINLINE double two_arms(const double *x, const double *y, int n)
{
    double s = 1.0;
    for (int i = 0; i < n; i++) {
        if (x[i] > 0)
            s = s * 0.5 + x[i] * y[i];
        else
            s = x[i] * y[i] - s * 0.25;
    }
    return s;
}

int main(void)
{
    for (int n = 0; n <= 16; n += 4) {
        double vel = 0, v = 0, last = 0, out[16] = {0};
        double xs[16];
        for (int i = 0; i < 16; i++)
            xs[i] = X[i];
        printf("n=%d\n", n);
        printf(" sum    %a %a %a %a\n", sum_carried_first(X, Y, n, 0.5),
               sum_carried_second(X, Y, n, 0.5), sum_carried_first(X, Y, n, -0.25),
               sum_through_an_add(X, Y, n));
        printf(" sumf   %a\n", (double)sum_float(XF, YF, n < 12 ? n : 12, 0.5f));
        printf(" both   %a %a\n", sum_both_carried(X, n < 8 ? n : 8), sum_neither_carried(X, Y, n));
        printf(" diff   %a %a %a\n", diff_carried_first(X, Y, n, 0.5),
               diff_carried_second(X, Y, n, 0.5), diff_carried_second(X, Y, n, -0.5));
        printf(" difff  %a\n", (double)diff_float(XF, YF, n < 12 ? n : 12, 0.5f));
        printf(" filter %a %a %a\n", filter_add(X, n, 0.5), filter_sub(X, n, 0.5),
               filter_reverse_sub(X, n, 0.5));
        printf(" reduce %a %a\n", reduce_add(X, Y, n), reduce_sub(X, Y, n));
        printf(" integ  %a", integrator(X, n, 0.5, &vel));
        printf(" %a\n", vel);
        printf(" coupl  %a", coupled(X, n < 8 ? n : 8, &v));
        printf(" %a\n", v);
        printf(" count  %a\n", with_fp_counter(X, n));
        printf(" nested %a\n", nested(X, Y, n));
        printf(" call   %a\n", call_between(X, Y, n));
        printf(" store  %a", store_between(xs, Y, n, out));
        printf(" %a\n", out[n ? n - 1 : 0]);
        printf(" twice  %a", product_read_twice(X, Y, n, &last));
        printf(" %a\n", last);
        printf(" arms   %a\n", two_arms(X, Y, n));
    }
    printf("probes %ld\n", probes);
    return 0;
}
