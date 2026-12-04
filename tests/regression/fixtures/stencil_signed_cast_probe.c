/* Minimal signed-byte address-boundary witness.  All accesses remain inside
 * input[257], even for the observed incorrect contiguous address.  The sum
 * 255 + 0 is exact in binary32; no FP rounding/reassociation is involved.
 * DRIVER_ONLY and KERNELS_ONLY allow a common GCC driver to isolate another
 * compiler's kernel from whole-TU/driver optimization. */
#include <stdint.h>

#if defined(STENCIL_PROBE_DRIVER_ONLY)
void stencil_i8_probe(float *restrict d, const float *restrict a, int n);
#else
__attribute__((noinline))
void stencil_i8_probe(float *restrict d, const float *restrict a, int n) {
    for (int i = 0; i < n; ++i)
        d[i] = a[(int8_t)i] + a[(int8_t)(i + 1)];
}
#endif

#ifndef STENCIL_PROBE_KERNELS_ONLY
#include <stdio.h>
int main(void) {
    float input[257], output[128];
    volatile int boundary = 128;
    for (int i = 0; i < 257; ++i) input[i] = (float)i;
    stencil_i8_probe(output, input + 128, 128);
    printf("signed-cast got=%.0f expected=255 cast128=%d\n",
           (double)output[127], (int)(int8_t)boundary);
    return output[127] != 255.0f || (int8_t)boundary != -128;
}
#endif
