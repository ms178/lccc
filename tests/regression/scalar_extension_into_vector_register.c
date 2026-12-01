/* A sign- or zero-extended scalar on its way into a vector or MMX register.
 *
 * `movq %rax, %xmm0` and `movq %rax, %mm0` are spelled like the copy between
 * two general registers.  The x86-64 peephole that fuses a sign extension
 * with the copy behind it (`movslq %esi, %rax; movq %rax, %rcx` ->
 * `movslq %esi, %rcx`) matched the spelling alone and wrote
 * `movslq %esi, %xmm0`, which is no instruction: the 256-bit broadcast of an
 * `int` (`set1_epi64x((int)x)`) stopped the assembler ("operand type mismatch
 * for `movslq'") wherever it goes through an XMM register, that is on every
 * processor without AVX-512.  CI found it only on the runners that have none.
 *
 * Every function writes its vector through a pointer and returns a constant,
 * so `%rax` is overwritten right behind the move: the shape in which the
 * fusion fires.  The variants build the same file for SSE4.1, AVX2 and at
 * -O1/-O3. */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>

#define NOINLINE __attribute__((noinline))

typedef long long v2di __attribute__((vector_size(16)));
typedef unsigned long long v2du __attribute__((vector_size(16)));
typedef double v2df __attribute__((vector_size(16)));

NOINLINE int set1_128(__m128i *out, int x) { *out = _mm_set1_epi64x(x); return 7; }
NOINLINE int cvt_128(__m128i *out, int x) { *out = _mm_cvtsi64_si128(x); return 7; }
NOINLINE int set_128(__m128i *out, int x, short y) { *out = _mm_set_epi64x(x, y); return 7; }
NOINLINE int set_128_bytes(__m128i *out, signed char x, int y) { *out = _mm_set_epi64x(x, y); return 7; }
NOINLINE int cvt_sd(__m128d *out, __m128d v, int x) { *out = _mm_cvtsi64_sd(v, x); return 7; }
NOINLINE int cvt_ss(__m128 *out, __m128 v, short x) { *out = _mm_cvtsi64_ss(v, x); return 7; }
NOINLINE int gnu_pair(v2di *out, int x, signed char y) { *out = (v2di){x, y}; return 7; }
NOINLINE int gnu_splat(v2di *out, int x) { v2di v = {x, x}; *out = v; return 7; }
NOINLINE int gnu_lane(v2di *out, v2di v, short x) { v[1] = x; *out = v; return 7; }
NOINLINE int gnu_unsigned(v2du *out, unsigned x, unsigned char y) { *out = (v2du){x, y}; return 7; }
NOINLINE int gnu_double(v2df *out, int x) { *out = (v2df){x, x}; return 7; }
NOINLINE int mmx_cvt(long long *out, int x) {
    __m64 m = _mm_cvtsi64_m64(x);
    m = _mm_add_pi32(m, m);
    *out = _mm_cvtm64_si64(m);
    _mm_empty();
    return 7;
}
NOINLINE int mmx_set(long long *out, short x, short y) {
    __m64 m = _mm_set_pi32(x, y);
    *out = _mm_cvtm64_si64(m);
    _mm_empty();
    return 7;
}
#ifdef __SSE4_1__
NOINLINE int ins_128(__m128i *out, __m128i v, int x) { *out = _mm_insert_epi64(v, x, 1); return 7; }
#endif
#ifdef __AVX__
typedef long long v4di __attribute__((vector_size(32)));
NOINLINE int set1_256(__m256i *out, int x) { *out = _mm256_set1_epi64x(x); return 7; }
NOINLINE int set_256(__m256i *out, int a, short b, signed char c, int d) {
    *out = _mm256_set_epi64x(a, b, c, d);
    return 7;
}
NOINLINE int gnu_splat4(v4di *out, int x) { v4di v = {x, x, x, x}; *out = v; return 7; }
NOINLINE int gnu_four(v4di *out, int a, short b) { *out = (v4di){a, b, a, b}; return 7; }
#endif

/* The shape CI met: the scalar read back from memory inside a loop. */
NOINLINE void fill(void *p, unsigned long n, int seed) {
    unsigned char *b = p;
    for (unsigned long i = 0; i < n; i++) b[i] = (unsigned char)(seed * 37 + i * 101 + 0x80);
}
static unsigned long long mixed;
NOINLINE void mix(const void *p, unsigned long n) {
    const unsigned char *b = p;
    for (unsigned long i = 0; i < n; i++) mixed = mixed * 1099511628211ull ^ b[i];
}
NOINLINE void in_a_loop(void) {
    for (unsigned q = 0; q < 8; q++) {
        long long a0;
        fill(&a0, sizeof a0, (int)q);
        int x0 = (int)a0;
        __m128i r = _mm_set1_epi64x(x0);
        mix(&r, sizeof r);
#ifdef __AVX__
        __m256i w = _mm256_set1_epi64x(x0);
        mix(&w, sizeof w);
#endif
        signed char c0 = (signed char)a0;
        v2di g = {c0, x0};
        mix(&g, sizeof g);
    }
}

static void show(const char *name, int returned, const void *p, unsigned long n) {
    const unsigned char *b = p;
    printf("%-14s %d ", name, returned);
    for (unsigned long i = 0; i < n; i++) printf("%02x", b[i]);
    printf("\n");
}

int main(void) {
    static const int values[] = {0, 1, -1, 0x7fffffff, -0x7fffffff - 1, 0x12345678, -0x12345678, 255, -256};
    for (unsigned i = 0; i < sizeof values / sizeof values[0]; i++) {
        int x = values[i];
        short s = (short)(x * 3 + 1);
        signed char c = (signed char)(x - 5);
        __m128i a;
        __m128d d = _mm_set_pd(1.5, -2.5);
        __m128 f = _mm_set_ps(1.0f, 2.0f, 3.0f, 4.0f);
        v2di g, h = {11, 22};
        v2du u;
        v2df e;
        long long m;
        int r;
        r = set1_128(&a, x); show("set1_128", r, &a, sizeof a);
        r = cvt_128(&a, x); show("cvt_128", r, &a, sizeof a);
        r = set_128(&a, x, s); show("set_128", r, &a, sizeof a);
        r = set_128_bytes(&a, c, x); show("set_128_bytes", r, &a, sizeof a);
        r = cvt_sd(&d, d, x); show("cvt_sd", r, &d, sizeof d);
        r = cvt_ss(&f, f, s); show("cvt_ss", r, &f, sizeof f);
        r = gnu_pair(&g, x, c); show("gnu_pair", r, &g, sizeof g);
        r = gnu_splat(&g, x); show("gnu_splat", r, &g, sizeof g);
        r = gnu_lane(&g, h, s); show("gnu_lane", r, &g, sizeof g);
        r = gnu_unsigned(&u, (unsigned)x, (unsigned char)c); show("gnu_unsigned", r, &u, sizeof u);
        r = gnu_double(&e, x); show("gnu_double", r, &e, sizeof e);
        r = mmx_cvt(&m, x); show("mmx_cvt", r, &m, sizeof m);
        r = mmx_set(&m, s, (short)c); show("mmx_set", r, &m, sizeof m);
#ifdef __SSE4_1__
        r = ins_128(&a, _mm_set_epi64x(5, 6), x); show("ins_128", r, &a, sizeof a);
#endif
#ifdef __AVX__
        {
            __m256i w;
            v4di k;
            r = set1_256(&w, x); show("set1_256", r, &w, sizeof w);
            r = set_256(&w, x, s, c, -x); show("set_256", r, &w, sizeof w);
            r = gnu_splat4(&k, x); show("gnu_splat4", r, &k, sizeof k);
            r = gnu_four(&k, x, s); show("gnu_four", r, &k, sizeof k);
        }
#endif
    }
    in_a_loop();
    printf("loop %016llx\n", mixed);
    return 0;
}
