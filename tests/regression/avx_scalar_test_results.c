/* Scalar AVX flags stay scalar through widening and live GPR neighbours.
 * VTEST observes sign bits, VPTEST all bits; AVX2 must not be required. */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>

typedef float v4sf __attribute__((vector_size(16)));
typedef float v8sf __attribute__((vector_size(32)));
typedef double v2df __attribute__((vector_size(16)));
typedef double v4df __attribute__((vector_size(32)));
typedef long long v4di __attribute__((vector_size(32)));
#define NI __attribute__((noinline))

/* Unsigned arithmetic deliberately wraps. Keep all six seeds live across
 * the intrinsic, so assigning its result must not clobber another GPR. */
#define MIX(flag) (((uint64_t)(flag) << 40) ^ (s0 + 3*s1 + 5*s2 + 7*s3 + 11*s4 + 13*s5))
#define SEEDS uint64_t s0, uint64_t s1, uint64_t s2, uint64_t s3, uint64_t s4, uint64_t s5
#define DEFINE(name, vec, builtin) \
    NI uint64_t name(const vec *a, const vec *b, SEEDS) { \
        int flag = builtin(*a, *b); \
        return MIX(flag); \
    }
#define FAMILY(prefix, vec, suffix) \
    DEFINE(prefix##_z, vec, __builtin_ia32_vtestz##suffix) \
    DEFINE(prefix##_c, vec, __builtin_ia32_vtestc##suffix) \
    DEFINE(prefix##_nzc, vec, __builtin_ia32_vtestnzc##suffix)
FAMILY(ps128, v4sf, ps)
FAMILY(ps256, v8sf, ps256)
FAMILY(pd128, v2df, pd)
FAMILY(pd256, v4df, pd256)
DEFINE(pi256_z, v4di, __builtin_ia32_ptestz256)
DEFINE(pi256_c, v4di, __builtin_ia32_ptestc256)
DEFINE(pi256_nzc, v4di, __builtin_ia32_ptestnzc256)

NI uint64_t public_result(const void *a, const void *b) {
    __m256i x = _mm256_loadu_si256((const __m256i *)a);
    __m256i y = _mm256_loadu_si256((const __m256i *)b);
    return (uint64_t)_mm256_testz_si256(x, y) +
           ((uint64_t)_mm256_testc_si256(x, y) << 32) +
           ((uint64_t)_mm256_testnzc_si256(x, y) << 63);
}

#define ARGS s0, s1, s2, s3, s4, s5
#define CHECK(prefix, pa, pb, z, c) do { \
    if (prefix##_z(pa, pb, ARGS) != MIX(z) || \
        prefix##_c(pa, pb, ARGS) != MIX(c) || \
        prefix##_nzc(pa, pb, ARGS) != MIX(!(z) && !(c))) return 1; \
} while (0)

NI static int check(unsigned a, unsigned b, uint64_t seed) {
    union { uint32_t u[8]; v4sf v4; v8sf v8; } x, y;
    union { uint64_t u[4]; v2df v2; v4df v4; v4di vi; } p, q;
    uint64_t and_bits = 0, andn_bits = 0;
    for (unsigned i = 0; i < 8; ++i) {
        x.u[i] = (0x7f800001u + i) | (((a >> i) & 1u) << 31);
        y.u[i] = (0x7fc00021u + i) | (((b >> i) & 1u) << 31);
    }
    for (unsigned i = 0; i < 4; ++i) {
        p.u[i] = (UINT64_C(0x7ff0000000000001) + i) | ((uint64_t)((a >> i) & 1u) << 63);
        q.u[i] = (UINT64_C(0x7ff8000000000021) + i) | ((uint64_t)((b >> i) & 1u) << 63);
        and_bits |= p.u[i] & q.u[i];
        andn_bits |= ~p.u[i] & q.u[i];
    }
    uint64_t s0 = seed, s1 = seed ^ (seed >> 5), s2 = seed * 17;
    uint64_t s3 = ~seed, s4 = seed ^ UINT64_C(0x5a5a), s5 = seed + b;
    CHECK(ps128, &x.v4, &y.v4, (a & b & 15) == 0, (~a & b & 15) == 0);
    CHECK(ps256, &x.v8, &y.v8, (a & b) == 0, (~a & b) == 0);
    CHECK(pd128, &p.v2, &q.v2, (a & b & 3) == 0, (~a & b & 3) == 0);
    CHECK(pd256, &p.v4, &q.v4, (a & b & 15) == 0, (~a & b & 15) == 0);
    CHECK(pi256, &p.vi, &q.vi, and_bits == 0, andn_bits == 0);
    uint64_t packed = (uint64_t)(and_bits == 0) + ((uint64_t)(andn_bits == 0) << 32) +
                      ((uint64_t)(and_bits != 0 && andn_bits != 0) << 63);
    return public_result(&p.vi, &q.vi) != packed;
}

int main(void) {
    unsigned saved = _mm_getcsr();
    _mm_setcsr((saved | 0x1f80u) & ~63u);
    for (unsigned a = 0; a < 256; ++a) {
        for (unsigned b = 0; b < 256; ++b) {
            uint64_t seed = UINT64_C(0x9e3779b97f4a7c15) * (a + 3*b + 1);
            if (check(a, b, seed)) {
                _mm_setcsr(saved);
                return 1;
            }
        }
    }
    unsigned exceptions = _mm_getcsr() & 63u;
    _mm_setcsr(saved);
    if (exceptions) return 2;
    puts("AVX scalar flag widening and GPR neighbours passed");
    return 0;
}
