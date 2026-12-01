/* What puts a processor into the state in which legacy SSE code pays.
 *
 * The `vzeroupper` placement (src/backend/x86_vzeroupper.rs) rests on four
 * statements about the hardware.  This program measures each of them: it
 * runs a legacy-SSE loop (`mulsd` with a register destination, as an SSE2
 * build emits it) after ten different instructions, and prints the time of
 * the loop relative to the time after `vzeroupper`.
 *
 *     gcc -O2 -mno-vzeroupper avx_upper_state.c && ./a.out
 *
 * (`-mno-vzeroupper`, or the instruction the compiler places behind the
 * inline assembly cleans every row.  The file is built for baseline x86-64;
 * only `prepare` is allowed AVX-512.)
 *
 * Measured on an Ice Lake Xeon (2.6 GHz), minimum of 300 runs:
 *
 *     vzeroupper (clean)                              53416 ticks  1.00x
 *     256-bit loads into ymm0..3                     372790 ticks  6.98x
 *     vpxor xmm0 + 256-bit store of ymm0              53406 ticks  1.00x
 *     256-bit store of ymm0 only                      50292 ticks  0.94x
 *     256-bit load into ymm0, then vpxor xmm0        350858 ticks  6.57x
 *     256-bit load into ymm16 only (EVEX)             50290 ticks  0.94x
 *     512-bit load into zmm0                         429592 ticks  8.04x
 *     vptest ymm0, ymm0 (reads only)                  53406 ticks  1.00x
 *     VEX-128 vaddps xmm0                             50470 ticks  0.94x
 *     512-bit load into zmm16 only                    53414 ticks  1.00x
 *
 * So, on this processor:
 *
 *  1. a WRITE of one of ymm0..15 or zmm0..15 at 256 or 512 bits puts it into
 *     the state, and legacy SSE code then runs 7 to 8 times slower;
 *  2. reading such a register does not -- a store, `vptest` -- whatever its
 *     operand size, so a zero-fill through `vpxor %xmm0` and 256-bit stores
 *     asks for no `vzeroupper` (GCC 16.2 and Clang 23.1 place one);
 *  3. the state is sticky: writing the register again at 128 bits, which
 *     zeroes its upper half, does not leave it.  Only `vzeroupper` and
 *     `vzeroall` do;
 *  4. registers 16 to 31 are no part of it.
 */
#include <stdint.h>
#include <stdio.h>
#include <x86intrin.h>

static double A[4096], O[4096];
static float f[16] __attribute__((aligned(64))) = {1, 2,  3,  4,  5,  6,  7,  8,
                                                   9, 10, 11, 12, 13, 14, 15, 16};
static float buf[16] __attribute__((aligned(64)));

/* Independent iterations, each of which starts with a load into a register:
 * what there is to lose is the dependency every legacy write of an XMM
 * register takes on the upper half it merges into. */
__attribute__((noinline, optimize("no-tree-vectorize"))) static double work(double x)
{
    for (int r = 0; r < 8; r++)
        for (int i = 0; i < 4096; i++)
            O[i] = A[i] * x * x * x;
    return O[17];
}

#define MODES 10
static const char *const name[MODES] = {
    "vzeroupper (clean)",
    "256-bit loads into ymm0..3",
    "vpxor xmm0 + 256-bit store of ymm0",
    "256-bit store of ymm0 only",
    "256-bit load into ymm0, then vpxor xmm0",
    "256-bit load into ymm16 only (EVEX)",
    "512-bit load into zmm0",
    "vptest ymm0, ymm0 (reads only)",
    "VEX-128 vaddps xmm0",
    "512-bit load into zmm16 only",
};

__attribute__((noinline, target("avx512f,avx512vl"))) static void prepare(int mode)
{
    __asm__ volatile("vzeroupper");
    switch (mode) {
    case 1:
        __asm__ volatile("vmovups (%0), %%ymm0\n\tvmovups (%0), %%ymm1\n\t"
                         "vmovups (%0), %%ymm2\n\tvmovups (%0), %%ymm3"
                         :
                         : "r"(f)
                         : "xmm0", "xmm1", "xmm2", "xmm3");
        break;
    case 2:
        __asm__ volatile("vpxor %%xmm0, %%xmm0, %%xmm0\n\tvmovdqu %%ymm0, (%0)"
                         :
                         : "r"(buf)
                         : "xmm0", "memory");
        break;
    case 3:
        __asm__ volatile("vmovdqu %%ymm0, (%0)" : : "r"(buf) : "memory");
        break;
    case 4:
        __asm__ volatile("vmovups (%0), %%ymm0\n\tvpxor %%xmm0, %%xmm0, %%xmm0" : : "r"(f) : "xmm0");
        break;
    case 5:
        __asm__ volatile("vmovups (%0), %%ymm16" : : "r"(f) : "xmm16");
        break;
    case 6:
        __asm__ volatile("vmovups (%0), %%zmm0" : : "r"(f) : "xmm0");
        break;
    case 7:
        __asm__ volatile("vptest %%ymm0, %%ymm0" : : : "cc");
        break;
    case 8:
        __asm__ volatile("vaddps %%xmm0, %%xmm0, %%xmm0" : : : "xmm0");
        break;
    case 9:
        __asm__ volatile("vmovups (%0), %%zmm16" : : "r"(f) : "xmm16");
        break;
    default:
        break;
    }
}

int main(void)
{
    double acc = 0;
    uint64_t best[MODES];
    if (!__builtin_cpu_supports("avx512f") || !__builtin_cpu_supports("avx512vl")) {
        puts("this processor has no AVX-512F/VL: nothing measured");
        return 0;
    }
    for (int i = 0; i < 4096; i++)
        A[i] = i * 0.5;
    for (int m = 0; m < MODES; m++)
        best[m] = ~0ull;
    for (int rep = 0; rep < 300; rep++) {
        for (int mode = 0; mode < MODES; mode++) {
            prepare(mode);
            uint64_t t0 = __rdtsc();
            acc += work(1.0001);
            uint64_t t1 = __rdtsc();
            __asm__ volatile("vzeroupper");
            if (t1 - t0 < best[mode])
                best[mode] = t1 - t0;
        }
    }
    for (int m = 0; m < MODES; m++)
        printf("%-44s %8llu ticks  %.2fx\n", name[m], (unsigned long long)best[m],
               (double)best[m] / (double)best[0]);
    return acc == 0;
}
