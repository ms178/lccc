#include <stdint.h>
#include <stdio.h>
#include <string.h>

__attribute__((noinline))
int ifconv_u32_to_i32_gep_guard(uint32_t x, int cond) {
    int buf[4] = {11, 22, 33, 44};
    uint32_t masked = x & 0x80000000u;
    int idx = (int)masked;
    if (cond) {
        return buf[idx & 3];
    }
    return 9;
}

__attribute__((noinline))
double strict_recip_high_xmm_pressure(const double *src, int n,
                                      double p0, double p1, double p2, double p3,
                                      double p4, double p5, double p6, double p7,
                                      double p8, double p9, double p10, double p11,
                                      double p12, double p13, double p14, double p15) {
    double s = p0 + p1 + p2 + p3 + p4 + p5 + p6 + p7 + p8 + p9 + p10 + p11 + p12 + p13 + p14 + p15;
    for (int i = 0; i < n; i++) {
        s += (1.0 / (double)(2 * i + 1)) * src[i];
    }
    return s;
}

int main(void) {
    double src[40];
    for (int i = 0; i < 40; i++) src[i] = (i & 1 ? -1.0 : 1.0) * (double)(i + 1) * 0.25;
    double r = strict_recip_high_xmm_pressure(src, 37, 1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16);
    uint64_t ur;
    memcpy(&ur, &r, 8);
    int g = ifconv_u32_to_i32_gep_guard(0xffffffffu, 0);
    printf("%d %016llx\n", g, (unsigned long long)ur);
    if (g != 9) return 1;
    return 0;
}
