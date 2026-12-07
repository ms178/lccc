/* Regression: the SLP vectorizer packed a 32-bit product followed by an
 * arithmetic right shift as a 16-bit multiply plus a 16-bit shift
 * (pmullw/psraw $15), dropping the high product bits. The shift must be
 * performed on the wide product.
 *
 * Expected values come from a scalar model: each lane is
 *   (short)(((int)x * (int)y) >> 15)
 * which is what GCC computes. The vector function and the array-store
 * function below must both produce it.
 */
#include <stdio.h>
#include <string.h>

typedef short v16hi __attribute__((vector_size(32)));

static int failures;

static v16hi vec_mul_shr15(v16hi x, v16hi y)
{
    v16hi r;
    for (int i = 0; i < 16; i++) {
        int p = (int)x[i] * (int)y[i];
        r[i] = (short)(p >> 15);
    }
    return r;
}

static void arr_mul_shr15(const short *x, const short *y, short *out, int n)
{
    for (int i = 0; i < n; i++) {
        int p = (int)x[i] * (int)y[i];
        out[i] = (short)(p >> 15);
    }
}

static short ref_lane(short a, short b)
{
    int p = (int)a * (int)b;
    return (short)(p >> 15);
}

static void check_vec(const short *x, const short *y, const char *what)
{
    v16hi vx, vy, vr;
    short got[16];
    memcpy(&vx, x, 32);
    memcpy(&vy, y, 32);
    vr = vec_mul_shr15(vx, vy);
    memcpy(got, &vr, 32);
    for (int i = 0; i < 16; i++) {
        short want = ref_lane(x[i], y[i]);
        if (got[i] != want) {
            failures++;
            if (failures <= 20)
                printf("FAIL %s lane %d: x=%d y=%d got %d want %d\n",
                       what, i, x[i], y[i], got[i], want);
        }
    }
}

static void check_arr(const short *x, const short *y, const char *what)
{
    short got[16];
    arr_mul_shr15(x, y, got, 16);
    for (int i = 0; i < 16; i++) {
        short want = ref_lane(x[i], y[i]);
        if (got[i] != want) {
            failures++;
            if (failures <= 20)
                printf("FAIL %s lane %d: x=%d y=%d got %d want %d\n",
                       what, i, x[i], y[i], got[i], want);
        }
    }
}

int main(void)
{
    /* Lanes whose products have bits set above bit 15, the case that the
     * 16-bit form loses. Includes extremes and sign mixes. */
    short x0[16] = {3635, -32768, 32767, 1, -1, 16384, 256, 12345,
                    -20000, 7, 0, 30000, -30000, 2, 999, -4096};
    short y0[16] = {-19467, -32768, 32767, 32767, -32768, 2, 255, -6789,
                    18000, -3, 12345, 2, 2, -32768, 1000, 8};
    check_vec(x0, y0, "vec_extreme");
    check_arr(x0, y0, "arr_extreme");

    /* A deterministic sweep over the full signed 16-bit range. */
    unsigned int s = 1u;
    for (int round = 0; round < 2000; round++) {
        short x[16], y[16];
        for (int i = 0; i < 16; i++) {
            s = s * 1664525u + 1013904223u;
            x[i] = (short)(s >> 16);
            s = s * 1664525u + 1013904223u;
            y[i] = (short)(s >> 16);
        }
        check_vec(x, y, "vec_sweep");
        check_arr(x, y, "arr_sweep");
    }

    if (failures == 0)
        printf("all checks passed\n");
    else
        printf("%d failures\n", failures);
    return failures != 0;
}
