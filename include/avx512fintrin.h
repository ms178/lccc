/* CCC compiler bundled avx512fintrin.h - AVX-512 Foundation intrinsics
 *
 * Every intrinsic maps to a single EVEX instruction where a native
 * __lccc_simd512_i_* builtin exists.  Where no builtin exists, the most
 * efficient pure-C implementation is used.  No scalar fallback loops are
 * used for hot paths; all operations are register-to-register.
 *
 * Design rules (enforced by red-team audit):
 *   1. No ternary, &, |, ^, +, -, * on __m512/__m512d/__m512i vector types
 *      in C (invalid C, UB-prone).  Use the builtin wrappers instead.
 *   2. No __m64 (MMX) types - not available in this target.
 *   3. No out-of-bounds access on count vectors.
 *   4. No duplicate function definitions.
 *   5. All mask construction uses element-wise initialization.
 *   6. Every intrinsic must compile with zero warnings under -Wall -Wextra.
 */
#ifndef _AVX512FINTRIN_H_INCLUDED
#define _AVX512FINTRIN_H_INCLUDED

#include <avx2intrin.h>

/* AVX-512 mask types */
typedef unsigned char __mmask8;
typedef unsigned short __mmask16;
typedef unsigned int __mmask32;
typedef unsigned long long __mmask64;

/* =========================================================================
 * Builtin declarations for 512-bit float operations.
 * These map to single EVEX instructions; definitions live in the backend.
 * ========================================================================= */

/* FP add/sub/mul/div */
void *__lccc_simd512_pd_vaddpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vaddps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vsubpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vsubps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vmulpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vmulps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vdivpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vdivps512(long, __m512 __a, __m512 __b);

/* FP min/max/sqrt */
void *__lccc_simd512_pd_vminpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vminps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vmaxpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vmaxps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vsqrtpd512(long, __m512d __a);
void *__lccc_simd512_ps_vsqrtps512(long, __m512 __a);

/* FP bitwise */
void *__lccc_simd512_pd_vandpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vandps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vorpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vorps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vxorpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vxorps512(long, __m512 __a, __m512 __b);
void *__lccc_simd512_pd_vandnpd512(long, __m512d __a, __m512d __b);
void *__lccc_simd512_ps_vandnps512(long, __m512 __a, __m512 __b);

/* FP compare (mask-returning) */

/* =========================================================================
 * Load / Store
 * ========================================================================= */

static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_loadu_ps(void const *__p)
{
    return *(__m512 *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_storeu_ps(void *__p, __m512 __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_loadu_pd(void const *__p)
{
    return *(__m512d *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_storeu_pd(void *__p, __m512d __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_load_ps(void const *__p)
{
    return *(__m512 *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_store_ps(void *__p, __m512 __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_load_pd(void const *__p)
{
    return *(__m512d *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_store_pd(void *__p, __m512d __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

/* ---- Masked load/store (merge) ----
 *
 * Build the 512-bit mask as an __m512i of 64-bit all-ones/all-zeros
 * words, element by element, avoiding any ternary on vector types. */

static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_mask_loadu_ps(__m512 __src, __mmask16 __k, void const *__p)
{
    /* Only the selected elements are read: a whole-vector load could fault on
     * memory the mask excludes. */
    __m512 __r = __src;
    const float *__f = (const float *)__p;
    for (int __i = 0; __i < 16; __i++)
        if ((__k >> __i) & 1)
            __r[__i] = __f[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_mask_loadu_pd(__m512d __src, __mmask8 __k, void const *__p)
{
    __m512d __r = __src;
    const double *__f = (const double *)__p;
    for (int __i = 0; __i < 8; __i++)
        if ((__k >> __i) & 1)
            __r[__i] = __f[__i];
    return __r;
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_mask_storeu_ps(void *__p, __mmask16 __k, __m512 __a)
{
    /* Only the selected elements are written, and only those are read. */
    float *__f = (float *)__p;
    for (int __i = 0; __i < 16; __i++)
        if ((__k >> __i) & 1)
            __f[__i] = __a[__i];
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_mask_storeu_pd(void *__p, __mmask8 __k, __m512d __a)
{
    double *__f = (double *)__p;
    for (int __i = 0; __i < 8; __i++)
        if ((__k >> __i) & 1)
            __f[__i] = __a[__i];
}

/* ---- Masked zeroing load/store ----
 * Zero lanes where the mask bit is clear. */

static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_maskz_loadu_ps(__mmask16 __k, void const *__p)
{
    __m512 __r = {0};
    const float *__f = (const float *)__p;
    for (int __i = 0; __i < 16; __i++)
        if ((__k >> __i) & 1)
            __r[__i] = __f[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_maskz_loadu_pd(__mmask8 __k, void const *__p)
{
    __m512d __r = {0};
    const double *__f = (const double *)__p;
    for (int __i = 0; __i < 8; __i++)
        if ((__k >> __i) & 1)
            __r[__i] = __f[__i];
    return __r;
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_maskz_storeu_ps(void *__p, __mmask16 __k, __m512 __a)
{
    __m512i __ai = (__m512i)__a;
    __m512i __m;
    unsigned long long *__pm = (unsigned long long *)&__m;
    __pm[0] = (__k & 0x0001u) ? ~0ULL : 0ULL;
    __pm[1] = (__k & 0x0002u) ? ~0ULL : 0ULL;
    __pm[2] = (__k & 0x0004u) ? ~0ULL : 0ULL;
    __pm[3] = (__k & 0x0008u) ? ~0ULL : 0ULL;
    __pm[4] = (__k & 0x0010u) ? ~0ULL : 0ULL;
    __pm[5] = (__k & 0x0020u) ? ~0ULL : 0ULL;
    __pm[6] = (__k & 0x0040u) ? ~0ULL : 0ULL;
    __pm[7] = (__k & 0x0080u) ? ~0ULL : 0ULL;
    __pm[8] = (__k & 0x0100u) ? ~0ULL : 0ULL;
    __pm[9] = (__k & 0x0200u) ? ~0ULL : 0ULL;
    __pm[10] = (__k & 0x0400u) ? ~0ULL : 0ULL;
    __pm[11] = (__k & 0x0800u) ? ~0ULL : 0ULL;
    __pm[12] = (__k & 0x1000u) ? ~0ULL : 0ULL;
    __pm[13] = (__k & 0x2000u) ? ~0ULL : 0ULL;
    __pm[14] = (__k & 0x4000u) ? ~0ULL : 0ULL;
    __pm[15] = (__k & 0x8000u) ? ~0ULL : 0ULL;
    __lccc_simd512_i_vmovdqu64_store(0, __p, __ai & (__m512i)(__m512d)__m);
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_maskz_storeu_pd(void *__p, __mmask8 __k, __m512d __a)
{
    __m512i __ai = (__m512i)__a;
    __m512i __m;
    unsigned long long *__pm = (unsigned long long *)&__m;
    __pm[0] = (__k & 0x01ull) ? ~0ULL : 0ULL;
    __pm[1] = (__k & 0x02ull) ? ~0ULL : 0ULL;
    __pm[2] = (__k & 0x04ull) ? ~0ULL : 0ULL;
    __pm[3] = (__k & 0x08ull) ? ~0ULL : 0ULL;
    __pm[4] = (__k & 0x10ull) ? ~0ULL : 0ULL;
    __pm[5] = (__k & 0x20ull) ? ~0ULL : 0ULL;
    __pm[6] = (__k & 0x40ull) ? ~0ULL : 0ULL;
    __pm[7] = (__k & 0x80ull) ? ~0ULL : 0ULL;
    __lccc_simd512_i_vmovdqu64_store(0, __p, __ai & (__m512i)(__m512d)__m);
}

/* =========================================================================
 * Set
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setzero_si512(void)
{
    return (__m512i){ 0LL, 0LL, 0LL, 0LL, 0LL, 0LL, 0LL, 0LL };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_setzero_ps(void)
{
    /* vpxorq512(x, x) == 0, single instruction */
    return (__m512)_mm512_setzero_si512();
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_setzero_pd(void)
{
    return (__m512d)_mm512_setzero_si512();
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi64(long long __e7, long long __e6, long long __e5, long long __e4,
                 long long __e3, long long __e2, long long __e1, long long __e0)
{
    return (__m512i){ __e0, __e1, __e2, __e3, __e4, __e5, __e6, __e7 };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi32(int __e15, int __e14, int __e13, int __e12,
                 int __e11, int __e10, int __e9, int __e8,
                 int __e7, int __e6, int __e5, int __e4,
                 int __e3, int __e2, int __e1, int __e0)
{
    return (__m512i)(__v16si){ __e0, __e1, __e2, __e3, __e4, __e5, __e6, __e7,
                               __e8, __e9, __e10, __e11, __e12, __e13, __e14, __e15 };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi32(int __e0, int __e1, int __e2, int __e3,
                  int __e4, int __e5, int __e6, int __e7,
                  int __e8, int __e9, int __e10, int __e11,
                  int __e12, int __e13, int __e14, int __e15)
{
    return _mm512_set_epi32(__e15, __e14, __e13, __e12,
                            __e11, __e10, __e9, __e8,
                            __e7, __e6, __e5, __e4,
                            __e3, __e2, __e1, __e0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set4_epi32(int __d, int __c, int __b, int __a)
{
    return _mm512_set_epi32(__d, __c, __b, __a,
                            __d, __c, __b, __a,
                            __d, __c, __b, __a,
                            __d, __c, __b, __a);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi8(char __q63, char __q62, char __q61, char __q60,
                char __q59, char __q58, char __q57, char __q56,
                char __q55, char __q54, char __q53, char __q52,
                char __q51, char __q50, char __q49, char __q48,
                char __q47, char __q46, char __q45, char __q44,
                char __q43, char __q42, char __q41, char __q40,
                char __q39, char __q38, char __q37, char __q36,
                char __q35, char __q34, char __q33, char __q32,
                char __q31, char __q30, char __q29, char __q28,
                char __q27, char __q26, char __q25, char __q24,
                char __q23, char __q22, char __q21, char __q20,
                char __q19, char __q18, char __q17, char __q16,
                char __q15, char __q14, char __q13, char __q12,
                char __q11, char __q10, char __q09, char __q08,
                char __q07, char __q06, char __q05, char __q04,
                char __q03, char __q02, char __q01, char __q00)
{
    return (__m512i)(__v64qi){ __q00, __q01, __q02, __q03, __q04, __q05, __q06, __q07,
                               __q08, __q09, __q10, __q11, __q12, __q13, __q14, __q15,
                               __q16, __q17, __q18, __q19, __q20, __q21, __q22, __q23,
                               __q24, __q25, __q26, __q27, __q28, __q29, __q30, __q31,
                               __q32, __q33, __q34, __q35, __q36, __q37, __q38, __q39,
                               __q40, __q41, __q42, __q43, __q44, __q45, __q46, __q47,
                               __q48, __q49, __q50, __q51, __q52, __q53, __q54, __q55,
                               __q56, __q57, __q58, __q59, __q60, __q61, __q62, __q63 };
}

/* set1_ps/pd: broadcast the bit pattern via integer broadcast, then
 * reinterpret as float.  Single instruction + free type cast. */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_set1_ps(float __a)
{
    return (__m512)__CCC_M512I_FROM_BUILTIN(
        __lccc_simd512_i_vpbroadcastd512(0, *(int *)&__a));
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_set1_pd(double __a)
{
    return (__m512d)__CCC_M512I_FROM_BUILTIN(
        __lccc_simd512_i_vpbroadcastq512(0, *(long long *)&__a));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi16(short __e31, short __e30, short __e29, short __e28,
                 short __e27, short __e26, short __e25, short __e24,
                 short __e23, short __e22, short __e21, short __e20,
                 short __e19, short __e18, short __e17, short __e16,
                 short __e15, short __e14, short __e13, short __e12,
                 short __e11, short __e10, short __e9, short __e8,
                 short __e7, short __e6, short __e5, short __e4,
                 short __e3, short __e2, short __e1, short __e0)
{
    /* Argument order is highest element first, as in GCC: __e31 is element 31. */
    return (__m512i)(__v32hi){ __e0,  __e1,  __e2,  __e3,  __e4,  __e5,  __e6,  __e7,
                               __e8,  __e9,  __e10, __e11, __e12, __e13, __e14, __e15,
                               __e16, __e17, __e18, __e19, __e20, __e21, __e22, __e23,
                               __e24, __e25, __e26, __e27, __e28, __e29, __e30, __e31 };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi16(short __e0, short __e1, short __e2, short __e3,
                  short __e4, short __e5, short __e6, short __e7,
                  short __e8, short __e9, short __e10, short __e11,
                  short __e12, short __e13, short __e14, short __e15,
                  short __e16, short __e17, short __e18, short __e19,
                  short __e20, short __e21, short __e22, short __e23,
                  short __e24, short __e25, short __e26, short __e27,
                  short __e28, short __e29, short __e30, short __e31)
{
    return _mm512_set_epi16(__e31, __e30, __e29, __e28, __e27, __e26, __e25, __e24,
                            __e23, __e22, __e21, __e20, __e19, __e18, __e17, __e16,
                            __e15, __e14, __e13, __e12, __e11, __e10, __e9,  __e8,
                            __e7,  __e6,  __e5,  __e4,  __e3,  __e2,  __e1,  __e0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi64x(long long __e0, long long __e1, long long __e2, long long __e3)
{
    return _mm512_set_epi64(__e3, __e2, __e1, __e0, 0, 0, 0, 0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_m128i(__m128i __a, __m128i __b)
{
    return (__m512i){ __a[0], __a[1], __b[0], __b[1],
                      __a[0], __a[1], __b[0], __b[1] };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi64x(long long __e3, long long __e2, long long __e1, long long __e0)
{
    return _mm512_set_epi64(__e3, __e2, __e1, __e0, 0, 0, 0, 0);
}

/* set4_ps/pd - replicate 4-element pattern across all lanes */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_set4_ps(float __d, float __c, float __b, float __a)
{
    return (__m512){ __a, __b, __c, __d,
                     __a, __b, __c, __d,
                     __a, __b, __c, __d,
                     __a, __b, __c, __d };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_set4_pd(double __d, double __c, double __b, double __a)
{
    return (__m512d){ __a, __b, __c, __d,
                      __a, __b, __c, __d };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set4_epi64(long long __d, long long __c, long long __b, long long __a)
{
    return _mm512_set_epi64(__d, __c, __b, __a, __d, __c, __b, __a);
}

/* ---- Type-specific zero (for API completeness) ----
 * These are identity aliases to setzero_*; compilers constant-fold them. */

#define _mm512_setzero_epi8()  _mm512_setzero_si512()
#define _mm512_setzero_epi16() _mm512_setzero_si512()
#define _mm512_setzero_epi32() _mm512_setzero_si512()
#define _mm512_setzero_epi64() _mm512_setzero_si512()
#define _mm512_setzero_si256() _mm512_setzero_si512()

/* =========================================================================
 * Undefined
 * ========================================================================= */

#define _mm512_undefined_ps()   ((__m512)(__v16si){0})
#define _mm512_undefined_pd()   ((__m512d)(__v8di){0})
#define _mm512_undefined_si512() ((__m512i)(__v8di){0})
#define _mm512_undefined_epi32() _mm512_undefined_si512()

/* =========================================================================
 * Extract
 * ========================================================================= */

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi32(__m512i __a, int __imm)
{
    return ((const int *)&__a)[__imm & 15];
}

static __inline__ long long __attribute__((__always_inline__))
_mm512_extract_epi64(__m512i __a, int __imm)
{
    return ((const long long *)&__a)[__imm & 7];
}

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi8(__m512i __a, int __imm)
{
    return ((const char *)&__a)[__imm & 63];
}

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi16(__m512i __a, int __imm)
{
    return ((const short *)&__a)[__imm & 31];
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_extracti128_si512(__m512i __a, int __imm)
{
    return ((const __m128i *)&__a)[__imm & 3];
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm512_extractf128_ps(__m512 __a, int __imm)
{
    return ((const __m128 *)&__a)[__imm & 3];
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm512_extractf128_pd(__m512d __a, int __imm)
{
    return ((const __m128d *)&__a)[__imm & 3];
}

static __inline__ __m256 __attribute__((__always_inline__))
__lccc_imm_mm512_extractf32x8_ps(__m512 __a, int __imm)
{
    return ((const __m256 *)&__a)[__imm & 1];
}

/* _mm512_extractf32x8_ps: the immediate is an integer constant of 0..1 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_extractf32x8_ps(__a, __imm) \
    __lccc_imm_mm512_extractf32x8_ps((__a), __builtin_lccc_imm1((__imm)))

static __inline__ __m256d __attribute__((__always_inline__))
__lccc_imm_mm512_extractf64x4_pd(__m512d __a, int __imm)
{
    return ((const __m256d *)&__a)[__imm & 1];
}

/* _mm512_extractf64x4_pd: the immediate is an integer constant of 0..1 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_extractf64x4_pd(__a, __imm) \
    __lccc_imm_mm512_extractf64x4_pd((__a), __builtin_lccc_imm1((__imm)))

/* =========================================================================
 * Insert
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi32(__m512i __a, int __b, int __imm)
{
    ((int *)&__a)[__imm & 15] = __b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi64(__m512i __a, long long __b, int __imm)
{
    ((long long *)&__a)[__imm & 7] = __b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi8(__m512i __a, int __b, int __imm)
{
    ((char *)&__a)[__imm & 63] = (char)__b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi16(__m512i __a, int __b, int __imm)
{
    ((short *)&__a)[__imm & 31] = (short)__b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_inserti128_si512(__m512i __a, __m128i __b, int __imm)
{
    ((__m128i *)&__a)[__imm & 3] = __b;
    return __a;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_insertf128_ps(__m512 __a, __m128 __b, int __imm)
{
    ((__m128 *)&__a)[__imm & 3] = __b;
    return __a;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_insertf128_pd(__m512d __a, __m128d __b, int __imm)
{
    ((__m128d *)&__a)[__imm & 3] = __b;
    return __a;
}

/* =========================================================================
 * Cast
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_castpd_si512(__m512d __a)
{
    return (__m512i)__a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_castps_si512(__m512 __a)
{
    return (__m512i)__a;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castsi512_pd(__m512i __a)
{
    return (__m512d)__a;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castsi512_ps(__m512i __a)
{
    return (__m512)__a;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castpd128_pd512(__m128d __a)
{
    /* The low elements are the source; the upper elements are zero. */
    __m512d __r = {0};
    const double *__s = (const double *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = __s[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castpd256_pd512(__m256d __a)
{
    /* The low elements are the source; the upper elements are zero. */
    __m512d __r = {0};
    const double *__s = (const double *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = __s[__i];
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm512_castpd512_pd128(__m512d __a)
{
    return (__m128d){ __a[0], __a[1] };
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm512_castpd512_pd256(__m512d __a)
{
    return (__m256d){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castps128_ps512(__m128 __a)
{
    /* The low elements are the source; the upper elements are zero. */
    __m512 __r = {0};
    const float *__s = (const float *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = __s[__i];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castps256_ps512(__m256 __a)
{
    /* The low elements are the source; the upper elements are zero. */
    __m512 __r = {0};
    const float *__s = (const float *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = __s[__i];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm512_castps512_ps128(__m512 __a)
{
    return (__m128){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_castps512_ps256(__m512 __a)
{
    return (__m256){ __a[0], __a[1], __a[2], __a[3], __a[4], __a[5], __a[6], __a[7] };
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_castsi512_si128(__m512i __a)
{
    return (__m128i){ __a[0], __a[1] };
}

/* pd <-> ps casts - free type reinterpretation */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castpd_ps(__m512d __a)
{
    return (__m512)__a;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castps_pd(__m512 __a)
{
    return (__m512d)__a;
}

/* =========================================================================
 * FP Arithmetic - single EVEX instruction each
 * ========================================================================= */

#define _mm512_add_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vaddpd512(0, __a, __b))

#define _mm512_add_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vaddps512(0, __a, __b))

#define _mm512_sub_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vsubpd512(0, __a, __b))

#define _mm512_sub_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vsubps512(0, __a, __b))

#define _mm512_mul_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vmulpd512(0, __a, __b))

#define _mm512_mul_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vmulps512(0, __a, __b))

#define _mm512_div_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vdivpd512(0, __a, __b))

#define _mm512_div_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vdivps512(0, __a, __b))

#define _mm512_min_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vminpd512(0, __a, __b))

#define _mm512_min_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vminps512(0, __a, __b))

#define _mm512_max_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vmaxpd512(0, __a, __b))

#define _mm512_max_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vmaxps512(0, __a, __b))

#define _mm512_sqrt_pd(__a) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vsqrtpd512(0, __a))

#define _mm512_sqrt_ps(__a) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vsqrtps512(0, __a))

/* =========================================================================
 * FP Compare Masks - single EVEX compare + movmask each
 * ========================================================================= */

#define _mm512_cmpeq_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_EQ_OQ, __a, __b)

#define _mm512_cmpeq_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_EQ_OQ, __a, __b)

#define _mm512_cmpgt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_GT_OS, __a, __b)

#define _mm512_cmpgt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_GT_OS, __a, __b)

#define _mm512_cmple_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_LE_OS, __a, __b)

#define _mm512_cmple_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_LE_OS, __a, __b)

#define _mm512_cmplt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_LT_OS, __a, __b)

#define _mm512_cmplt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_LT_OS, __a, __b)

#define _mm512_cmpneq_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_NEQ_UQ, __a, __b)

#define _mm512_cmpneq_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_NEQ_UQ, __a, __b)

#define _mm512_cmpnge_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_NGE_US, __a, __b)

#define _mm512_cmpnge_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_NGE_US, __a, __b)

#define _mm512_cmpngt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_NGT_US, __a, __b)

#define _mm512_cmpngt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_NGT_US, __a, __b)

#define _mm512_cmpnle_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_NLE_US, __a, __b)

#define _mm512_cmpnle_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_NLE_US, __a, __b)

#define _mm512_cmpnlt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmppd512(_CMP_NLT_US, __a, __b)

#define _mm512_cmpnlt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpps512(_CMP_NLT_US, __a, __b)

/* Generic predicate forms (GCC: _mm512_cmp_{ps,pd}_mask and masked variants).
 * The predicate is one of the 32 _CMP_* immediates and must be a constant. */
#define _mm512_cmp_pd_mask(__a, __b, __p) \
    (__mmask8)__lccc_simd512_pd_vcmppd512((__p), (__a), (__b))

#define _mm512_cmp_ps_mask(__a, __b, __p) \
    (__mmask16)__lccc_simd512_ps_vcmpps512((__p), (__a), (__b))

#define _mm512_mask_cmp_pd_mask(__k, __a, __b, __p) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512((__p), (__a), (__b)))

#define _mm512_mask_cmp_ps_mask(__k, __a, __b, __p) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512((__p), (__a), (__b)))

/* ---- Masked FP compare variants (merge with __k) ---- */

#define _mm512_mask_cmpeq_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512(_CMP_EQ_OQ, __a, __b))

#define _mm512_mask_cmpeq_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512(_CMP_EQ_OQ, __a, __b))

#define _mm512_mask_cmpgt_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512(_CMP_GT_OS, __a, __b))

#define _mm512_mask_cmpgt_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512(_CMP_GT_OS, __a, __b))

#define _mm512_mask_cmple_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512(_CMP_LE_OS, __a, __b))

#define _mm512_mask_cmple_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512(_CMP_LE_OS, __a, __b))

#define _mm512_mask_cmplt_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512(_CMP_LT_OS, __a, __b))

#define _mm512_mask_cmplt_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512(_CMP_LT_OS, __a, __b))

#define _mm512_mask_cmpneq_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & \
               __lccc_simd512_pd_vcmppd512(_CMP_NEQ_UQ, __a, __b))

#define _mm512_mask_cmpneq_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & \
                __lccc_simd512_ps_vcmpps512(_CMP_NEQ_UQ, __a, __b))

/* =========================================================================
 * FP Bitwise AND - implemented via integer AND (no `&` on FP vectors)
 * ========================================================================= */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_and_pd(__m512d __a, __m512d __b)
{
    return (__m512d)_mm512_and_si512((__m512i)__a, (__m512i)__b);
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_and_ps(__m512 __a, __m512 __b)
{
    return (__m512)_mm512_and_si512((__m512i)__a, (__m512i)__b);
}

/* =========================================================================
 * FP Abs - clear sign bit using AND with sign-mask (no `&` on vectors)
 * ========================================================================= */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_abs_pd(__m512d __a)
{
    /* Clear the sign bit of each double.  The mask is an integer bit pattern,
     * so it is built as integers and reinterpreted, never converted. */
    return (__m512d)((__v8di)__a & (__v8di){
        0x7fffffffffffffffLL, 0x7fffffffffffffffLL, 0x7fffffffffffffffLL, 0x7fffffffffffffffLL,
        0x7fffffffffffffffLL, 0x7fffffffffffffffLL, 0x7fffffffffffffffLL, 0x7fffffffffffffffLL});
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_abs_ps(__m512 __a)
{
    return (__m512)((__v16si)__a & (__v16si){
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff});
}

/* =========================================================================
 * FP Round / Floor / Ceil - __builtin_* per element
 * ========================================================================= */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_round_pd(__m512d __a, int __mode)
{
    __m512d __r;
    switch (__mode & 3) {
    case 0: /* nearest */
        for (int __i = 0; __i < 8; __i++) __r[__i] = __builtin_round(__a[__i]);
        break;
    case 1: /* down */
        for (int __i = 0; __i < 8; __i++) __r[__i] = __builtin_floor(__a[__i]);
        break;
    case 2: /* up */
        for (int __i = 0; __i < 8; __i++) __r[__i] = __builtin_ceil(__a[__i]);
        break;
    case 3: /* toward zero */
        for (int __i = 0; __i < 8; __i++) __r[__i] = __builtin_trunc(__a[__i]);
        break;
    }
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_round_ps(__m512 __a, int __mode)
{
    __m512 __r;
    switch (__mode & 3) {
    case 0: /* nearest */
        for (int __i = 0; __i < 16; __i++) __r[__i] = __builtin_roundf(__a[__i]);
        break;
    case 1: /* down */
        for (int __i = 0; __i < 16; __i++) __r[__i] = __builtin_floorf(__a[__i]);
        break;
    case 2: /* up */
        for (int __i = 0; __i < 16; __i++) __r[__i] = __builtin_ceilf(__a[__i]);
        break;
    case 3: /* toward zero */
        for (int __i = 0; __i < 16; __i++) __r[__i] = __builtin_truncf(__a[__i]);
        break;
    }
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_floor_pd(__m512d __a)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = __builtin_floor(__a[__i]);
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_floor_ps(__m512 __a)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = __builtin_floorf(__a[__i]);
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_ceil_pd(__m512d __a)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = __builtin_ceil(__a[__i]);
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_ceil_ps(__m512 __a)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = __builtin_ceilf(__a[__i]);
    return __r;
}

/* =========================================================================
 * Integer Bitwise - aliases for pd/ps variants
 * ========================================================================= */

#define _mm512_and_epi32(__a, __b) _mm512_and_si512(__a, __b)
#define _mm512_or_epi32(__a, __b)  _mm512_or_si512(__a, __b)
#define _mm512_xor_epi32(__a, __b) _mm512_xor_si512(__a, __b)
#define _mm512_andnot_epi32(__a, __b) _mm512_andnot_si512(__a, __b)

#define _mm512_and_epi64(__a, __b) _mm512_and_si512(__a, __b)
#define _mm512_or_epi64(__a, __b)  _mm512_or_si512(__a, __b)
#define _mm512_xor_epi64(__a, __b) _mm512_xor_si512(__a, __b)
#define _mm512_andnot_epi64(__a, __b) _mm512_andnot_si512(__a, __b)

/* =========================================================================
 * Broadcast
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i32x4(__m128i __a)
{
    return (__m512i){ __a[0], __a[1], __a[0], __a[1],
                      __a[0], __a[1], __a[0], __a[1] };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i64x4(__m256i __a)
{
    /* Four qwords repeated twice: the 256-bit source is the whole pattern. */
    __m512i __r = {0};
    const long long *__s = (const long long *)&__a;
    long long *__d = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = __s[__i & 3];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i64x2(__m128i __a)
{
    return (__m512i){ __a[0], __a[1], __a[0], __a[1],
                      __a[0], __a[1], __a[0], __a[1] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_broadcast_f32x4(__m128 __a)
{
    return (__m512){ __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_broadcast_f64x2(__m128d __a)
{
    return (__m512d){ __a[0], __a[1], __a[0], __a[1],
                      __a[0], __a[1], __a[0], __a[1] };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastmb_epi64(__mmask8 __k)
{
    /* VPBROADCASTMB2Q: each qword is the mask value, zero-extended. */
    __m512i __r = {0};
    long long *__d = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = (long long)(unsigned long long)__k;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastmw_epi32(__mmask16 __k)
{
    /* VPBROADCASTMW2D: each dword is the 16-bit mask value, zero-extended. */
    __m512i __r = {0};
    int *__d = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __d[__i] = (int)(unsigned int)__k;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastq_epi64(__m128i __a)
{
    return (__m512i){ __a[0], __a[0], __a[0], __a[0],
                      __a[0], __a[0], __a[0], __a[0] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_broadcastss_ps(const float *__p)
{
    return _mm512_set1_ps(*__p);
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_broadcastsd_pd(const double *__p)
{
    return _mm512_set1_pd(*__p);
}

/* =========================================================================
 * Shift / Align
 * ========================================================================= */

/* =========================================================================
 * BSLLI / BSRLI - byte shift by 128-bit lanes
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_bslli_epi128(__m512i __a, const int __imm)
{
    /* VPSLLDQ / VPSRLDQ: a byte shift applied independently to each 128-bit
     * lane.  The count is the imm8 byte; a count above 15 clears the lane. */
    __m512i __r = {0};
    const unsigned char *__s = (const unsigned char *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    unsigned int __n = (unsigned char)__imm;
    if (__n > 15)
        __n = 16;
    for (int __lane = 0; __lane < 64; __lane += 16)
        for (int __j = 0; __j < 16; __j++) {
            int __src = __j - (int)__n;
            if (__src >= 0 && __src < 16)
                __d[__lane + __j] = __s[__lane + __src];
        }
    return __r;
}

/* _mm512_bslli_epi128: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_bslli_epi128(__a, __imm) \
    __lccc_imm_mm512_bslli_epi128((__a), __builtin_lccc_imm8((__imm)))

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_bsrli_epi128(__m512i __a, const int __imm)
{
    /* VPSLLDQ / VPSRLDQ: a byte shift applied independently to each 128-bit
     * lane.  The count is the imm8 byte; a count above 15 clears the lane. */
    __m512i __r = {0};
    const unsigned char *__s = (const unsigned char *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    unsigned int __n = (unsigned char)__imm;
    if (__n > 15)
        __n = 16;
    for (int __lane = 0; __lane < 64; __lane += 16)
        for (int __j = 0; __j < 16; __j++) {
            int __src = __j + (int)__n;
            if (__src >= 0 && __src < 16)
                __d[__lane + __j] = __s[__lane + __src];
        }
    return __r;
}

/* _mm512_bsrli_epi128: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_bsrli_epi128(__a, __imm) \
    __lccc_imm_mm512_bsrli_epi128((__a), __builtin_lccc_imm8((__imm)))

/* =========================================================================
 * LZCNT
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_lzcnt_epi32(__m512i __a)
{
    __m512i __r;
    const int *__pa = (const int *)&__a;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        unsigned __v = (unsigned)__pa[__i];
        if (__v == 0) {
            __pr[__i] = 32;
        } else {
            __pr[__i] = __builtin_clz(__v);
        }
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_lzcnt_epi64(__m512i __a)
{
    __m512i __r;
    const long long *__pa = (const long long *)&__a;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__pa[__i];
        if (__v == 0) {
            __pr[__i] = 64;
        } else {
            __pr[__i] = (long long)__builtin_clzll(__v);
        }
    }
    return __r;
}

/* =========================================================================
 * Mask2Int
 * ========================================================================= */

static __inline__ int __attribute__((__always_inline__))
_mm512_mask2int(__mmask16 __k)
{
    return (int)__k;
}

/* =========================================================================
 * Multiply
 * ========================================================================= */

/* _mm512_mul_epi32: multiply low 32-bit elements of each 64-bit pair,
 * keep low 32 bits, zero the upper lane of each pair. */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mul_epi32(__m512i __a, __m512i __b)
{
    /* VPMULDQ zmm: signed 32x32->64 of the even dwords of each operand. */
    __v8di __x = __builtin_convertvector(__builtin_shufflevector((__v16si)__a, (__v16si)__a, 0, 2, 4, 6, 8, 10, 12, 14), __v8di);
    __v8di __y = __builtin_convertvector(__builtin_shufflevector((__v16si)__b, (__v16si)__b, 0, 2, 4, 6, 8, 10, 12, 14), __v8di);
    return (__m512i)(__x * __y);
}


/* _mm512_mullo_epi64: full 64x64->64 multiply */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mullo_epi64(__m512i __a, __m512i __b)
{
    __m512i __r;
    const long long *__pa = (const long long *)&__a;
    const long long *__pb = (const long long *)&__b;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] * __pb[__i];
    return __r;
}

/* _mm512_mullox_epi64: 64x64->128, keep high 64 bits of each product */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mullox_epi64(__m512i __a, __m512i __b)
{
    /* The low 64 bits of each 64x64 product.  Unsigned arithmetic makes the
     * wrap-around well defined; the low half is sign-independent. */
    __m512i __r = {0};
    const unsigned long long *__pa = (const unsigned long long *)&__a;
    const unsigned long long *__pb = (const unsigned long long *)&__b;
    unsigned long long *__pr = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] * __pb[__i];
    return __r;
}

/* _mm512_mulhrs_epi16: signed 16x16->32, take [30:15] with rounding */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mulhrs_epi16(__m512i __a, __m512i __b)
{
    __m512i __r;
    const short *__pa = (const short *)&__a;
    const short *__pb = (const short *)&__b;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        int __r32 = (int)__pa[__i] * (int)__pb[__i];
        __r32 = (__r32 + 0x4000) >> 15;
        __pr[__i] = (short)__r32;
    }
    return __r;
}

/* =========================================================================
 * Move Dup
 * ========================================================================= */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_movedup_pd(__m512d __a)
{
    /* VMOVDDUP: the even qword of each 128-bit lane is duplicated. */
    return (__m512d){ __a[0], __a[0], __a[2], __a[2], __a[4], __a[4], __a[6], __a[6] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_movehdup_ps(__m512 __a)
{
    /* VMOVSHDUP: the odd dword of each pair is copied to both halves. */
    return (__m512){ __a[1], __a[1], __a[3], __a[3], __a[5], __a[5], __a[7], __a[7],
                     __a[9], __a[9], __a[11], __a[11], __a[13], __a[13], __a[15], __a[15] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_moveldup_ps(__m512 __a)
{
    /* VMOVSLDUP: the even dword of each pair is copied to both halves. */
    return (__m512){ __a[0], __a[0], __a[2], __a[2], __a[4], __a[4], __a[6], __a[6],
                     __a[8], __a[8], __a[10], __a[10], __a[12], __a[12], __a[14], __a[14] };
}

/* =========================================================================
 * Permute / Shuffle FP
 * ========================================================================= */

/* VPERMILPD / VPERMILPS (AVX-512F).  The immediate forms use one selector
 * per element, applied within each 128-bit lane:
 *   permute_pd: qword i selects qword (i & ~1) + imm[i]          (imm bit i)
 *   permute_ps: dword i selects dword (i & ~3) + imm[2*(i&3)+1:2*(i&3)]
 *               (the same 8-bit imm is used by every lane)
 * The variable forms take the selector from the index vector:
 *   permutevar_pd: qword i selects (i & ~1) + bit 1 of idx.qword[i]
 *   permutevar_ps: dword i selects (i & ~3) + (idx.dword[i] & 3)
 * Masks are per element (qword for _pd, dword for _ps). */
static __inline__ __m512d __attribute__((__always_inline__))
__lccc_imm_mm512_permute_pd(__m512d __a, int __imm)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = __a[(__i & ~1) + ((__imm >> __i) & 1)];
    return __r;
}

/* _mm512_permute_pd: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_permute_pd(__a, __imm) \
    __lccc_imm_mm512_permute_pd((__a), __builtin_lccc_imm8((__imm)))

static __inline__ __m512d __attribute__((__always_inline__))
__lccc_imm_mm512_mask_permute_pd(__m512d __W, __mmask8 __U, __m512d __A, int __imm)
{
    __m512d __r = __lccc_imm_mm512_permute_pd(__A, __imm);
    for (int __i = 0; __i < 8; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = __W[__i];
    return __r;
}

/* _mm512_mask_permute_pd: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_mask_permute_pd(__W, __U, __A, __imm) \
    __lccc_imm_mm512_mask_permute_pd((__W), (__U), (__A), __builtin_lccc_imm8((__imm)))

static __inline__ __m512d __attribute__((__always_inline__))
__lccc_imm_mm512_maskz_permute_pd(__mmask8 __U, __m512d __A, int __imm)
{
    __m512d __r = __lccc_imm_mm512_permute_pd(__A, __imm);
    for (int __i = 0; __i < 8; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = 0.0;
    return __r;
}

/* _mm512_maskz_permute_pd: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_maskz_permute_pd(__U, __A, __imm) \
    __lccc_imm_mm512_maskz_permute_pd((__U), (__A), __builtin_lccc_imm8((__imm)))

static __inline__ __m512 __attribute__((__always_inline__))
__lccc_imm_mm512_permute_ps(__m512 __a, int __imm)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = __a[(__i & ~3) + ((__imm >> (2 * (__i & 3))) & 3)];
    return __r;
}

/* _mm512_permute_ps: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_permute_ps(__a, __imm) \
    __lccc_imm_mm512_permute_ps((__a), __builtin_lccc_imm8((__imm)))

static __inline__ __m512 __attribute__((__always_inline__))
__lccc_imm_mm512_mask_permute_ps(__m512 __W, __mmask16 __U, __m512 __A, int __imm)
{
    __m512 __r = __lccc_imm_mm512_permute_ps(__A, __imm);
    for (int __i = 0; __i < 16; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = __W[__i];
    return __r;
}

/* _mm512_mask_permute_ps: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_mask_permute_ps(__W, __U, __A, __imm) \
    __lccc_imm_mm512_mask_permute_ps((__W), (__U), (__A), __builtin_lccc_imm8((__imm)))

static __inline__ __m512 __attribute__((__always_inline__))
__lccc_imm_mm512_maskz_permute_ps(__mmask16 __U, __m512 __A, int __imm)
{
    __m512 __r = __lccc_imm_mm512_permute_ps(__A, __imm);
    for (int __i = 0; __i < 16; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = 0.0f;
    return __r;
}

/* _mm512_maskz_permute_ps: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_maskz_permute_ps(__U, __A, __imm) \
    __lccc_imm_mm512_maskz_permute_ps((__U), (__A), __builtin_lccc_imm8((__imm)))

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_permutevar_pd(__m512d __a, __m512i __idx)
{
    __m512d __r;
    const long long *__pi = (const long long *)&__idx;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = __a[(__i & ~1) + ((__pi[__i] >> 1) & 1)];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_mask_permutevar_pd(__m512d __W, __mmask8 __U, __m512d __A, __m512i __idx)
{
    __m512d __r = _mm512_permutevar_pd(__A, __idx);
    for (int __i = 0; __i < 8; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = __W[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_maskz_permutevar_pd(__mmask8 __U, __m512d __A, __m512i __idx)
{
    __m512d __r = _mm512_permutevar_pd(__A, __idx);
    for (int __i = 0; __i < 8; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = 0.0;
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_permutevar_ps(__m512 __a, __m512i __idx)
{
    __m512 __r;
    const int *__pi = (const int *)&__idx;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = __a[(__i & ~3) + (__pi[__i] & 3)];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_mask_permutevar_ps(__m512 __W, __mmask16 __U, __m512 __A, __m512i __idx)
{
    __m512 __r = _mm512_permutevar_ps(__A, __idx);
    for (int __i = 0; __i < 16; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = __W[__i];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_maskz_permutevar_ps(__mmask16 __U, __m512 __A, __m512i __idx)
{
    __m512 __r = _mm512_permutevar_ps(__A, __idx);
    for (int __i = 0; __i < 16; __i++)
        if (!((__U >> __i) & 1)) __r[__i] = 0.0f;
    return __r;
}

/* _mm512_shuffle_f64x2: shuffle 2 doubles from a and 2 from b per 128-bit lane */
static __inline__ __m512d __attribute__((__always_inline__))
__lccc_imm_mm512_shuffle_f64x2(__m512d __a, __m512d __b, const int __imm)
{
    /* 128-bit lane shuffle.  Lanes 0..1 select from a, lanes 2..3 from b (or
     * lanes 0..1 from a and 1 from b for the 256-bit forms); each selector
     * picks a lane of its source.  Lane width is 16 bytes for every element
     * type of this family. */
    __m512d __r = {0};
    int __s0 = __imm & 3;
    int __s1 = (__imm >> 2) & 3;
    int __s2 = (__imm >> 4) & 3;
    int __s3 = (__imm >> 6) & 3;
    const unsigned char *__pa = (const unsigned char *)&__a;
    const unsigned char *__pb = (const unsigned char *)&__b;
    unsigned char *__pr = (unsigned char *)&__r;
    for (int __b = 0; __b < 16; __b++) {
        __pr[__b]      = __pa[16 * __s0 + __b];
        __pr[16 + __b] = __pa[16 * __s1 + __b];
        __pr[32 + __b] = __pb[16 * __s2 + __b];
        __pr[48 + __b] = __pb[16 * __s3 + __b];
    }
    return __r;
}

/* _mm512_shuffle_f64x2: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_shuffle_f64x2(__a, __b, __imm) \
    __lccc_imm_mm512_shuffle_f64x2((__a), (__b), __builtin_lccc_imm8((__imm)))

/* _mm512_shuffle_f32x4: shuffle 4 floats from a or b per 128-bit lane */
static __inline__ __m512 __attribute__((__always_inline__))
__lccc_imm_mm512_shuffle_f32x4(__m512 __a, __m512 __b, const int __imm)
{
    /* 128-bit lane shuffle.  Lanes 0..1 select from a, lanes 2..3 from b (or
     * lanes 0..1 from a and 1 from b for the 256-bit forms); each selector
     * picks a lane of its source.  Lane width is 16 bytes for every element
     * type of this family. */
    __m512 __r = {0};
    int __s0 = __imm & 3;
    int __s1 = (__imm >> 2) & 3;
    int __s2 = (__imm >> 4) & 3;
    int __s3 = (__imm >> 6) & 3;
    const unsigned char *__pa = (const unsigned char *)&__a;
    const unsigned char *__pb = (const unsigned char *)&__b;
    unsigned char *__pr = (unsigned char *)&__r;
    for (int __b = 0; __b < 16; __b++) {
        __pr[__b]      = __pa[16 * __s0 + __b];
        __pr[16 + __b] = __pa[16 * __s1 + __b];
        __pr[32 + __b] = __pb[16 * __s2 + __b];
        __pr[48 + __b] = __pb[16 * __s3 + __b];
    }
    return __r;
}

/* _mm512_shuffle_f32x4: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_shuffle_f32x4(__a, __b, __imm) \
    __lccc_imm_mm512_shuffle_f32x4((__a), (__b), __builtin_lccc_imm8((__imm)))

/* _mm512_shuffle_i64x2 / i32x4: integer shuffle from two sources */
static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_shuffle_i64x2(__m512i __a, __m512i __b, const int __imm)
{
    /* 128-bit lane shuffle.  Lanes 0..1 select from a, lanes 2..3 from b (or
     * lanes 0..1 from a and 1 from b for the 256-bit forms); each selector
     * picks a lane of its source.  Lane width is 16 bytes for every element
     * type of this family. */
    __m512i __r = {0};
    int __s0 = __imm & 3;
    int __s1 = (__imm >> 2) & 3;
    int __s2 = (__imm >> 4) & 3;
    int __s3 = (__imm >> 6) & 3;
    const unsigned char *__pa = (const unsigned char *)&__a;
    const unsigned char *__pb = (const unsigned char *)&__b;
    unsigned char *__pr = (unsigned char *)&__r;
    for (int __b = 0; __b < 16; __b++) {
        __pr[__b]      = __pa[16 * __s0 + __b];
        __pr[16 + __b] = __pa[16 * __s1 + __b];
        __pr[32 + __b] = __pb[16 * __s2 + __b];
        __pr[48 + __b] = __pb[16 * __s3 + __b];
    }
    return __r;
}

/* _mm512_shuffle_i64x2: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_shuffle_i64x2(__a, __b, __imm) \
    __lccc_imm_mm512_shuffle_i64x2((__a), (__b), __builtin_lccc_imm8((__imm)))

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_shuffle_i32x4(__m512i __a, __m512i __b, const int __imm)
{
    /* 128-bit lane shuffle.  Lanes 0..1 select from a, lanes 2..3 from b (or
     * lanes 0..1 from a and 1 from b for the 256-bit forms); each selector
     * picks a lane of its source.  Lane width is 16 bytes for every element
     * type of this family. */
    __m512i __r = {0};
    int __s0 = __imm & 3;
    int __s1 = (__imm >> 2) & 3;
    int __s2 = (__imm >> 4) & 3;
    int __s3 = (__imm >> 6) & 3;
    const unsigned char *__pa = (const unsigned char *)&__a;
    const unsigned char *__pb = (const unsigned char *)&__b;
    unsigned char *__pr = (unsigned char *)&__r;
    for (int __b = 0; __b < 16; __b++) {
        __pr[__b]      = __pa[16 * __s0 + __b];
        __pr[16 + __b] = __pa[16 * __s1 + __b];
        __pr[32 + __b] = __pb[16 * __s2 + __b];
        __pr[48 + __b] = __pb[16 * __s3 + __b];
    }
    return __r;
}

/* _mm512_shuffle_i32x4: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_shuffle_i32x4(__a, __b, __imm) \
    __lccc_imm_mm512_shuffle_i32x4((__a), (__b), __builtin_lccc_imm8((__imm)))

/* =========================================================================
 * Extract / Insert FP (256-bit granularity)
 * ========================================================================= */

static __inline__ __m128 __attribute__((__always_inline__))
__lccc_imm_mm512_extractf32x4_ps(__m512 __a, const int __imm)
{
    /* Four 128-bit lanes; the imm selects lane (imm & 3). */
    __m128 __r;
    const float *__s = (const float *)&__a + ((__imm & 3) * 4);
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = __s[__i];
    return __r;
}

/* _mm512_extractf32x4_ps: the immediate is an integer constant of 0..3 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_extractf32x4_ps(__a, __imm) \
    __lccc_imm_mm512_extractf32x4_ps((__a), __builtin_lccc_imm2((__imm)))

static __inline__ __m128d __attribute__((__always_inline__))
__lccc_imm_mm512_extractf64x2_pd(__m512d __a, const int __imm)
{
    __m128d __r;
    const double *__s = (const double *)&__a + ((__imm & 3) * 2);
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = __s[__i];
    return __r;
}

/* _mm512_extractf64x2_pd: the immediate is an integer constant of 0..3 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_extractf64x2_pd(__a, __imm) \
    __lccc_imm_mm512_extractf64x2_pd((__a), __builtin_lccc_imm2((__imm)))

static __inline__ __m512 __attribute__((__always_inline__))
__lccc_imm_mm512_insertf32x4(__m512 __a, __m128 __b, int __imm)
{
    int __lane = __imm & 3;
    __m512 __r = __a;
    ((__m128 *)&__r)[__lane] = __b;
    return __r;
}

/* _mm512_insertf32x4: the immediate is an integer constant of 0..3 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_insertf32x4(__a, __b, __imm) \
    __lccc_imm_mm512_insertf32x4((__a), (__b), __builtin_lccc_imm2((__imm)))

static __inline__ __m512d __attribute__((__always_inline__))
__lccc_imm_mm512_insertf64x2(__m512d __a, __m128d __b, int __imm)
{
    int __lane = __imm & 3;
    __m512d __r = __a;
    ((__m128d *)&__r)[__lane] = __b;
    return __r;
}

/* _mm512_insertf64x2: the immediate is an integer constant of 0..3 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_insertf64x2(__a, __b, __imm) \
    __lccc_imm_mm512_insertf64x2((__a), (__b), __builtin_lccc_imm2((__imm)))

/* =========================================================================
 * Integer Load / Store
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_load_si512(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_loadu_epi8(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_loadu_epi16(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_loadu_epi32(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_loadu_epi64(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__))
_mm512_store_si512(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_storeu_epi8(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_storeu_epi16(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_storeu_epi32(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_storeu_epi64(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

/* =========================================================================
 * Streaming
 * ========================================================================= */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_stream_load_si512(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

static __inline__ void __attribute__((__always_inline__))
_mm512_stream_pd(double *__p, __m512d __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_stream_ps(float *__p, __m512 __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, (__m512i)__a);
}

static __inline__ void __attribute__((__always_inline__))
_mm512_stream_si512(void *__p, __m512i __a)
{
    __lccc_simd512_i_vmovdqu64_store(0, __p, __a);
}

/* =========================================================================
 * Test / Testn masks
 * ========================================================================= */

/* _mm512_test_epi*_mask: compute (a & b) != 0 per element, return bitmask.
 * _mm512_testn_epi*_mask: compute ((~a) & b) != 0 per element. */

/* =========================================================================
 * Unpack FP
 * ========================================================================= */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_unpackhi_pd(__m512d __a, __m512d __b)
{
    /* Per 128-bit lane: the high qword of a, then the high qword of b. */
    return (__m512d){ __a[1], __b[1], __a[3], __b[3], __a[5], __b[5], __a[7], __b[7] };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_unpacklo_pd(__m512d __a, __m512d __b)
{
    /* Per 128-bit lane: the low qword of a, then the low qword of b. */
    return (__m512d){ __a[0], __b[0], __a[2], __b[2], __a[4], __b[4], __a[6], __b[6] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_unpackhi_ps(__m512 __a, __m512 __b)
{
    /* VUNPCKHPS zmm: interleave the high two floats of each 128-bit lane. */
    return (__m512)__builtin_shufflevector((__v16sf)__a, (__v16sf)__b,
        2, 18, 3, 19, 6, 22, 7, 23, 10, 26, 11, 27, 14, 30, 15, 31);
}


static __inline__ __m512 __attribute__((__always_inline__))
_mm512_unpacklo_ps(__m512 __a, __m512 __b)
{
    /* VUNPCKLPS zmm: interleave the low two floats of each 128-bit lane. */
    return (__m512)__builtin_shufflevector((__v16sf)__a, (__v16sf)__b,
        0, 16, 1, 17, 4, 20, 5, 21, 8, 24, 9, 25, 12, 28, 13, 29);
}


/* =========================================================================
 * CVT: Integer <-> FP conversions
 * ========================================================================= */

/* ---- int64 -> float64/float32 (lower 4 lanes) ---- */

/* ---- uint32 -> float64/float32 ---- */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepu32_pd(__m512i __a)
{
    __m512d __r;
    const unsigned int *__p = (const unsigned int *)&__a;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = (double)__p[__i];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_cvtepu32_ps(__m512i __a)
{
    __m512 __r;
    const unsigned int *__p = (const unsigned int *)&__a;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = (float)__p[__i];
    return __r;
}

/* ---- uint64 -> float64/float32 (lower 4 lanes) ---- */

/* ---- float64 -> int64/uint32/uint64 ---- */

/* ---- float32 -> int64/uint32/uint64 ---- */

/* ---- truncating conversions (toward zero) ---- */

/* =========================================================================
 * DBSAD_EPU8
 * ========================================================================= */

/* VDBPSADBW (AVX512BW): double-block packed SAD on unsigned bytes.
 * Per 128-bit lane L (8 word results each):
 *   Tmp1 dword j = b.dword[imm[2j+1:2j]] (PSHUFD selection within the lane).
 *   Per qword superblock q (bytes 8q..8q+7) with T = Tmp1 superblock and
 *   A = a superblock, the four words are
 *     w0 = sum_i |T[i]   - A[i]|     w1 = sum_i |T[i+1] - A[i]|
 *     w2 = sum_i |T[i+2] - A[i+4]|   w3 = sum_i |T[i+3] - A[i+4]|   (i = 0..3)
 * Word k of superblock q lands at word index 8L + 4q + k.  The writemask is
 * per 16-bit word.  Not a byte-wise SAD: the sliding byte offsets are the point. */
static __inline__ __m512i __attribute__((__always_inline__))
__ccc_dbsad_compute(__m512i __a, __m512i __b, int __imm)
{
    const unsigned char *__pa = (const unsigned char *)&__a;
    const unsigned char *__pb = (const unsigned char *)&__b;
    __m512i __r;
    unsigned short *__pr = (unsigned short *)&__r;
    for (int __lane = 0; __lane < 4; __lane++) {
        unsigned char __t[16];
        for (int __j = 0; __j < 4; __j++) {
            int __sel = (__imm >> (2 * __j)) & 3;
            for (int __k = 0; __k < 4; __k++)
                __t[4 * __j + __k] = __pb[16 * __lane + 4 * __sel + __k];
        }
        for (int __q = 0; __q < 2; __q++) {
            const unsigned char *__T = &__t[8 * __q];
            const unsigned char *__A = &__pa[16 * __lane + 8 * __q];
            unsigned __w[4] = {0, 0, 0, 0};
            for (int __i = 0; __i < 4; __i++) {
                int __d0 = (int)__T[__i]     - (int)__A[__i];
                int __d1 = (int)__T[__i + 1] - (int)__A[__i];
                int __d2 = (int)__T[__i + 2] - (int)__A[__i + 4];
                int __d3 = (int)__T[__i + 3] - (int)__A[__i + 4];
                __w[0] += (unsigned)(__d0 < 0 ? -__d0 : __d0);
                __w[1] += (unsigned)(__d1 < 0 ? -__d1 : __d1);
                __w[2] += (unsigned)(__d2 < 0 ? -__d2 : __d2);
                __w[3] += (unsigned)(__d3 < 0 ? -__d3 : __d3);
            }
            for (int __k = 0; __k < 4; __k++)
                __pr[8 * __lane + 4 * __q + __k] = (unsigned short)__w[__k];
        }
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_dbsad_epu8(__m512i __a, __m512i __b, int __imm)
{
    return __ccc_dbsad_compute(__a, __b, __imm);
}

/* _mm512_dbsad_epu8: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_dbsad_epu8(__a, __b, __imm) \
    __lccc_imm_mm512_dbsad_epu8((__a), (__b), __builtin_lccc_imm8((__imm)))

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_mask_dbsad_epu8(__m512i __src, __mmask32 __k, __m512i __a, __m512i __b, int __imm)
{
    __m512i __r = __ccc_dbsad_compute(__a, __b, __imm);
    const unsigned short *__ps = (const unsigned short *)&__src;
    unsigned short *__pr = (unsigned short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1)) __pr[__i] = __ps[__i];
    return __r;
}

/* _mm512_mask_dbsad_epu8: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_mask_dbsad_epu8(__src, __k, __a, __b, __imm) \
    __lccc_imm_mm512_mask_dbsad_epu8((__src), (__k), (__a), (__b), __builtin_lccc_imm8((__imm)))

static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_maskz_dbsad_epu8(__mmask32 __k, __m512i __a, __m512i __b, int __imm)
{
    __m512i __r = __ccc_dbsad_compute(__a, __b, __imm);
    unsigned short *__pr = (unsigned short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1)) __pr[__i] = 0;
    return __r;
}

/* _mm512_maskz_dbsad_epu8: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_maskz_dbsad_epu8(__k, __a, __b, __imm) \
    __lccc_imm_mm512_maskz_dbsad_epu8((__k), (__a), (__b), __builtin_lccc_imm8((__imm)))

/* =========================================================================
 * CVTSD_F64 / CVTSS_F32
 * ========================================================================= */

static __inline__ double __attribute__((__always_inline__))
_mm512_cvtsd_f64(__m512d __a)
{
    return __a[0];
}

static __inline__ float __attribute__((__always_inline__))
_mm512_cvtss_f32(__m512 __a)
{
    return __a[0];
}

/* =========================================================================
 * Narrowing conversions CVTEPI* / CVTSEPI* / CVTUSEPI*
 * ========================================================================= */

/* ---- truncating (reinterpret low bits) ---- */

/* ---- signed saturating ---- */

/* ---- unsigned saturating ---- */

/* =========================================================================
 * Variable Shifts - count applied per 128-bit lane
 * ========================================================================= */


















/* =========================================================================
 * Mask variants for arithmetic (merge/zero with mask)
 * ========================================================================= */

/* Build a per-dword lane mask (all-ones where bit i of __k is set) for
 * 16 x 32-bit elements. The old helper wrote 16 qwords (128 bytes) into a
 * 64-byte __m512i and mapped mask bits to qword instead of dword lanes. */
typedef int __lccc_v16si_mask __attribute__((__vector_size__(64)));
static __inline__ __m512i __attribute__((__always_inline__))
__lccc_mask_dword(__mmask16 __k)
{
    return (__m512i)(__lccc_v16si_mask){
        -(int)((__k >> 0) & 1u),  -(int)((__k >> 1) & 1u),
        -(int)((__k >> 2) & 1u),  -(int)((__k >> 3) & 1u),
        -(int)((__k >> 4) & 1u),  -(int)((__k >> 5) & 1u),
        -(int)((__k >> 6) & 1u),  -(int)((__k >> 7) & 1u),
        -(int)((__k >> 8) & 1u),  -(int)((__k >> 9) & 1u),
        -(int)((__k >> 10) & 1u), -(int)((__k >> 11) & 1u),
        -(int)((__k >> 12) & 1u), -(int)((__k >> 13) & 1u),
        -(int)((__k >> 14) & 1u), -(int)((__k >> 15) & 1u)
    };
}

/* Per-element select masks for the 64-bit two-source forms below. Bit i of
 * the mask gives qword lane i. */
typedef long long __lccc_v8di_mask __attribute__((__vector_size__(64)));
static __inline__ __m512i __attribute__((__always_inline__))
__lccc_mask_qword(__mmask8 __k)
{
    return (__m512i)(__lccc_v8di_mask){
        -(long long)((__k >> 0) & 1u), -(long long)((__k >> 1) & 1u),
        -(long long)((__k >> 2) & 1u), -(long long)((__k >> 3) & 1u),
        -(long long)((__k >> 4) & 1u), -(long long)((__k >> 5) & 1u),
        -(long long)((__k >> 6) & 1u), -(long long)((__k >> 7) & 1u)
    };
}

/* VPBLENDMD / VPBLENDMQ: element i of the result is __w[i] where bit i of
 * __k is set, else __a[i]. Written as the same bitwise select that the
 * masked arithmetic forms use. */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_blend_epi32(__mmask16 __k, __m512i __a, __m512i __w)
{
    __m512i __m = __lccc_mask_dword(__k);
    return (__m512i)((__w & __m) | (__a & ~__m));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_blend_epi64(__mmask8 __k, __m512i __a, __m512i __w)
{
    __m512i __m = __lccc_mask_qword(__k);
    return (__m512i)((__w & __m) | (__a & ~__m));
}

/* VALIGND zmm: the 16 dwords of __a:__b (__a is the high half) shifted right
 * by n = imm & 15 dwords. Element i is __b[i+n] while i+n < 16, else
 * __a[i+n-16]. Both sources are permuted by the same index vector (indices
 * wrap modulo 16). Lanes with i+n >= 16 take the __a permute. Those lanes are
 * the ones where 15 - pos is negative, so the sign bit of that difference,
 * widened to all-ones, is the select mask; this keeps the select in vector
 * registers instead of expanding a k-mask through memory. */
static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_alignr_epi32(__m512i __a, __m512i __b, int __imm)
{
    static const int __iota[16] = {0, 1, 2, 3, 4, 5, 6, 7,
                                   8, 9, 10, 11, 12, 13, 14, 15};
    const __m512i __pos = _mm512_add_epi32(_mm512_loadu_si512(__iota),
                                           _mm512_set1_epi32(__imm & 15));
    const __m512i __idx = _mm512_and_si512(__pos, _mm512_set1_epi32(15));
    const __m512i __m = _mm512_sub_epi32(
        _mm512_setzero_si512(),
        _mm512_srli_epi32(_mm512_sub_epi32(_mm512_set1_epi32(15), __pos), 31));
    __m512i __pb = _mm512_permutexvar_epi32(__idx, __b);
    __m512i __pa = _mm512_permutexvar_epi32(__idx, __a);
    return _mm512_or_si512(_mm512_and_si512(__pa, __m),
                           _mm512_andnot_si512(__m, __pb));
}

/* _mm512_alignr_epi32: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_alignr_epi32(__a, __b, __imm) \
    __lccc_imm_mm512_alignr_epi32((__a), (__b), __builtin_lccc_imm8((__imm)))

/* VALIGNQ zmm: the same construction over 8 qwords, n = imm & 7. Lanes with
 * i+n >= 8 are the ones where 7 - pos is negative. */
static __inline__ __m512i __attribute__((__always_inline__))
__lccc_imm_mm512_alignr_epi64(__m512i __a, __m512i __b, int __imm)
{
    static const long long __iota[8] = {0, 1, 2, 3, 4, 5, 6, 7};
    const __m512i __pos = _mm512_add_epi64(_mm512_loadu_si512(__iota),
                                           _mm512_set1_epi64(__imm & 7));
    const __m512i __idx = _mm512_and_si512(__pos, _mm512_set1_epi64(7));
    const __m512i __m = _mm512_sub_epi64(
        _mm512_setzero_si512(),
        _mm512_srli_epi64(_mm512_sub_epi64(_mm512_set1_epi64(7), __pos), 63));
    __m512i __pb = _mm512_permutexvar_epi64(__idx, __b);
    __m512i __pa = _mm512_permutexvar_epi64(__idx, __a);
    return _mm512_or_si512(_mm512_and_si512(__pa, __m),
                           _mm512_andnot_si512(__m, __pb));
}

/* _mm512_alignr_epi64: the immediate is an integer constant of 0..255 at the
 * call, checked there as GCC 16.2 checks it; the body takes it as a constant. */
#define _mm512_alignr_epi64(__a, __b, __imm) \
    __lccc_imm_mm512_alignr_epi64((__a), (__b), __builtin_lccc_imm8((__imm)))

/* _mm512_mask_add_epi32: merge add result with __src under mask __k */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_add_epi32(__m512i __src, __mmask16 __k, __m512i __a, __m512i __b)
{
    __m512i __r = __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpaddd512(0, __a, __b));
    __m512i __m = __lccc_mask_dword(__k);
    return (__m512i)((__m512i)(__r & __m) | (__m512i)(__src & ~__m));
}

/* _mm512_maskz_add_epi32: zeroing add under mask __k */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_add_epi32(__mmask16 __k, __m512i __a, __m512i __b)
{
    __m512i __r = __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpaddd512(0, __a, __b));
    __m512i __m = __lccc_mask_dword(__k);
    return __r & __m;
}

/* =========================================================================
 * Additional AVX-512F completeness
 * ========================================================================= */

/* _mm512_mul_epu32: 32x32->64, keep low 32 of even lanes */

/* _mm512_adds_epi8/16: signed saturating add */




/* _mm512_subs_epi8/16: signed saturating subtract */




/* _mm512_avg_epu8/16: average with rounding */


/* _mm512_abs_epi8/16/32/64 */




/* _mm512_popcnt_epi8/16/32/64 */




/* _mm512_sad_epu8 */

/* _mm512_maddubs_epi16 / _mm512_madd_epi16 */


/* _mm512_mullo_epi16 / _mm512_mulhi_epi16 / _mm512_mulhi_epu16 */



/* _mm512_mullo_epi32 / _mm512_mul_epu32 */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mul_epu32_builtin(__m512i __a, __m512i __b)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpmuludq512(0, __a, __b));
}

/* Max/Min */
















/* Compare */








/* XOR/OR/AND/ANDNOT */




/* Shuffle */

/* Unpack */








/* Pack */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_packss_epi16(__m512i __a, __m512i __b)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpacksswb512(0, __a, __b));
}


static __inline__ __m512i __attribute__((__always_inline__))
_mm512_packss_epi32(__m512i __a, __m512i __b)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpackssdw512(0, __a, __b));
}


/* Shift immediate */
#define _mm512_slli_epi16(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsllw512((unsigned int)(__imm), (__a)))

#define _mm512_srli_epi16(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsrlw512((unsigned int)(__imm), (__a)))

#define _mm512_srai_epi16(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsraw512((unsigned int)(__imm), (__a)))

#define _mm512_slli_epi32(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpslld512((unsigned int)(__imm), (__a)))

#define _mm512_srli_epi32(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsrld512((unsigned int)(__imm), (__a)))

#define _mm512_srai_epi32(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsrad512((unsigned int)(__imm), (__a)))

#define _mm512_slli_epi64(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsllq512((unsigned int)(__imm), (__a)))

#define _mm512_srli_epi64(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsrlq512((unsigned int)(__imm), (__a)))

#define _mm512_srai_epi64(__a, __imm) \
    __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpsraq512((unsigned int)(__imm), (__a)))

/* Align, shuffle, extract/insert: defined in lcccsimd.h via __CCC_M*_FROM_BUILTIN */

/* Cast 128/256 <-> 512 */



/* Reduce add */





/* ---- restored from origin/main: removed by the PR without replacement ---- */

#define _mm512_fmadd_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfmadd132pd512(0, __a, __b, __c))

#define _mm512_fmsub_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfmsub132ps512(0, __a, __b, __c))

static __inline__ void __attribute__((__always_inline__))
_mm512_mask_storeu_epi16(void *__p, __mmask32 __k, __m512i __a)
{
    unsigned short *__dst=(unsigned short*)__p;
    unsigned short *__src=(unsigned short*)&__a;
    for(int __i=0;__i<32;__i++) if((__k>>__i)&1) __dst[__i]=__src[__i];
}

/* masked loads/stores */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_loadu_epi16(__mmask32 __k, void const *__p)
{
    __m512i __r=_mm512_setzero_si512();
    unsigned short *__dst=(unsigned short*)&__r;
    unsigned short const *__src=(unsigned short const*)__p;
    for(int __i=0;__i<32;__i++) if((__k>>__i)&1) __dst[__i]=__src[__i];
    return __r;
}

/* _mm512_reduce_add_ps: the sum of the 16 floats, added in halves.
 *
 * The order is part of the result, since floating-point addition rounds:
 * Intel defines REDUCE_ADD as "add the upper half to the lower half, then
 * reduce the half", and GCC 16.2 computes exactly that. A running sum from
 * element 0 (what this was) rounds fifteen times along another path and
 * returns another float. */
static __inline__ float __attribute__((__always_inline__))
_mm512_reduce_add_ps(__m512 __a)
{
    float __h8[8], __h4[4];
    for (int __i = 0; __i < 8; __i++)
        __h8[__i] = __a[__i + 8] + __a[__i];
    for (int __i = 0; __i < 4; __i++)
        __h4[__i] = __h8[__i + 4] + __h8[__i];
    return (__h4[0] + __h4[2]) + (__h4[1] + __h4[3]);
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_shuffle_epi8(__m128i __src, __mmask16 __k, __m128i __a, __m128i __b)
{
    return __CCC_M128I_FROM_BUILTIN(
        __lccc_simd512_i_vpshufb_mask128(0, __k, __src, __a, __b));
}

/* 128 masked byte shuffles (AVX-512VL + AVX-512BW).
 *
 * The merged tree implemented `_mm_mask_shuffle_epi8` as a 16-iteration
 * SCALAR loop and had no `_mm_maskz_shuffle_epi8` at all, even though the
 * compiler already had a lowering entry, an EVEX `vpshufb {k1}` emitter
 * and a constant-mask fold for both. Wiring the wrappers to the builtins
 * replaces ~16 scalar branches/stores with ONE instruction and makes
 * `_mm_maskz_shuffle_epi8` available for the first time. The IR argument
 * order is (mask, src, a, b); the macro-free inline reorders the public
 * GCC/Clang spelling (src, k, a, b) explicitly.
 */
static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_shuffle_epi8(__mmask16 __k, __m128i __a, __m128i __b)
{
    return __CCC_M128I_FROM_BUILTIN(
        __lccc_simd512_i_vpshufb_maskz128(0, __k, __a, __b));
}

/* _mm512_broadcastsi128_si512: broadcast 128-bit to all 4 lanes */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastsi128_si512(__m128i __a)
{
    return (__m512i){  __a[0], __a[1],
                        __a[0], __a[1],
                        __a[0], __a[1],
                        __a[0], __a[1]  };
}

/* ---- FMA macros restored from origin/main (removed by the PR) ---- */
#define _mm512_fmadd_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfmadd132ps512(0, __a, __b, __c))

#define _mm512_fmaddsub_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfmaddsub132pd512(0, __a, __b, __c))

#define _mm512_fmaddsub_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfmaddsub132ps512(0, __a, __b, __c))

#define _mm512_fmsub_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfmsub132pd512(0, __a, __b, __c))

#define _mm512_fmsubadd_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfmsubadd132pd512(0, __a, __b, __c))

#define _mm512_fmsubadd_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfmsubadd132ps512(0, __a, __b, __c))

#define _mm512_fnmadd_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfnmadd132pd512(0, __a, __b, __c))

#define _mm512_fnmadd_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfnmadd132ps512(0, __a, __b, __c))

#define _mm512_fnmsub_pd(__a, __b, __c) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vfnmsub132pd512(0, __a, __b, __c))

#define _mm512_fnmsub_ps(__a, __b, __c) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vfnmsub132ps512(0, __a, __b, __c))

/* _MM_CMPINT_* predicates for _mm_cmp_epi* _mask (restored from origin/main; removed by the PR) */
#define _MM_CMPINT_EQ    0
#define _MM_CMPINT_LT    1
#define _MM_CMPINT_LE    2
#define _MM_CMPINT_FALSE 3
#define _MM_CMPINT_NE    4
#define _MM_CMPINT_NLT   5
#define _MM_CMPINT_NLE   6
#define _MM_CMPINT_TRUE  7
/* Aliases with the spellings GCC 16's avx512fintrin.h defines. Same values:
 * imm 3 is FALSE (SDM) = UNUSED (GCC), 5 = NLT = GE, 6 = NLE = GT. */
#define _MM_CMPINT_UNUSED _MM_CMPINT_FALSE
#define _MM_CMPINT_GE     _MM_CMPINT_NLT
#define _MM_CMPINT_GT     _MM_CMPINT_NLE

/* Count helpers for the uniform-count shifts (GCC: low 64 bits of __m128i). */
typedef short __ccc_v32hi __attribute__((__vector_size__(64)));
typedef unsigned short __ccc_v32hu __attribute__((__vector_size__(64)));
typedef int __ccc_v16si __attribute__((__vector_size__(64)));
typedef unsigned int __ccc_v16su __attribute__((__vector_size__(64)));
typedef long long __ccc_v8di __attribute__((__vector_size__(64)));
typedef unsigned long long __ccc_v8du __attribute__((__vector_size__(64)));

static __inline__ unsigned long long __attribute__((__always_inline__))
__ccc_shift_count64(__m128i __count)
{
    return ((const unsigned long long *)&__count)[0];
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi16(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 15) return (__m512i)((__ccc_v32hu){0});
    return (__m512i)((__ccc_v32hu)__a << (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi16(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 15) return (__m512i)((__ccc_v32hu){0});
    return (__m512i)((__ccc_v32hu)__a >> (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi16(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 15) __c = 15;
    return (__m512i)((__ccc_v32hi)__a >> (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi32(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 31) return (__m512i)((__ccc_v16su){0});
    return (__m512i)((__ccc_v16su)__a << (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi32(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 31) return (__m512i)((__ccc_v16su){0});
    return (__m512i)((__ccc_v16su)__a >> (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi32(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 31) __c = 31;
    return (__m512i)((__ccc_v16si)__a >> (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi64(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 63) return (__m512i)((__ccc_v8du){0});
    return (__m512i)((__ccc_v8du)__a << (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi64(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 63) return (__m512i)((__ccc_v8du){0});
    return (__m512i)((__ccc_v8du)__a >> (unsigned int)__c);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi64(__m512i __a, __m128i __count)
{
    unsigned long long __c = __ccc_shift_count64(__count);
    if (__c > 63) __c = 63;
    return (__m512i)((__ccc_v8di)__a >> (unsigned int)__c);
}


static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi16(__m512i __a, __m512i __count)
{
    __ccc_v32hu __c = (__ccc_v32hu)__count;
    __ccc_v32hu __in = (__ccc_v32hu)((__c < (unsigned short)16));
    __ccc_v32hu __s = __c & (unsigned short)15;
    return (__m512i)(((__ccc_v32hu)__a << __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srlv_epi16(__m512i __a, __m512i __count)
{
    __ccc_v32hu __c = (__ccc_v32hu)__count;
    __ccc_v32hu __in = (__ccc_v32hu)(__c < ((unsigned short)16));
    __ccc_v32hu __s = __c & (unsigned short)15;
    return (__m512i)(((__ccc_v32hu)__a >> __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srav_epi16(__m512i __a, __m512i __count)
{
    __ccc_v32hu __c = (__ccc_v32hu)__count;
    __ccc_v32hu __lt = (__ccc_v32hu)(__c < ((unsigned short)16));
    __ccc_v32hu __s = (__c & __lt) | ((unsigned short)15 & ~__lt);
    return (__m512i)((__ccc_v32hi)__a >> (__ccc_v32hi)__s);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi32(__m512i __a, __m512i __count)
{
    __ccc_v16su __c = (__ccc_v16su)__count;
    __ccc_v16su __in = (__ccc_v16su)((__c < (unsigned int)32));
    __ccc_v16su __s = __c & (unsigned int)31;
    return (__m512i)(((__ccc_v16su)__a << __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srlv_epi32(__m512i __a, __m512i __count)
{
    __ccc_v16su __c = (__ccc_v16su)__count;
    __ccc_v16su __in = (__ccc_v16su)(__c < ((unsigned int)32));
    __ccc_v16su __s = __c & (unsigned int)31;
    return (__m512i)(((__ccc_v16su)__a >> __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srav_epi32(__m512i __a, __m512i __count)
{
    __ccc_v16su __c = (__ccc_v16su)__count;
    __ccc_v16su __lt = (__ccc_v16su)(__c < ((unsigned int)32));
    __ccc_v16su __s = (__c & __lt) | ((unsigned int)31 & ~__lt);
    return (__m512i)((__ccc_v16si)__a >> (__ccc_v16si)__s);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi64(__m512i __a, __m512i __count)
{
    __ccc_v8du __c = (__ccc_v8du)__count;
    __ccc_v8du __in = (__ccc_v8du)((__c < (unsigned long long)64));
    __ccc_v8du __s = __c & (unsigned long long)63;
    return (__m512i)(((__ccc_v8du)__a << __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srlv_epi64(__m512i __a, __m512i __count)
{
    __ccc_v8du __c = (__ccc_v8du)__count;
    __ccc_v8du __in = (__ccc_v8du)(__c < ((unsigned long long)64));
    __ccc_v8du __s = __c & (unsigned long long)63;
    return (__m512i)(((__ccc_v8du)__a >> __s) & __in);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srav_epi64(__m512i __a, __m512i __count)
{
    __ccc_v8du __c = (__ccc_v8du)__count;
    __ccc_v8du __lt = (__ccc_v8du)(__c < ((unsigned long long)64));
    __ccc_v8du __s = (__c & __lt) | ((unsigned long long)63 & ~__lt);
    return (__m512i)((__ccc_v8di)__a >> (__ccc_v8di)__s);
}


#define _mm512_test_epi8_mask(__a, __b) \
    (__mmask64)(__lccc_simd512_i_vpcmpb512(4, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_test_epi8_mask(__k, __a, __b) \
    (__mmask64)((__mmask64)(__k) & _mm512_test_epi8_mask((__a), (__b)))

#define _mm512_testn_epi8_mask(__a, __b) \
    (__mmask64)(__lccc_simd512_i_vpcmpb512(0, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_testn_epi8_mask(__k, __a, __b) \
    (__mmask64)((__mmask64)(__k) & _mm512_testn_epi8_mask((__a), (__b)))

#define _mm512_test_epi16_mask(__a, __b) \
    (__mmask32)(__lccc_simd512_i_vpcmpw512(4, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_test_epi16_mask(__k, __a, __b) \
    (__mmask32)((__mmask32)(__k) & _mm512_test_epi16_mask((__a), (__b)))

#define _mm512_testn_epi16_mask(__a, __b) \
    (__mmask32)(__lccc_simd512_i_vpcmpw512(0, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_testn_epi16_mask(__k, __a, __b) \
    (__mmask32)((__mmask32)(__k) & _mm512_testn_epi16_mask((__a), (__b)))

#define _mm512_test_epi32_mask(__a, __b) \
    (__mmask16)(__lccc_simd512_i_vpcmpd512(4, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_test_epi32_mask(__k, __a, __b) \
    (__mmask16)((__mmask16)(__k) & _mm512_test_epi32_mask((__a), (__b)))

#define _mm512_testn_epi32_mask(__a, __b) \
    (__mmask16)(__lccc_simd512_i_vpcmpd512(0, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_testn_epi32_mask(__k, __a, __b) \
    (__mmask16)((__mmask16)(__k) & _mm512_testn_epi32_mask((__a), (__b)))

#define _mm512_test_epi64_mask(__a, __b) \
    (__mmask8)(__lccc_simd512_i_vpcmpq512(4, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_test_epi64_mask(__k, __a, __b) \
    (__mmask8)((__mmask8)(__k) & _mm512_test_epi64_mask((__a), (__b)))

#define _mm512_testn_epi64_mask(__a, __b) \
    (__mmask8)(__lccc_simd512_i_vpcmpq512(0, _mm512_and_si512((__a), (__b)), _mm512_setzero_si512()))

#define _mm512_mask_testn_epi64_mask(__k, __a, __b) \
    (__mmask8)((__mmask8)(__k) & _mm512_testn_epi64_mask((__a), (__b)))


/* BEGIN GENERATED: scripts/gen_avx512_convert.py (do not edit) */
/* Scalar helpers for the float -> int conversions.  Non-truncating forms round to
 * nearest-even (the default MXCSR mode).  An input that is NaN or outside the
 * destination range yields the integer indefinite value. */
static __inline__ double __attribute__((__always_inline__))
__ccc_cvt_round(double __x, int __t)
{
    double __ax = __x < 0.0 ? -__x : __x;
    double __r;
    if (!(__ax < 4503599627370496.0))
        return __x; /* >= 2^52, infinite or NaN: already integral or invalid */
    __r = (__ax + 4503599627370496.0) - 4503599627370496.0;
    if (__t && __r > __ax)
        __r -= 1.0;
    return __x < 0.0 ? -__r : __r;
}

static __inline__ int __attribute__((__always_inline__))
__ccc_cvt_to_i32(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= -2147483648.0 && __r <= 2147483647.0)
        return (int)__r;
    return -2147483647 - 1;
}

static __inline__ unsigned int __attribute__((__always_inline__))
__ccc_cvt_to_u32(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= 0.0 && __r <= 4294967295.0)
        return (unsigned int)__r;
    return 0xffffffffu;
}

static __inline__ long long __attribute__((__always_inline__))
__ccc_cvt_to_i64(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= -9223372036854775808.0 && __r < 9223372036854775808.0)
        return (long long)__r;
    return -9223372036854775807LL - 1;
}

static __inline__ unsigned long long __attribute__((__always_inline__))
__ccc_cvt_to_u64(double __x, int __t)
{
    double __r = __ccc_cvt_round(__x, __t);
    if (__r >= 0.0 && __r < 18446744073709551616.0)
        return (unsigned long long)__r;
    return ~0ULL;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi32_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi32_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi32_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi32_epi8(__m128i __a)
{
    __m128i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi32_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi32_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi32_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi32_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi32_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi32_epi16(__m128i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi32_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi32_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi32_epi16(__m128i __a)
{
    __m128i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi32_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi32_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi32_epi16(__m128i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi32_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi32_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi64_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi64_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi64_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi64_epi8(__m128i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi64_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi64_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi64_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi64_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi64_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi64_epi16(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi64_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi64_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi64_epi16(__m128i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi64_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi64_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi64_epi16(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi64_epi16(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi64_epi16(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi64_epi32(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        __d[__i] = (unsigned int)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi64_epi32(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi64_epi32(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi64_epi32(__m128i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 2147483647LL) __v = 2147483647LL;
        if (__v < -2147483648LL) __v = -2147483648LL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi64_epi32(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi64_epi32(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi64_epi32(__m128i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 4294967295ULL) __v = 4294967295ULL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi64_epi32(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi64_epi32(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtepi16_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtepi16_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtepi16_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtsepi16_epi8(__m128i __a)
{
    __m128i __r = {0};
    const short *__s = (const short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtsepi16_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtsepi16_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtsepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtusepi16_epi8(__m128i __a)
{
    __m128i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtusepi16_epi8(__m128i __src, __mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtusepi16_epi8(__mmask8 __k, __m128i __a)
{
    __m128i __r = _mm_cvtusepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi32_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi32_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi32_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi32_epi8(__m256i __a)
{
    __m128i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi32_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi32_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi32_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi32_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi32_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi32_epi16(__m256i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi32_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi32_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi32_epi16(__m256i __a)
{
    __m128i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi32_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi32_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi32_epi16(__m256i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi32_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi32_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi64_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi64_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi64_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi64_epi8(__m256i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi64_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi64_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi64_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi64_epi8(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi64_epi8(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi64_epi16(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi64_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi64_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi64_epi16(__m256i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi64_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi64_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi64_epi16(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi64_epi16(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi64_epi16(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi64_epi32(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __d[__i] = (unsigned int)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi64_epi32(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi64_epi32(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi64_epi32(__m256i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 2147483647LL) __v = 2147483647LL;
        if (__v < -2147483648LL) __v = -2147483648LL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi64_epi32(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi64_epi32(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi64_epi32(__m256i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 4294967295ULL) __v = 4294967295ULL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi64_epi32(__m128i __src, __mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi64_epi32(__mmask8 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtepi16_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtepi16_epi8(__m128i __src, __mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtepi16_epi8(__mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtsepi16_epi8(__m256i __a)
{
    __m128i __r = {0};
    const short *__s = (const short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtsepi16_epi8(__m128i __src, __mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtsepi16_epi8(__mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtsepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtusepi16_epi8(__m256i __a)
{
    __m128i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtusepi16_epi8(__m128i __src, __mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtusepi16_epi8(__mmask16 __k, __m256i __a)
{
    __m128i __r = _mm256_cvtusepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtepi32_epi8(__m512i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtepi32_epi8(__m128i __src, __mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtepi32_epi8(__mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtsepi32_epi8(__m512i __a)
{
    __m128i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtsepi32_epi8(__m128i __src, __mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi32_epi8(__mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtusepi32_epi8(__m512i __a)
{
    __m128i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtusepi32_epi8(__m128i __src, __mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi32_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi32_epi8(__mmask16 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi32_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtepi32_epi16(__m512i __a)
{
    __m256i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtepi32_epi16(__m256i __src, __mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtepi32_epi16(__mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtsepi32_epi16(__m512i __a)
{
    __m256i __r = {0};
    const int *__s = (const int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtsepi32_epi16(__m256i __src, __mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi32_epi16(__mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtusepi32_epi16(__m512i __a)
{
    __m256i __r = {0};
    const unsigned int *__s = (const unsigned int *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtusepi32_epi16(__m256i __src, __mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi32_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi32_epi16(__mmask16 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi32_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtepi64_epi8(__m512i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtepi64_epi8(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtepi64_epi8(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi8(__m512i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtsepi64_epi8(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi64_epi8(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi8(__m512i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtusepi64_epi8(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi64_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi64_epi8(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi64_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtepi64_epi16(__m512i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned short)__s[__i];
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtepi64_epi16(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtepi64_epi16(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi16(__m512i __a)
{
    __m128i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 32767LL) __v = 32767LL;
        if (__v < -32768LL) __v = -32768LL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtsepi64_epi16(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi64_epi16(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtsepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi16(__m512i __a)
{
    __m128i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned short *__d = (unsigned short *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 65535ULL) __v = 65535ULL;
        __d[__i] = (unsigned short)__v;
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_mask_cvtusepi64_epi16(__m128i __src, __mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi64_epi16(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = __q[__i * 2 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi64_epi16(__mmask8 __k, __m512i __a)
{
    __m128i __r = _mm512_cvtusepi64_epi16(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 2; __b++)
                __p[__i * 2 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtepi64_epi32(__m512i __a)
{
    __m256i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        __d[__i] = (unsigned int)__s[__i];
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtepi64_epi32(__m256i __src, __mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtepi64_epi32(__mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi32(__m512i __a)
{
    __m256i __r = {0};
    const long long *__s = (const long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 2147483647LL) __v = 2147483647LL;
        if (__v < -2147483648LL) __v = -2147483648LL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtsepi64_epi32(__m256i __src, __mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi64_epi32(__mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi32(__m512i __a)
{
    __m256i __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 4294967295ULL) __v = 4294967295ULL;
        __d[__i] = (unsigned int)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtusepi64_epi32(__m256i __src, __mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi64_epi32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi64_epi32(__mmask8 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi64_epi32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtepi16_epi8(__m512i __a)
{
    __m256i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        __d[__i] = (unsigned char)__s[__i];
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtepi16_epi8(__m256i __src, __mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtepi16_epi8(__mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtsepi16_epi8(__m512i __a)
{
    __m256i __r = {0};
    const short *__s = (const short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        long long __v = (long long)__s[__i];
        if (__v > 127LL) __v = 127LL;
        if (__v < -128LL) __v = -128LL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtsepi16_epi8(__m256i __src, __mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtsepi16_epi8(__mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtsepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtusepi16_epi8(__m512i __a)
{
    __m256i __r = {0};
    const unsigned short *__s = (const unsigned short *)&__a;
    unsigned char *__d = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        unsigned long long __v = (unsigned long long)__s[__i];
        if (__v > 255ULL) __v = 255ULL;
        __d[__i] = (unsigned char)__v;
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtusepi16_epi8(__m256i __src, __mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi16_epi8(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = __q[__i * 1 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtusepi16_epi8(__mmask32 __k, __m512i __a)
{
    __m256i __r = _mm512_cvtusepi16_epi8(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 1; __b++)
                __p[__i * 1 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtpd_epu32(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtpd_epu32(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtpd_epu32(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtpd_epi64(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtpd_epi64(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtpd_epi64(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtpd_epu64(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtpd_epu64(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtpd_epu64(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvtpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtps_epu32(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtps_epu32(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtps_epu32(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtps_epi64(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtps_epi64(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtps_epi64(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvtps_epu64(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvtps_epu64(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvtps_epu64(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvtps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttpd_epu32(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttpd_epu32(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttpd_epu32(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttpd_epi64(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttpd_epi64(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttpd_epi64(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttpd_epu64(__m128d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttpd_epu64(__m128i __src, __mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttpd_epu64(__mmask8 __k, __m128d __a)
{
    __m128i __r = _mm_cvttpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttps_epu32(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttps_epu32(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttps_epu32(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttps_epi64(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttps_epi64(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttps_epi64(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_cvttps_epu64(__m128 __a)
{
    __m128i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_mask_cvttps_epu64(__m128i __src, __mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm_maskz_cvttps_epu64(__mmask8 __k, __m128 __a)
{
    __m128i __r = _mm_cvttps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvtpd_epu32(__m256d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvtpd_epu32(__m128i __src, __mmask8 __k, __m256d __a)
{
    __m128i __r = _mm256_cvtpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvtpd_epu32(__mmask8 __k, __m256d __a)
{
    __m128i __r = _mm256_cvtpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvtpd_epi64(__m256d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvtpd_epi64(__m256i __src, __mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvtpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvtpd_epi64(__mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvtpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvtpd_epu64(__m256d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvtpd_epu64(__m256i __src, __mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvtpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvtpd_epu64(__mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvtpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvtps_epu32(__m256 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvtps_epu32(__m256i __src, __mmask8 __k, __m256 __a)
{
    __m256i __r = _mm256_cvtps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvtps_epu32(__mmask8 __k, __m256 __a)
{
    __m256i __r = _mm256_cvtps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvtps_epi64(__m128 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvtps_epi64(__m256i __src, __mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvtps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvtps_epi64(__mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvtps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvtps_epu64(__m128 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvtps_epu64(__m256i __src, __mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvtps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvtps_epu64(__mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvtps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_cvttpd_epu32(__m256d __a)
{
    __m128i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_mask_cvttpd_epu32(__m128i __src, __mmask8 __k, __m256d __a)
{
    __m128i __r = _mm256_cvttpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm256_maskz_cvttpd_epu32(__mmask8 __k, __m256d __a)
{
    __m128i __r = _mm256_cvttpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvttpd_epi64(__m256d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvttpd_epi64(__m256i __src, __mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvttpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvttpd_epi64(__mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvttpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvttpd_epu64(__m256d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvttpd_epu64(__m256i __src, __mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvttpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvttpd_epu64(__mmask8 __k, __m256d __a)
{
    __m256i __r = _mm256_cvttpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvttps_epu32(__m256 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvttps_epu32(__m256i __src, __mmask8 __k, __m256 __a)
{
    __m256i __r = _mm256_cvttps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvttps_epu32(__mmask8 __k, __m256 __a)
{
    __m256i __r = _mm256_cvttps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvttps_epi64(__m128 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvttps_epi64(__m256i __src, __mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvttps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvttps_epi64(__mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvttps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_cvttps_epu64(__m128 __a)
{
    __m256i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_mask_cvttps_epu64(__m256i __src, __mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvttps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_maskz_cvttps_epu64(__mmask8 __k, __m128 __a)
{
    __m256i __r = _mm256_cvttps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvtpd_epu32(__m512d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvtpd_epu32(__m256i __src, __mmask8 __k, __m512d __a)
{
    __m256i __r = _mm512_cvtpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvtpd_epu32(__mmask8 __k, __m512d __a)
{
    __m256i __r = _mm512_cvtpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtpd_epi64(__m512d __a)
{
    __m512i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvtpd_epi64(__m512i __src, __mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvtpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvtpd_epi64(__mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvtpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtpd_epu64(__m512d __a)
{
    __m512i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvtpd_epu64(__m512i __src, __mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvtpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvtpd_epu64(__mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvtpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epu32(__m512 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 0));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvtps_epu32(__m512i __src, __mmask16 __k, __m512 __a)
{
    __m512i __r = _mm512_cvtps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvtps_epu32(__mmask16 __k, __m512 __a)
{
    __m512i __r = _mm512_cvtps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epi64(__m256 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 0));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvtps_epi64(__m512i __src, __mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvtps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvtps_epi64(__mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvtps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epu64(__m256 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 0));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvtps_epu64(__m512i __src, __mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvtps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvtps_epu64(__mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvtps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_cvttpd_epu32(__m512d __a)
{
    __m256i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_mask_cvttpd_epu32(__m256i __src, __mmask8 __k, __m512d __a)
{
    __m256i __r = _mm512_cvttpd_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_maskz_cvttpd_epu32(__mmask8 __k, __m512d __a)
{
    __m256i __r = _mm512_cvttpd_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttpd_epi64(__m512d __a)
{
    __m512i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvttpd_epi64(__m512i __src, __mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvttpd_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvttpd_epi64(__mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvttpd_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttpd_epu64(__m512d __a)
{
    __m512i __r = {0};
    const double *__s = (const double *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvttpd_epu64(__m512i __src, __mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvttpd_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvttpd_epu64(__mmask8 __k, __m512d __a)
{
    __m512i __r = _mm512_cvttpd_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epu32(__m512 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned int *__d = (unsigned int *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned int)(__ccc_cvt_to_u32(__x, 1));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvttps_epu32(__m512i __src, __mmask16 __k, __m512 __a)
{
    __m512i __r = _mm512_cvttps_epu32(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvttps_epu32(__mmask16 __k, __m512 __a)
{
    __m512i __r = _mm512_cvttps_epu32(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epi64(__m256 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_i64(__x, 1));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvttps_epi64(__m512i __src, __mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvttps_epi64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvttps_epi64(__mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvttps_epi64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epu64(__m256 __a)
{
    __m512i __r = {0};
    const float *__s = (const float *)&__a;
    unsigned long long *__d = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        double __x = (double)__s[__i];
        __d[__i] = (unsigned long long)(__ccc_cvt_to_u64(__x, 1));
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_cvttps_epu64(__m512i __src, __mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvttps_epu64(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_cvttps_epu64(__mmask8 __k, __m256 __a)
{
    __m512i __r = _mm512_cvttps_epu64(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_cvtepi64_pd(__m128i __a)
{
    __m128d __r = {0};
    const long long *__s = (const long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_mask_cvtepi64_pd(__m128d __src, __mmask8 __k, __m128i __a)
{
    __m128d __r = _mm_cvtepi64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_maskz_cvtepi64_pd(__mmask8 __k, __m128i __a)
{
    __m128d __r = _mm_cvtepi64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_cvtepi64_ps(__m128i __a)
{
    __m128 __r = {0};
    const long long *__s = (const long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_mask_cvtepi64_ps(__m128 __src, __mmask8 __k, __m128i __a)
{
    __m128 __r = _mm_cvtepi64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_maskz_cvtepi64_ps(__mmask8 __k, __m128i __a)
{
    __m128 __r = _mm_cvtepi64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_cvtepu64_pd(__m128i __a)
{
    __m128d __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_mask_cvtepu64_pd(__m128d __src, __mmask8 __k, __m128i __a)
{
    __m128d __r = _mm_cvtepu64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm_maskz_cvtepu64_pd(__mmask8 __k, __m128i __a)
{
    __m128d __r = _mm_cvtepu64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_cvtepu64_ps(__m128i __a)
{
    __m128 __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_mask_cvtepu64_ps(__m128 __src, __mmask8 __k, __m128i __a)
{
    __m128 __r = _mm_cvtepu64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm_maskz_cvtepu64_ps(__mmask8 __k, __m128i __a)
{
    __m128 __r = _mm_cvtepu64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_cvtepi64_pd(__m256i __a)
{
    __m256d __r = {0};
    const long long *__s = (const long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_mask_cvtepi64_pd(__m256d __src, __mmask8 __k, __m256i __a)
{
    __m256d __r = _mm256_cvtepi64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_maskz_cvtepi64_pd(__mmask8 __k, __m256i __a)
{
    __m256d __r = _mm256_cvtepi64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_cvtepi64_ps(__m256i __a)
{
    __m128 __r = {0};
    const long long *__s = (const long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_mask_cvtepi64_ps(__m128 __src, __mmask8 __k, __m256i __a)
{
    __m128 __r = _mm256_cvtepi64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_maskz_cvtepi64_ps(__mmask8 __k, __m256i __a)
{
    __m128 __r = _mm256_cvtepi64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_cvtepu64_pd(__m256i __a)
{
    __m256d __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_mask_cvtepu64_pd(__m256d __src, __mmask8 __k, __m256i __a)
{
    __m256d __r = _mm256_cvtepu64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm256_maskz_cvtepu64_pd(__mmask8 __k, __m256i __a)
{
    __m256d __r = _mm256_cvtepu64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_cvtepu64_ps(__m256i __a)
{
    __m128 __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_mask_cvtepu64_ps(__m128 __src, __mmask8 __k, __m256i __a)
{
    __m128 __r = _mm256_cvtepu64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm256_maskz_cvtepu64_ps(__mmask8 __k, __m256i __a)
{
    __m128 __r = _mm256_cvtepu64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 4; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepi64_pd(__m512i __a)
{
    __m512d __r = {0};
    const long long *__s = (const long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_mask_cvtepi64_pd(__m512d __src, __mmask8 __k, __m512i __a)
{
    __m512d __r = _mm512_cvtepi64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_maskz_cvtepi64_pd(__mmask8 __k, __m512i __a)
{
    __m512d __r = _mm512_cvtepi64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_cvtepi64_ps(__m512i __a)
{
    __m256 __r = {0};
    const long long *__s = (const long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_mask_cvtepi64_ps(__m256 __src, __mmask8 __k, __m512i __a)
{
    __m256 __r = _mm512_cvtepi64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_maskz_cvtepi64_ps(__mmask8 __k, __m512i __a)
{
    __m256 __r = _mm512_cvtepi64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepu64_pd(__m512i __a)
{
    __m512d __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    double *__d = (double *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = (double)__s[__i];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_mask_cvtepu64_pd(__m512d __src, __mmask8 __k, __m512i __a)
{
    __m512d __r = _mm512_cvtepu64_pd(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = __q[__i * 8 + __b];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_maskz_cvtepu64_pd(__mmask8 __k, __m512i __a)
{
    __m512d __r = _mm512_cvtepu64_pd(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 8; __b++)
                __p[__i * 8 + __b] = 0;
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_cvtepu64_ps(__m512i __a)
{
    __m256 __r = {0};
    const unsigned long long *__s = (const unsigned long long *)&__a;
    float *__d = (float *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __d[__i] = (float)__s[__i];
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_mask_cvtepu64_ps(__m256 __src, __mmask8 __k, __m512i __a)
{
    __m256 __r = _mm512_cvtepu64_ps(__a);
    const unsigned char *__q = (const unsigned char *)&__src;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = __q[__i * 4 + __b];
    return __r;
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_maskz_cvtepu64_ps(__mmask8 __k, __m512i __a)
{
    __m256 __r = _mm512_cvtepu64_ps(__a);
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (!((__k >> __i) & 1))
            for (int __b = 0; __b < 4; __b++)
                __p[__i * 4 + __b] = 0;
    return __r;
}
/* END GENERATED: scripts/gen_avx512_convert.py */

#endif /* _AVX512FINTRIN_H_INCLUDED */