/* Where the lane a vector extract produces should live: a register or a slot.
 *
 * `v[k]` of a vector that is itself in a register is one shuffle.  What the
 * scalar code behind it reads is the question the register allocator's
 * `CCC_NO_FP_EXTRACT_HOMES` answers: by default the lane is a scalar FP value
 * like any other and gets an XMM register; under the switch it is written to
 * a 4- or 8-byte stack slot and read back by its consumer, which puts a store
 * and a store-forwarded load on every lane.
 *
 * Five kernels, each a loop over 4096 vectors:
 *
 *   hsum_loop    v = a[i] * b[i];  s += v[0] + v[1] + v[2] + v[3]
 *   call_lanes   v = f(a[i], b[i]);  s += v[0] * v[3] - v[1] * v[2]
 *   dchain       v = c[i] + d[i];  s = s * 0.999 + v[0] * v[1]   (double)
 *   lanes_store  v = a[i] - b[i];  out[i] = v[0] * 2 + v[2] / (v[1] + 3) + v[3]
 *   lane_max     v = a[i] + b[i];  m = max(m, v[0..3])
 *
 *     lccc -O2 fp_lane_homes.c -o homes && ./homes 3000
 *     CCC_NO_FP_EXTRACT_HOMES=1 lccc -O2 fp_lane_homes.c -o slots && ./slots 3000
 *
 * Measured on an Ice Lake Xeon (2.6 GHz), milliseconds, best of five rounds
 * of 3000 passes, lccc with the lanes in slots / in registers, GCC 16.2,
 * Clang 23.1.5:
 *
 *                    -O2                       -O2 -march=x86-64-v3
 *                slots  homes   gcc  clang   slots  homes   gcc  clang
 *   hsum_loop     20.3   14.9  14.8   14.9    20.4   14.9  14.8   14.8
 *   call_lanes    37.7   33.5  18.3   33.5    39.3   33.5  14.9   33.5
 *   dchain        29.6   29.7  29.6   29.7    29.6   29.6  14.9   14.8
 *   lanes_store   21.3   16.2  15.4   15.8    20.9   15.6  13.5   14.3
 *   lane_max      59.2   59.3  65.9   59.6    59.3   59.3  59.3   59.4
 *
 * and `-O2 -march=native` (AVX-512) within 0.2 ms of the x86-64-v3 columns.
 * A register is faster, or the same to 0.1 ms, in every cell.  (What is left
 * to GCC in `call_lanes` is the vector result itself, which lccc still stores
 * to its home behind the call.  `dchain` with FMA was a question of which of
 * the two products is fused, not of where the lanes live: since
 * src/passes/fma_chain_order.rs fuses the one on the loop-carried chain it
 * is 14.8 ms -- see fma_recurrence.c beside this file.)
 *
 * The checksum printed last is the same for every compiler and switch. */
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

typedef float f4 __attribute__((vector_size(16)));
typedef double d2 __attribute__((vector_size(16)));

#define NOINLINE __attribute__((noinline))
#define N 4096

static f4 A[N], B[N];
static d2 C[N], D[N];

NOINLINE f4 mulf(f4 a, f4 b) { return a * b + a; }

NOINLINE float hsum_loop(int reps)
{
    float s = 0;
    for (int r = 0; r < reps; r++)
        for (int i = 0; i < N; i++) {
            f4 v = A[i] * B[i];
            s += v[0] + v[1] + v[2] + v[3];
        }
    return s;
}

NOINLINE float call_lanes(int reps)
{
    float s = 0;
    for (int r = 0; r < reps; r++)
        for (int i = 0; i < N; i++) {
            f4 v = mulf(A[i], B[i]);
            s += v[0] * v[3] - v[1] * v[2];
        }
    return s;
}

NOINLINE double dchain(int reps)
{
    double s = 1.0;
    for (int r = 0; r < reps; r++)
        for (int i = 0; i < N; i++) {
            d2 v = C[i] + D[i];
            s = s * 0.999 + v[0] * v[1];
        }
    return s;
}

NOINLINE void lanes_store(float *out, int reps)
{
    for (int r = 0; r < reps; r++)
        for (int i = 0; i < N; i++) {
            f4 v = A[i] - B[i];
            out[i] = v[0] * 2.0f + v[2] / (v[1] + 3.0f) + v[3];
        }
}

NOINLINE float lane_max(int reps)
{
    float m = -1e30f;
    for (int r = 0; r < reps; r++)
        for (int i = 0; i < N; i++) {
            f4 v = A[i] + B[i];
            for (int k = 0; k < 4; k++)
                if (v[k] > m)
                    m = v[k];
        }
    return m;
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

int main(int argc, char **argv)
{
    static float out[N];
    for (int i = 0; i < N; i++) {
        A[i] = (f4){i * 0.25f, 1.0f - i * 0.001f, (i % 7) * 0.5f, 2.0f};
        B[i] = (f4){1.0f, 0.5f + (i % 3), 0.125f, i * 0.0001f};
        C[i] = (d2){i * 1e-3, 1.0};
        D[i] = (d2){0.5, i * 1e-4};
    }
    int reps = argc > 1 ? atoi(argv[1]) : 3000;
    double best[5] = {1e9, 1e9, 1e9, 1e9, 1e9};
    volatile double sink = 0;
    for (int round = 0; round < 5; round++) {
        double t0 = now();
        sink += hsum_loop(reps);
        double t1 = now();
        sink += call_lanes(reps);
        double t2 = now();
        sink += dchain(reps);
        double t3 = now();
        lanes_store(out, reps);
        sink += out[17];
        double t4 = now();
        sink += lane_max(reps);
        double t5 = now();
        double took[5] = {t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4};
        for (int k = 0; k < 5; k++)
            if (took[k] < best[k])
                best[k] = took[k];
    }
    printf("hsum_loop %.1f  call_lanes %.1f  dchain %.1f  lanes_store %.1f  lane_max %.1f"
           "  (ms, best of 5)  checksum %g\n",
           best[0] * 1e3, best[1] * 1e3, best[2] * 1e3, best[3] * 1e3, best[4] * 1e3,
           (double)sink);
    return 0;
}
