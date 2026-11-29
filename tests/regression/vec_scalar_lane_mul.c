/* Regression test for SSE2 128-bit vector multiplies with scalar integer
 * constants (which lower to tiled .rodata lane constants or pxor zeroing).
 */
extern void abort(void);

typedef int v4si __attribute__((vector_size(16)));
typedef long long v2di __attribute__((vector_size(16)));

__attribute__((noinline)) v4si mul_v4si_c3(v4si v) {
    return v * 3;
}

__attribute__((noinline)) v4si mul_v4si_c0(v4si v) {
    return v * 0;
}

__attribute__((noinline)) v2di mul_v2di_c7(v2di v) {
    return 7 * v;
}

__attribute__((noinline)) v2di mul_v2di_c0(v2di v) {
    return v * 0;
}

int main(void) {
    v4si a = {1, -2, 100000, 0x1234567};
    v4si b = mul_v4si_c3(a);
    v4si z4 = mul_v4si_c0(a);
    if (b[0] != 3 || b[1] != -6 || b[2] != 300000 || b[3] != 3 * 0x1234567) abort();
    if (z4[0] != 0 || z4[1] != 0 || z4[2] != 0 || z4[3] != 0) abort();

    v2di d = {-5LL, 0x100000003LL};
    v2di e = mul_v2di_c7(d);
    v2di z2 = mul_v2di_c0(d);
    if (e[0] != -35LL || e[1] != 7LL * 0x100000003LL) abort();
    if (z2[0] != 0 || z2[1] != 0) abort();
    return 0;
}
