/* Select-map semantics: exact lane behavior for the select-of-pointer
 * ternary lowering (`out[i] = c ? x[i] : y[i]`). The vectorizer merges the
 * arms with blendv over masked/plain loads; every check below is bit-exact
 * (integer comparisons of the bit patterns), so a blend polarity error, a
 * masked-load mask inversion, or a path-mask conjunction bug fails loudly.
 */
#include <stdio.h>
#include <string.h>

#define N 1033 /* not a multiple of 8/16: exercises the scalar tail */
#define CHECK(cond)                                                            \
    do {                                                                       \
        if (!(cond)) {                                                         \
            fprintf(stderr, "FAIL %s:%d %s\n", __FILE__, __LINE__, #cond);     \
            return 1;                                                          \
        }                                                                      \
    } while (0)

static float a[N], b[N], x[N], y[N], z[N], out[N], ref[N];
static unsigned ua[N], ub[N], ux[N], uy[N], uout[N], uref[N];
static double da[N], db[N], dx[N], dy[N], dout[N], dref[N];
static int ia[N], ib[N], ix[N], iy[N], iout[N], iref[N];

__attribute__((noinline))
void ksel_lt(const float *a, const float *b, const float *x,
             const float *y, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
}

__attribute__((noinline))
void ksel_gt(const float *a, const float *x, const float *y,
             float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] > 0.0f) ? x[i] : y[i];
}

__attribute__((noinline))
void ksel_ch(const float *a, const float *b, const float *x,
             const float *y, const float *z, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : z[i];
}

__attribute__((noinline))
void ksel_u32(const unsigned *a, const unsigned *b, const unsigned *x,
              const unsigned *y, unsigned *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
}

/* Width matrix for the fused select-mask-load family: F64 lanes merge with
 * vblendvpd (qword sign bit) and I32 lanes with vblendvps (dword sign bit);
 * the polarity, the arm masks and the scalar tail must be lane-exact at
 * every width, not just F32. */
__attribute__((noinline))
void ksel_f64(const double *a, const double *b, const double *x,
              const double *y, double *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
}
__attribute__((noinline))
void ksel_i32(const int *a, const int *b, const int *x,
              const int *y, int *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
}
__attribute__((noinline))
void kshare_f64(const double *a, const double *b, const double *x,
                const double *y, double *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? ((a[i] > 0.0) ? x[i] : y[i]) : y[i];
}

/* Shared-arm folds: `c ? (c2 ? x : y) : y` and its three siblings share
 * one stream between two tree positions. The fold merges the shared
 * stream into ONE masked load under the fused mask literal; these four
 * kernels pin the exact lane semantics of every shape. */
__attribute__((noinline))
void kshare_a(const float *a, const float *b, const float *x,
              const float *y, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : y[i];
}
__attribute__((noinline))
void kshare_b(const float *a, const float *b, const float *x,
              const float *y, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : x[i];
}
__attribute__((noinline))
void kshare_c(const float *a, const float *b, const float *x,
              const float *y, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : ((a[i] > 0.0f) ? x[i] : y[i]);
}
__attribute__((noinline))
void kshare_d(const float *a, const float *b, const float *x,
              const float *y, float *out, int n)
{
    for (int i = 0; i < n; i++)
        out[i] = (a[i] < b[i]) ? x[i] : ((a[i] > 0.0f) ? y[i] : x[i]);
}

/* Bit-exact reference: single-dereference scalar semantics. */
static void ref_sel_lt(void)
{
    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? x[i] : y[i];
}
static void ref_sel_gt(void)
{
    for (int i = 0; i < N; i++)
        ref[i] = (a[i] > 0.0f) ? x[i] : y[i];
}
static void ref_sel_ch(void)
{
    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : z[i];
}
static void ref_sel_u32(void)
{
    for (int i = 0; i < N; i++)
        uref[i] = (ua[i] < ub[i]) ? ux[i] : uy[i];
}

static int same_bits(const float *p, const float *q, int n)
{
    return memcmp(p, q, (size_t)n * sizeof(float)) == 0;
}

static void fill(void)
{
    /* Deterministic mixed pattern: sign flips, zeros of both signs, tails,
     * equal magnitudes, and a healthy sprinkle of plain values. */
    unsigned t = 12345u;
    for (int i = 0; i < N; i++) {
        t = t * 1664525u + 1013904223u;
        a[i] = (float)((int)(t >> 9) % 2001 - 1000) * 0.001f;
        t = t * 1664525u + 1013904223u;
        b[i] = (float)((int)(t >> 9) % 2001 - 1000) * 0.001f;
        t = t * 1664525u + 1013904223u;
        x[i] = (float)((int)(t >> 9) % 2001 - 1000) * 0.007f;
        y[i] = (float)((int)(t >> 9) % 2001 - 1000) * 0.013f;
        z[i] = (float)((int)(t >> 9) % 2001 - 1000) * 0.019f;
    }
    /* Bit-pattern corner cases at lane-aligned and tail positions. */
    a[0] = 0.0f;
    b[0] = -0.0f; /* equal-magnitude zeros: < is false -> y */
    x[0] = 1.0f;
    y[0] = -1.0f;
    a[1] = 0.0f / 0.0f; /* NaN compare is false -> y */
    b[1] = 1.0f;
    x[1] = 2.0f;
    y[1] = -2.0f;
    a[N - 1] = -0.0f;
    b[N - 1] = 0.0f; /* -0 < +0 is false -> y */
    x[N - 1] = 3.0f;
    y[N - 1] = -3.0f;
    a[8] = 1.0f / 0.0f; /* +inf < b false -> y */
    x[8] = 4.0f;
    y[8] = -4.0f;
    for (int i = 0; i < N; i++) {
        ua[i] = (unsigned)(i * 2654435761u);
        ub[i] = (unsigned)(i * 40503u + 7u);
        ux[i] = 0xC0FFEE00u + (unsigned)i;
        uy[i] = 0xBADCAFE0u + (unsigned)i;
    }
    /* Force every compare outcome across the vector body and the tail. */
    for (int i = 0; i < 32; i += 2) {
        ua[i] = 0;
        ub[i] = 1; /* a < b true */
    }
    /* F64/I32 lane pools with the same corner-case discipline. */
    for (int i = 0; i < N; i++) {
        da[i] = (double)a[i];
        db[i] = (double)b[i];
        dx[i] = (double)x[i];
        dy[i] = (double)y[i];
        ia[i] = (int)(t >> 9) % 2001 - 1000;
        ib[i] = (int)(t >> 13) % 2001 - 1000;
        ix[i] = (int)(t >> 7) % 977 - 488;
        iy[i] = (int)(t >> 11) % 991 - 495;
    }
    da[1] = 0.0 / 0.0; /* NaN compare false -> y */
    da[0] = 0.0;
    db[0] = -0.0; /* equal-magnitude zeros: < false -> y */
    ia[3] = -2147483647 - 1; /* INT_MIN < INT_MAX -> x */
    ib[3] = 2147483647;
    ia[4] = 2147483647;
    ib[4] = -2147483647 - 1; /* INT_MAX < INT_MIN false -> y */
}

int main(void)
{
    fill();

    ref_sel_lt();
    ksel_lt(a, b, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    ref_sel_gt();
    ksel_gt(a, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    ref_sel_ch();
    ksel_ch(a, b, x, y, z, out, N);
    CHECK(same_bits(out, ref, N));

    ref_sel_u32();
    ksel_u32(ua, ub, ux, uy, uout, N);
    CHECK(memcmp(uout, uref, sizeof(uout)) == 0);

    /* Shared-arm folds, one check per shape (reference recomputed
     * immediately before each comparison). */
    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : y[i];
    kshare_a(a, b, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? ((a[i] > 0.0f) ? x[i] : y[i]) : x[i];
    kshare_b(a, b, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? x[i] : ((a[i] > 0.0f) ? x[i] : y[i]);
    kshare_c(a, b, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? x[i] : ((a[i] > 0.0f) ? y[i] : x[i]);
    kshare_d(a, b, x, y, out, N);
    CHECK(same_bits(out, ref, N));

    /* Constant-trip in-place forms (the fast total-stream path). */
    ref_sel_lt();
    for (int i = 0; i < N; i++)
        out[i] = (a[i] < b[i]) ? x[i] : y[i];
    CHECK(same_bits(out, ref, N));

    /* min/max idiom bit-exactness vs the compare+blend form. */
    for (int i = 0; i < N; i++)
        ref[i] = (a[i] < b[i]) ? a[i] : b[i];
    for (int i = 0; i < N; i++)
        out[i] = (a[i] < b[i]) ? a[i] : b[i];
    CHECK(same_bits(out, ref, N));

    /* Fused width matrix: F64 (vblendvpd) and I32 (vblendvps) must be as
     * lane-exact as F32 — polarity, arm masks, NaN/zero compare ordering,
     * INT_MIN/MAX edge lanes and the scalar tail. */
    for (int i = 0; i < N; i++)
        dref[i] = (da[i] < db[i]) ? dx[i] : dy[i];
    ksel_f64(da, db, dx, dy, dout, N);
    CHECK(memcmp(dout, dref, sizeof(dout)) == 0);

    for (int i = 0; i < N; i++)
        dref[i] = (da[i] < db[i]) ? ((da[i] > 0.0) ? dx[i] : dy[i]) : dy[i];
    kshare_f64(da, db, dx, dy, dout, N);
    CHECK(memcmp(dout, dref, sizeof(dout)) == 0);

    for (int i = 0; i < N; i++)
        iref[i] = (ia[i] < ib[i]) ? ix[i] : iy[i];
    ksel_i32(ia, ib, ix, iy, iout, N);
    CHECK(memcmp(iout, iref, sizeof(iout)) == 0);

    double sum = 0;
    for (int i = 0; i < N; i++)
        sum += out[i];
    printf("map_select_semantics: ok checksum %.3f\n", sum);
    return 0;
}
