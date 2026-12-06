/* CCC compiler bundled avx512fintrin.h - AVX-512 Foundation intrinsics */
#ifndef _AVX512FINTRIN_H_INCLUDED
#define _AVX512FINTRIN_H_INCLUDED

#include <avx2intrin.h>

/* AVX-512 512-bit vector types */
/* Unaligned variants */
/* AVX-512 mask types */
typedef unsigned char __mmask8;
typedef unsigned short __mmask16;
typedef unsigned int __mmask32;
typedef unsigned long long __mmask64;

/* === Builtin declarations for 512-bit float arithmetic ===
 * These map to single EVEX instructions.  Declared here so the header
 * is self-contained; the definitions live in the backend. */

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
__mmask8  __lccc_simd512_pd_vcmpeqpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpeqps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpgepd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpgeps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpgtpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpgtps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmplepd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpleps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpltpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpltps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpneqpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpneqps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpngepd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpngeps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpngtpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpngtps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpnlepd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpnleps512(long, __m512 __a, __m512 __b);
__mmask8  __lccc_simd512_pd_vcmpnltpd512(long, __m512d __a, __m512d __b);
__mmask16 __lccc_simd512_ps_vcmpnltps512(long, __m512 __a, __m512 __b);

/* === Load / Store === */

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

/* Masked load/store for 512-bit */
static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_mask_loadu_ps(__m512 __src, __mmask16 __k, void const *__p)
{
    __m512 __r = __lccc_simd512_i_vmovdqu64_load(0, __p);
    /* merge: where __k bit is 0, keep __src element */
    __m512i __ri = (__m512i)__r;
    __m512i __si = (__m512i)__src;
    __m512i __m;
    /* build mask from __k: 0xFFFFFFFF for kept lanes, 0 for zeroed lanes */
    __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
    };
    __ri = (__m512i)((__m512)(__ri & __m) | (__m512)(__si & ~__m));
    return *(__m512 *)&__ri;
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_mask_loadu_pd(__m512d __src, __mmask8 __k, void const *__p)
{
    __m512d __r = *(__m512d *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
    __m512i __ri = (__m512i)__r;
    __m512i __si = (__m512i)__src;
    __m512i __m = (__m512i){
        (__k & 0x01) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x02) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x04) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x08) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x10) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x20) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x40) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x80) ? ~(__m512i)0 : (__m512i)0,
    };
    __ri = (__m512i)((__m512d)(__ri & __m) | (__m512d)(__si & ~__m));
    return *(__m512d *)&__ri;
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_mask_storeu_ps(void *__p, __mmask16 __k, __m512 __a)
{
    /* store only masked lanes, keep memory for unmasked */
    __m512 __old = __mm512_loadu_ps(__p);
    __m512i __ai = (__m512i)__a;
    __m512i __oi = (__m512i)__old;
    __m512i __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
    __m512i __r = (__m512i)((__m512)(__ai & __m) | (__m512)(__oi & ~__m));
    __lccc_simd512_i_vmovdqu64_store(0, __p, __r);
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_mask_storeu_pd(void *__p, __mmask8 __k, __m512d __a)
{
    __m512d __old = __mm512_loadu_pd(__p);
    __m512i __ai = (__m512i)__a;
    __m512i __oi = (__m512i)__old;
    __m512i __m = (__m512i){
        (__k & 0x01) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x02) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x04) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x08) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x10) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x20) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x40) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x80) ? ~(__m512i)0 : (__m512i)0,
    };
    __m512i __r = (__m512i)((__m512d)(__ai & __m) | (__m512d)(__oi & ~__m));
    __lccc_simd512_i_vmovdqu64_store(0, __p, __r);
}

/* Masked zeroing load/store */
static __inline__ __m512 __attribute__((__always_inline__, __artificial__))
_mm512_maskz_loadu_ps(__mmask16 __k, void const *__p)
{
    __m512 __r = __mm512_loadu_ps(__p);
    __m512i __ri = (__m512i)__r;
    __m512i __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
    return *(__m512 *)&(__ri & __m);
}

static __inline__ __m512d __attribute__((__always_inline__, __artificial__))
_mm512_maskz_loadu_pd(__mmask8 __k, void const *__p)
{
    __m512d __r = __mm512_loadu_pd(__p);
    __m512i __ri = (__m512i)__r;
    __m512i __m = (__m512i){
        (__k & 0x01) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x02) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x04) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x08) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x10) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x20) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x40) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x80) ? ~(__m512i)0 : (__m512i)0,
    };
    return *(__m512d *)&(__ri & __m);
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_maskz_storeu_ps(void *__p, __mmask16 __k, __m512 __a)
{
    __m512i __ai = (__m512i)__a;
    __m512i __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
    __lccc_simd512_i_vmovdqu64_store(0, __p, __ai & __m);
}

static __inline__ void __attribute__((__always_inline__, __artificial__))
_mm512_maskz_storeu_pd(void *__p, __mmask8 __k, __m512d __a)
{
    __m512i __ai = (__m512i)__a;
    __m512i __m = (__m512i){
        (__k & 0x01) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x02) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x04) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x08) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x10) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x20) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x40) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x80) ? ~(__m512i)0 : (__m512i)0,
    };
    __lccc_simd512_i_vmovdqu64_store(0, __p, __ai & __m);
}

/* === Set === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setzero_si512(void)
{
    return (__m512i){  0LL, 0LL, 0LL, 0LL, 0LL, 0LL, 0LL, 0LL  };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_setzero_ps(void)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = 0.0f;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_setzero_pd(void)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = 0.0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi64(long long __e7, long long __e6, long long __e5, long long __e4,
                 long long __e3, long long __e2, long long __e1, long long __e0)
{
    return (__m512i){  __e0, __e1, __e2, __e3, __e4, __e5, __e6, __e7  };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi32(int __e15, int __e14, int __e13, int __e12,
                 int __e11, int __e10, int __e9, int __e8,
                 int __e7, int __e6, int __e5, int __e4,
                 int __e3, int __e2, int __e1, int __e0)
{
    __m512i __r;
    int *__p = (int *)&__r;
    __p[0]=__e0; __p[1]=__e1; __p[2]=__e2; __p[3]=__e3;
    __p[4]=__e4; __p[5]=__e5; __p[6]=__e6; __p[7]=__e7;
    __p[8]=__e8; __p[9]=__e9; __p[10]=__e10; __p[11]=__e11;
    __p[12]=__e12; __p[13]=__e13; __p[14]=__e14; __p[15]=__e15;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi32(int __e0, int __e1, int __e2, int __e3,
                  int __e4, int __e5, int __e6, int __e7,
                  int __e8, int __e9, int __e10, int __e11,
                  int __e12, int __e13, int __e14, int __e15)
{
    return _mm512_set_epi32(__e15,__e14,__e13,__e12,__e11,__e10,__e9,__e8,
                            __e7,__e6,__e5,__e4,__e3,__e2,__e1,__e0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set4_epi32(int __d, int __c, int __b, int __a)
{
    return _mm512_set_epi32(__d,__c,__b,__a, __d,__c,__b,__a, __d,__c,__b,__a, __d,__c,__b,__a);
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
    __m512i __r;
    unsigned char *__p = (unsigned char *)&__r;
    __p[0]=__q00; __p[1]=__q01; __p[2]=__q02; __p[3]=__q03; __p[4]=__q04; __p[5]=__q05; __p[6]=__q06; __p[7]=__q07;
    __p[8]=__q08; __p[9]=__q09; __p[10]=__q10; __p[11]=__q11; __p[12]=__q12; __p[13]=__q13; __p[14]=__q14; __p[15]=__q15;
    __p[16]=__q16; __p[17]=__q17; __p[18]=__q18; __p[19]=__q19; __p[20]=__q20; __p[21]=__q21; __p[22]=__q22; __p[23]=__q23;
    __p[24]=__q24; __p[25]=__q25; __p[26]=__q26; __p[27]=__q27; __p[28]=__q28; __p[29]=__q29; __p[30]=__q30; __p[31]=__q31;
    __p[32]=__q32; __p[33]=__q33; __p[34]=__q34; __p[35]=__q35; __p[36]=__q36; __p[37]=__q37; __p[38]=__q38; __p[39]=__q39;
    __p[40]=__q40; __p[41]=__q41; __p[42]=__q42; __p[43]=__q43; __p[44]=__q44; __p[45]=__q45; __p[46]=__q46; __p[47]=__q47;
    __p[48]=__q48; __p[49]=__q49; __p[50]=__q50; __p[51]=__q51; __p[52]=__q52; __p[53]=__q53; __p[54]=__q54; __p[55]=__q55;
    __p[56]=__q56; __p[57]=__q57; __p[58]=__q58; __p[59]=__q59; __p[60]=__q60; __p[61]=__q61; __p[62]=__q62; __p[63]=__q63;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set1_epi8(char __a)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpbroadcastb512(0, __a));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set1_epi16(short __a)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpbroadcastw512(0, __a));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set1_epi32(int __a)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpbroadcastd512(0, __a));
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set1_epi64(long long __a)
{
    return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpbroadcastq512(0, __a));
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_set1_ps(float __a)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = __a;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_set1_pd(double __a)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = __a;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi16(short __e15, short __e14, short __e13, short __e12,
                 short __e11, short __e10, short __e9, short __e8,
                 short __e7, short __e6, short __e5, short __e4,
                 short __e3, short __e2, short __e1, short __e0,
                 short __e31, short __e30, short __e29, short __e28,
                 short __e27, short __e26, short __e25, short __e24,
                 short __e23, short __e22, short __e21, short __e20,
                 short __e19, short __e18, short __e17, short __e16)
{
    __m512i __r;
    short *__p = (short *)&__r;
    __p[0]=__e0;  __p[1]=__e1;  __p[2]=__e2;  __p[3]=__e3;
    __p[4]=__e4;  __p[5]=__e5;  __p[6]=__e6;  __p[7]=__e7;
    __p[8]=__e8;  __p[9]=__e9;  __p[10]=__e10; __p[11]=__e11;
    __p[12]=__e12; __p[13]=__e13; __p[14]=__e14; __p[15]=__e15;
    __p[16]=__e16; __p[17]=__e17; __p[18]=__e18; __p[19]=__e19;
    __p[20]=__e20; __p[21]=__e21; __p[22]=__e22; __p[23]=__e23;
    __p[24]=__e24; __p[25]=__e25; __p[26]=__e26; __p[27]=__e27;
    __p[28]=__e28; __p[29]=__e29; __p[30]=__e30; __p[31]=__e31;
    return __r;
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
    return _mm512_set_epi16(__e31,__e30,__e29,__e28,__e27,__e26,__e25,__e24,
                            __e23,__e22,__e21,__e20,__e19,__e18,__e17,__e16,
                            __e15,__e14,__e13,__e12,__e11,__e10,__e9,__e8,
                            __e7,__e6,__e5,__e4,__e3,__e2,__e1,__e0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi64x(long long __e0, long long __e1, long long __e2, long long __e3)
{
    return _mm512_set_epi64(__e3, __e2, __e1, __e0, 0, 0, 0, 0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_setr_epi32x16(int __e0, int __e1, int __e2, int __e3,
                     int __e4, int __e5, int __e6, int __e7,
                     int __e8, int __e9, int __e10, int __e11,
                     int __e12, int __e13, int __e14, int __e15)
{
    return _mm512_set_epi32(__e15,__e14,__e13,__e12,__e11,__e10,__e9,__e8,
                            __e7,__e6,__e5,__e4,__e3,__e2,__e1,__e0);
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_m128i(__m128i __a, __m128i __b)
{
    return (__m512i){ (__m128i)__a, (__m128i)__b,
                      (__m128i)__a, (__m128i)__b,
                      (__m128i)__a, (__m128i)__b,
                      (__m128i)__a, (__m128i)__b };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set_epi64x(long long __e3, long long __e2, long long __e1, long long __e0)
{
    return _mm512_set_epi64(__e3, __e2, __e1, __e0, 0, 0, 0, 0);
}

/* === Set4 for pd/ps === */

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_set4_ps(float __d, float __c, float __b, float __a)
{
    __m512 __r;
    __r[0]=__a; __r[1]=__b; __r[2]=__c; __r[3]=__d;
    __r[4]=__a; __r[5]=__b; __r[6]=__c; __r[7]=__d;
    __r[8]=__a; __r[9]=__b; __r[10]=__c; __r[11]=__d;
    __r[12]=__a; __r[13]=__b; __r[14]=__c; __r[15]=__d;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_set4_pd(double __d, double __c, double __b, double __a)
{
    __m512d __r;
    __r[0]=__a; __r[1]=__b; __r[2]=__c; __r[3]=__d;
    __r[4]=__a; __r[5]=__b; __r[6]=__c; __r[7]=__d;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_set4_epi64(long long __d, long long __c, long long __b, long long __a)
{
    return _mm512_set_epi64(__d,__c,__b,__a, __d,__c,__b,__a);
}

/* === Undefined === */

#define _mm512_undefined_ps()   ((__m512)  __builtin_ia32_undefined_ps())
#define _mm512_undefined_pd()   ((__m512d) __builtin_ia32_undefined_pd())
#define _mm512_undefined_si512() ((__m512i) __builtin_ia32_undefined_si512())
#define _mm512_undefined_epi32() _mm512_undefined_si512()

/* === Extract === */

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi32(__m512i __a, int __imm)
{
    return ((int *)(&__a))[__imm & 15];
}

static __inline__ long long __attribute__((__always_inline__))
_mm512_extract_epi64(__m512i __a, int __imm)
{
    return ((long long *)(&__a))[__imm & 7];
}

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi8(__m512i __a, int __imm)
{
    return ((char *)(&__a))[__imm & 63];
}

static __inline__ int __attribute__((__always_inline__))
_mm512_extract_epi16(__m512i __a, int __imm)
{
    return ((short *)(&__a))[__imm & 31];
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_extracti128_si512(__m512i __a, int __imm)
{
    return ((__m128i *)(&__a))[__imm & 3];
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm512_extractf128_ps(__m512 __a, int __imm)
{
    return ((__m128 *)(&__a))[__imm & 3];
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm512_extractf128_pd(__m512d __a, int __imm)
{
    return ((__m128d *)(&__a))[__imm & 3];
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_extractf32x8_ps(__m512 __a, int __imm)
{
    return ((__m256 *)(&__a))[__imm & 1];
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm512_extractf64x4_pd(__m512d __a, int __imm)
{
    return ((__m256d *)(&__a))[__imm & 1];
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_extracti32x8_epi32(__m512i __a, int __imm)
{
    return ((__m256i *)(&__a))[__imm & 1];
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_extracti64x4_epi64(__m512i __a, int __imm)
{
    return ((__m256i *)(&__a))[__imm & 1];
}

/* === Insert === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi32(__m512i __a, int __b, int __imm)
{
    ((int *)(&__a))[__imm & 15] = __b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi64(__m512i __a, long long __b, int __imm)
{
    ((long long *)(&__a))[__imm & 7] = __b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi8(__m512i __a, int __b, int __imm)
{
    ((char *)(&__a))[__imm & 63] = (char)__b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_insert_epi16(__m512i __a, int __b, int __imm)
{
    ((short *)(&__a))[__imm & 31] = (short)__b;
    return __a;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_inserti128_si512(__m512i __a, __m128i __b, int __imm)
{
    ((__m128i *)(&__a))[__imm & 3] = __b;
    return __a;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_insertf128_ps(__m512 __a, __m128 __b, int __imm)
{
    ((__m128 *)(&__a))[__imm & 3] = __b;
    return __a;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_insertf128_pd(__m512d __a, __m128d __b, int __imm)
{
    ((__m128d *)(&__a))[__imm & 3] = __b;
    return __a;
}

/* === Cast === */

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
    return (__m512d){ __a[0], __a[1], __a[0], __a[1], __a[0], __a[1], __a[0], __a[1] };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castpd256_pd512(__m256d __a)
{
    return (__m512d){ __a[0], __a[1], __a[2], __a[3],
                      __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castpd512_pd128(__m512d __a)
{
    return (__m128d){ __a[0], __a[1] };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_castpd512_pd256(__m512d __a)
{
    return (__m256d){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castps128_ps512(__m128 __a)
{
    return (__m512){ __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3],
                     __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_castps256_ps512(__m256 __a)
{
    return (__m512){ __a[0], __a[1], __a[2], __a[3], __a[4], __a[5], __a[6], __a[7],
                     __a[0], __a[1], __a[2], __a[3], __a[4], __a[5], __a[6], __a[7] };
}

static __inline__ __m128 __attribute__((__always_inline__))
_mm512_castps512_ps128(__m512 __a)
{
    return (__m128){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm512_castpd512_pd128x(__m512d __a)
{
    return (__m128d){ __a[0], __a[1] };
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm512_castpd512_pd256x(__m512d __a)
{
    return (__m256d){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_castps512_ps256(__m512 __a)
{
    return (__m256){ __a[0], __a[1], __a[2], __a[3], __a[4], __a[5], __a[6], __a[7] };
}

static __inline__ __m128i __attribute__((__always_inline__))
_mm512_castsi512_si128(__m512i __a)
{
    return (__m128i){ __a[0], __a[1], __a[2], __a[3] };
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm512_castsi512_si256(__m512i __a)
{
    return (__m256i){ __a[0], __a[1], __a[2], __a[3],
                      __a[4], __a[5], __a[6], __a[7] };
}

static __inline__ __m128d __attribute__((__always_inline__))
_mm512_castpd512_pd128_v2(__m512d __a)
{
    return (__m128d){ __a[0], __a[1] };
}

/* pd <-> ps casts */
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

/* === FP Arithmetic === */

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

#define _mm512_and_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vandpd512(0, __a, __b))

#define _mm512_and_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vandps512(0, __a, __b))

#define _mm512_or_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vorpd512(0, __a, __b))

#define _mm512_or_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vorps512(0, __a, __b))

#define _mm512_xor_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vxorpd512(0, __a, __b))

#define _mm512_xor_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vxorps512(0, __a, __b))

#define _mm512_andnot_pd(__a, __b) \
    __CCC_M512D_FROM_BUILTIN(__lccc_simd512_pd_vandnpd512(0, __a, __b))

#define _mm512_andnot_ps(__a, __b) \
    __CCC_M512_FROM_BUILTIN(__lccc_simd512_ps_vandnps512(0, __a, __b))

/* === FP Compare Masks === */

#define _mm512_cmpeq_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpeqpd512(0, __a, __b)

#define _mm512_cmpeq_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpeqps512(0, __a, __b)

#define _mm512_cmpge_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpgepd512(0, __a, __b)

#define _mm512_cmpge_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpgeps512(0, __a, __b)

#define _mm512_cmpgt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpgtpd512(0, __a, __b)

#define _mm512_cmpgt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpgtps512(0, __a, __b)

#define _mm512_cmple_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmplepd512(0, __a, __b)

#define _mm512_cmple_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpleps512(0, __a, __b)

#define _mm512_cmplt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpltpd512(0, __a, __b)

#define _mm512_cmplt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpltps512(0, __a, __b)

#define _mm512_cmpneq_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpneqpd512(0, __a, __b)

#define _mm512_cmpneq_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpneqps512(0, __a, __b)

#define _mm512_cmpnge_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpngepd512(0, __a, __b)

#define _mm512_cmpnge_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpngeps512(0, __a, __b)

#define _mm512_cmpngt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpngtpd512(0, __a, __b)

#define _mm512_cmpngt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpngtps512(0, __a, __b)

#define _mm512_cmpnle_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpnlepd512(0, __a, __b)

#define _mm512_cmpnle_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpnleps512(0, __a, __b)

#define _mm512_cmpnlt_pd_mask(__a, __b) \
    (__mmask8)__lccc_simd512_pd_vcmpnltpd512(0, __a, __b)

#define _mm512_cmpnlt_ps_mask(__a, __b) \
    (__mmask16)__lccc_simd512_ps_vcmpnltps512(0, __a, __b)

/* === Masked FP compare variants === */

#define _mm512_mask_cmpeq_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmpeqpd512(0, __a, __b))

#define _mm512_mask_cmpeq_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpeqps512(0, __a, __b))

#define _mm512_mask_cmpge_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmpgepd512(0, __a, __b))

#define _mm512_mask_cmpge_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpgeps512(0, __a, __b))

#define _mm512_mask_cmpgt_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmpgtpd512(0, __a, __b))

#define _mm512_mask_cmpgt_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpgtps512(0, __a, __b))

#define _mm512_mask_cmple_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmplepd512(0, __a, __b))

#define _mm512_mask_cmple_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpleps512(0, __a, __b))

#define _mm512_mask_cmplt_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmpltpd512(0, __a, __b))

#define _mm512_mask_cmplt_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpltps512(0, __a, __b))

#define _mm512_mask_cmpneq_pd_mask(__k, __a, __b) \
    (__mmask8)(__CCC_MASK_ARG(__mmask8, __k) & __lccc_simd512_pd_vcmpneqpd512(0, __a, __b))

#define _mm512_mask_cmpneq_ps_mask(__k, __a, __b) \
    (__mmask16)(__CCC_MASK_ARG(__mmask16, __k) & __lccc_simd512_ps_vcmpneqps512(0, __a, __b))

/* === FP Abs === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_abs_pd(__m512d __a)
{
    /* clear sign bit */
    __m512d __abs_mask = (__m512d){
        0x7fffffffffffffffULL, 0x7fffffffffffffffULL,
        0x7fffffffffffffffULL, 0x7fffffffffffffffULL,
        0x7fffffffffffffffULL, 0x7fffffffffffffffULL,
        0x7fffffffffffffffULL, 0x7fffffffffffffffULL
    };
    return __a & __abs_mask;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_abs_ps(__m512 __a)
{
    __m512 __abs_mask = (__m512){
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff,
        0x7fffffff, 0x7fffffff, 0x7fffffff, 0x7fffffff
    };
    return __a & __abs_mask;
}

/* === FP Round === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_round_pd(__m512d __a, int __mode)
{
    __m512d __r;
    for (int __i = 0; __i < 8; __i++) {
        double __v = __a[__i];
        switch (__mode & 3) {
        case 0: __r[__i] = __builtin_round(__v); break; /* nearest */
        case 1: __r[__i] = __builtin_floor(__v); break; /* down */
        case 2: __r[__i] = __builtin_ceil(__v); break;  /* up */
        case 3: __r[__i] = __builtin_trunc(__v); break; /* zero */
        }
    }
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_round_ps(__m512 __a, int __mode)
{
    __m512 __r;
    for (int __i = 0; __i < 16; __i++) {
        float __v = __a[__i];
        switch (__mode & 3) {
        case 0: __r[__i] = __builtin_roundf(__v); break;
        case 1: __r[__i] = __builtin_floorf(__v); break;
        case 2: __r[__i] = __builtin_ceilf(__v); break;
        case 3: __r[__i] = __builtin_truncf(__v); break;
        }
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

/* === Integer Bitwise (32/64-bit aliases) === */

#define _mm512_and_epi32(__a, __b) _mm512_and_si512(__a, __b)
#define _mm512_or_epi32(__a, __b)  _mm512_or_si512(__a, __b)
#define _mm512_xor_epi32(__a, __b) _mm512_xor_si512(__a, __b)
#define _mm512_andnot_epi32(__a, __b) _mm512_andnot_si512(__a, __b)

#define _mm512_and_epi64(__a, __b) _mm512_and_si512(__a, __b)
#define _mm512_or_epi64(__a, __b)  _mm512_or_si512(__a, __b)
#define _mm512_xor_epi64(__a, __b) _mm512_xor_si512(__a, __b)
#define _mm512_andnot_epi64(__a, __b) _mm512_andnot_si512(__a, __b)

/* === Broadcast === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i32x4(__m128i __a)
{
    return (__m512i){ __a, __a, __a, __a };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i64x4(__m128i __a)
{
    return (__m512i){ __a, __a, __a, __a };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i32x2(__m64 __a)
{
    /* __m64 is 64-bit, broadcast to all 8 lanes */
    return (__m512i){ (__m128i)__a, (__m128i)__a,
                      (__m128i)__a, (__m128i)__a,
                      (__m128i)__a, (__m128i)__a,
                      (__m128i)__a, (__m128i)__a };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcast_i64x2(__m128i __a)
{
    return (__m512i){ __a, __a, __a, __a };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastf32x4(__m128 __a)
{
    return (__m512){ __a, __a, __a, __a };
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_broadcastf64x2(__m128d __a)
{
    return (__m512d){ __a, __a, __a, __a };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastmb_epi64(__mmask8 __k)
{
    /* Broadcast mask bits to 64-bit elements: all-ones if bit set, all-zeros if not */
    return (__m512i){
        (__k & 0x01) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x02) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x04) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x08) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x10) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x20) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x40) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x80) ? ~(__m512i)0 : (__m512i)0,
    };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastmw_epi32(__mmask16 __k)
{
    return (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_broadcastq_epi64(__m128i __a)
{
    /* Broadcast low 64 bits to all 8 lanes */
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

/* === Shift / Align === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_alignr_epi32(__m512i __a, __m512i __b, int __imm)
{
    /* Right-align by __imm 32-bit elements, shifting in from __a */
    int __n = __imm & 15;
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pb = (int *)&__b;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        int __src_idx = __i - __n;
        __pr[__i] = (__src_idx >= 0 && __src_idx < 16) ? __pb[__src_idx] : __pa[__i];
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_alignr_epi64(__m512i __a, __m512i __b, int __imm)
{
    int __n = __imm & 7;
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pb = (long long *)&__b;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        int __src_idx = __i - __n;
        __pr[__i] = (__src_idx >= 0 && __src_idx < 8) ? __pb[__src_idx] : __pa[__i];
    }
    return __r;
}

/* === BSLLI / BSRLI === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_bslli_epi128(__m512i __a, int __imm)
{
    /* Byte shift left by __imm 128-bit lanes */
    int __n = (__imm & 3) * 16; /* bytes per lane */
    __m512i __r = __a;
    unsigned char *__pa = (unsigned char *)&__a;
    unsigned char *__pr = (unsigned char *)&__r;
    if (__n >= 64) return __r;
    for (int __i = 0; __i < 64 - __n; __i++)
        __pr[__i + __n] = __pa[__i];
    for (int __i = 0; __i < __n; __i++)
        __pr[__i] = 0;
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_bsrli_epi128(__m512i __a, int __imm)
{
    int __n = (__imm & 3) * 16;
    __m512i __r = __a;
    unsigned char *__pa = (unsigned char *)&__a;
    unsigned char *__pr = (unsigned char *)&__r;
    if (__n >= 64) return __r;
    for (int __i = __n; __i < 64; __i++)
        __pr[__i - __n] = __pa[__i];
    for (int __i = 64 - __n; __i < 64; __i++)
        __pr[__i] = 0;
    return __r;
}

/* === LZCNT === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_lzcnt_epi32(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        unsigned __v = (unsigned)__pa[__i];
        if (__v == 0) __pr[__i] = 32;
        else {
            int __c = 0;
            while (!(__v & 0x80000000U)) { __c++; __v <<= 1; }
            __pr[__i] = __c;
        }
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_lzcnt_epi64(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        unsigned long long __v = (unsigned long long)__pa[__i];
        if (__v == 0) __pr[__i] = 64;
        else {
            int __c = 0;
            while (!(__v & ((unsigned long long)1 << 63))) { __c++; __v <<= 1; }
            __pr[__i] = __c;
        }
    }
    return __r;
}

/* === Mask2Int === */

static __inline__ int __attribute__((__always_inline__))
_mm512_mask2int(__mmask16 __k)
{
    return (int)__k;
}

/* === MUL_EPI32 === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mul_epi32(__m512i __a, __m512i __b)
{
    /* Multiply low 32-bit elements, keep low 32 bits of result, zero upper */
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pb = (int *)&__b;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i += 2) {
        __pr[__i]   = __pa[__i] * __pb[__i];
        __pr[__i+1] = 0;
    }
    return __r;
}

/* === MULLO_EPI64 / MULOX_EPI64 === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mullo_epi64(__m512i __a, __m512i __b)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pb = (long long *)&__b;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] * __pb[__i];
    return __r;
}

/* === MULHRS_EPI16 === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mulhrs_epi16(__m512i __a, __m512i __b)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    short *__pb = (short *)&__b;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        /* signed 16x16->32 multiply, take bits [30:15] with rounding */
        int __r32 = (int)__pa[__i] * (int)__pb[__i];
        __r32 = (__r32 + 0x4000) >> 15;
        __pr[__i] = (short)__r32;
    }
    return __r;
}

/* === MOVEDUP / MOVEHDUP / MOVELDUPD === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_movedup_pd(__m128d __a)
{
    return (__m512d){ __a[0], __a[0], __a[1], __a[1],
                      __a[0], __a[0], __a[1], __a[1] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_movehdup_ps(__m128 __a)
{
    return (__m512){ __a[2], __a[3], __a[2], __a[3],
                     __a[6], __a[7], __a[6], __a[7],
                     __a[10], __a[11], __a[10], __a[11],
                     __a[14], __a[15], __a[14], __a[15] };
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_moveldup_ps(__m128 __a)
{
    return (__m512){ __a[0], __a[1], __a[0], __a[1],
                     __a[4], __a[5], __a[4], __a[5],
                     __a[8], __a[9], __a[8], __a[9],
                     __a[12], __a[13], __a[12], __a[13] };
}

/* === Permute FP (simple shuffle) === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_permute_pd(__m512d __a, int __imm)
{
    /* Two-element lane permute within each 128-bit lane */
    __m512d __r;
    int __sel0 = __imm & 1;
    int __sel1 = (__imm >> 1) & 1;
    __r[0] = __a[__sel0 * 2];
    __r[1] = __a[__sel0 * 2 + 1];
    __r[2] = __a[2 + __sel1 * 2];
    __r[3] = __a[2 + __sel1 * 2 + 1];
    __r[4] = __a[4 + __sel0 * 2];
    __r[5] = __a[4 + __sel0 * 2 + 1];
    __r[6] = __a[6 + __sel1 * 2];
    __r[7] = __a[6 + __sel1 * 2 + 1];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_permute_ps(__m512 __a, int __imm)
{
    /* Four-element lane permute within each 128-bit lane */
    __m512 __r;
    int __sel[4];
    __sel[0] = __imm & 3;
    __sel[1] = (__imm >> 2) & 3;
    __sel[2] = (__imm >> 4) & 3;
    __sel[3] = (__imm >> 6) & 3;
    for (int __lane = 0; __lane < 4; __lane++) {
        int __base = __lane * 4;
        __r[__base + 0] = __a[__base + __sel[__lane]];
        __r[__base + 1] = __a[__base + __sel[__lane]];
        __r[__base + 2] = __a[__base + __sel[__lane]];
        __r[__base + 3] = __a[__base + __sel[__lane]];
    }
    return __r;
}

/* === Shuffle FP === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_shuffle_f64x2(__m512d __a, __m512d __b, int __imm)
{
    /* Select 2 elements from a and 2 from b per 128-bit lane */
    __m512d __r;
    int __sel_a0 = __imm & 1;
    int __sel_a1 = (__imm >> 1) & 1;
    int __sel_b0 = (__imm >> 2) & 1;
    int __sel_b1 = (__imm >> 3) & 1;
    __r[0] = __a[__sel_a0 * 2];     __r[1] = __a[__sel_a0 * 2 + 1];
    __r[2] = __b[__sel_b0 * 2 + 2]; __r[3] = __b[__sel_b0 * 2 + 3];
    __r[4] = __a[4 + __sel_a1 * 2]; __r[5] = __a[4 + __sel_a1 * 2 + 1];
    __r[6] = __b[6 + __sel_b1 * 2]; __r[7] = __b[6 + __sel_b1 * 2 + 1];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_shuffle_f32x4(__m512 __a, __m512 __b, int __imm)
{
    __m512 __r;
    /* Each 128-bit lane: pick 4 from a or b based on imm bits */
    for (int __lane = 0; __lane < 4; __lane++) {
        int __base = __lane * 4;
        int __use_a = (__imm >> (__lane * 2)) & 1;
        const float *__src = __use_a ? (const float *)&__a : (const float *)&__b;
        __r[__base + 0] = __src[0]; __r[__base + 1] = __src[1];
        __r[__base + 2] = __src[2]; __r[__base + 3] = __src[3];
    }
    return __r;
}

/* === Extract/Insert FP === */

static __inline__ __m256 __attribute__((__always_inline__))
_mm512_extractf32x4_ps(__m512 __a, int __imm)
{
    return ((__m256 *)(&__a))[__imm & 1];
}

static __inline__ __m256d __attribute__((__always_inline__))
_mm512_extractf64x2_pd(__m512d __a, int __imm)
{
    return ((__m256d *)(&__a))[__imm & 1];
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_insertf32x4(__m512 __a, __m128 __b, int __imm)
{
    /* imm[0] selects 128-bit lane within 256-bit half, imm[1] selects half */
    int __lane = __imm & 3;
    __m512 __r = __a;
    ((__m128 *)&__r)[__lane] = __b;
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_insertf64x2(__m512d __a, __m128d __b, int __imm)
{
    int __lane = __imm & 3;
    __m512d __r = __a;
    ((__m128d *)&__r)[__lane] = __b;
    return __r;
}

/* === Load/Store integer === */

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

/* === Streaming === */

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

/* === Test / Testn masks === */

static __inline__ int __attribute__((__always_inline__))
_mm512_test_epi8_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_and_si512(__a, __b);
    int __mask = 0;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 64; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_testn_epi8_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_andnot_si512(__a, __b);
    int __mask = 0;
    unsigned char *__p = (unsigned char *)&__r;
    for (int __i = 0; __i < 64; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_test_epi16_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_and_si512(__a, __b);
    int __mask = 0;
    unsigned short *__p = (unsigned short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_testn_epi16_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_andnot_si512(__a, __b);
    int __mask = 0;
    unsigned short *__p = (unsigned short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_test_epi32_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_and_si512(__a, __b);
    int __mask = 0;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_testn_epi32_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_andnot_si512(__a, __b);
    int __mask = 0;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_test_epi64_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_and_si512(__a, __b);
    int __mask = 0;
    unsigned long long *__p = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

static __inline__ int __attribute__((__always_inline__))
_mm512_testn_epi64_mask(__m512i __a, __m512i __b)
{
    __m512i __r = _mm512_andnot_si512(__a, __b);
    int __mask = 0;
    unsigned long long *__p = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        if (__p[__i]) __mask |= (1 << __i);
    return __mask;
}

/* === Unpack FP === */

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_unpackhi_pd(__m512d __a, __m512d __b)
{
    __m512d __r;
    __r[0] = __a[4]; __r[1] = __b[4];
    __r[2] = __a[5]; __r[3] = __b[5];
    __r[4] = __a[6]; __r[5] = __b[6];
    __r[6] = __a[7]; __r[7] = __b[7];
    return __r;
}

static __inline__ __m512d __attribute__((__always_inline__))
_mm512_unpacklo_pd(__m512d __a, __m512d __b)
{
    __m512d __r;
    __r[0] = __a[0]; __r[1] = __b[0];
    __r[2] = __a[1]; __r[3] = __b[1];
    __r[4] = __a[2]; __r[5] = __b[2];
    __r[6] = __a[3]; __r[7] = __b[3];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_unpackhi_ps(__m512 __a, __m512 __b)
{
    __m512 __r;
    __r[0] = __a[8];  __r[1] = __b[8];
    __r[2] = __a[9];  __r[3] = __b[9];
    __r[4] = __a[10]; __r[5] = __b[10];
    __r[6] = __a[11]; __r[7] = __b[11];
    __r[8]  = __a[12]; __r[9]  = __b[12];
    __r[10] = __a[13]; __r[11] = __b[13];
    __r[12] = __a[14]; __r[13] = __b[14];
    __r[14] = __a[15]; __r[15] = __b[15];
    return __r;
}

static __inline__ __m512 __attribute__((__always_inline__))
_mm512_unpacklo_ps(__m512 __a, __m512 __b)
{
    __m512 __r;
    __r[0] = __a[0]; __r[1] = __b[0];
    __r[2] = __a[1]; __r[3] = __b[1];
    __r[4] = __a[2]; __r[5] = __b[2];
    __r[6] = __a[3]; __r[7] = __b[3];
    __r[8] = __a[4];  __r[9] = __b[4];
    __r[10] = __a[5]; __r[11] = __b[5];
    __r[12] = __a[6]; __r[13] = __b[6];
    __r[14] = __a[7]; __r[15] = __b[7];
    return __r;
}

/* === Helper: load si512 from const pointer === */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_loadu_si512_from_ptr(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}



/* === CVT: Convert packed integers to/from FP === */

/* _mm512_cvtepi64_pd: convert 4 packed int64 to 4 packed float64 (lower half) */
static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepi64_pd(__m512i __a)
{
    __m512d __r;
    long long *__p = (long long *)&__a;
    for (int __i = 0; __i < 4; __i++)
        __r[__i] = (double)__p[__i];
    for (int __i = 4; __i < 8; __i++)
        __r[__i] = 0.0;
    return __r;
}

/* _mm512_cvtepi64_ps: convert 4 packed int64 to 4 packed float32 (lower half) */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_cvtepi64_ps(__m512i __a)
{
    __m512 __r;
    long long *__p = (long long *)&__a;
    for (int __i = 0; __i < 4; __i++)
        __r[__i] = (float)__p[__i];
    for (int __i = 4; __i < 16; __i++)
        __r[__i] = 0.0f;
    return __r;
}

/* _mm512_cvtepu32_pd: convert 8 packed uint32 to 8 packed float64 */
static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepu32_pd(__m512i __a)
{
    __m512d __r;
    unsigned int *__p = (unsigned int *)&__a;
    for (int __i = 0; __i < 8; __i++)
        __r[__i] = (double)__p[__i];
    return __r;
}

/* _mm512_cvtepu32_ps: convert 16 packed uint32 to 16 packed float32 */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_cvtepu32_ps(__m512i __a)
{
    __m512 __r;
    unsigned int *__p = (unsigned int *)&__a;
    for (int __i = 0; __i < 16; __i++)
        __r[__i] = (float)__p[__i];
    return __r;
}

/* _mm512_cvtepu64_pd: convert 4 packed uint64 to 4 packed float64 (lower half) */
static __inline__ __m512d __attribute__((__always_inline__))
_mm512_cvtepu64_pd(__m512i __a)
{
    __m512d __r;
    unsigned long long *__p = (unsigned long long *)&__a;
    for (int __i = 0; __i < 4; __i++)
        __r[__i] = (double)__p[__i];
    for (int __i = 4; __i < 8; __i++)
        __r[__i] = 0.0;
    return __r;
}

/* _mm512_cvtepu64_ps: convert 4 packed uint64 to 4 packed float32 (lower half) */
static __inline__ __m512 __attribute__((__always_inline__))
_mm512_cvtepu64_ps(__m512i __a)
{
    __m512 __r;
    unsigned long long *__p = (unsigned long long *)&__a;
    for (int __i = 0; __i < 4; __i++)
        __r[__i] = (float)__p[__i];
    for (int __i = 4; __i < 16; __i++)
        __r[__i] = 0.0f;
    return __r;
}

/* _mm512_cvtpd_epi64: convert 4 packed float64 to 4 packed int64 (lower half) */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtpd_epi64(__m512d __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((long long *)&__r)[__i] = (long long)__a[__i];
    for (int __i = 4; __i < 8; __i++)
        ((long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvtpd_epu32: convert 4 packed float64 to 8 packed uint32 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtpd_epu32(__m512d __a)
{
    __m512i __r;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __p[__i * 2] = (unsigned int)__a[__i];
        __p[__i * 2 + 1] = 0;
    }
    return __r;
}

/* _mm512_cvtpd_epu64: convert 4 packed float64 to 4 packed uint64 (lower half) */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtpd_epu64(__m512d __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((unsigned long long *)&__r)[__i] = (unsigned long long)__a[__i];
    for (int __i = 4; __i < 8; __i++)
        ((unsigned long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvtps_epi64: convert 4 packed float32 to 4 packed int64 (lower half) */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epi64(__m512 __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((long long *)&__r)[__i] = (long long)__a[__i];
    for (int __i = 4; __i < 8; __i++)
        ((long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvtps_epu32: convert 8 packed float32 to 8 packed uint32 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epu32(__m512 __a)
{
    __m512i __r;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __p[__i] = (unsigned int)__a[__i];
    return __r;
}

/* _mm512_cvtps_epu64: convert 4 packed float32 to 4 packed uint64 (lower half) */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtps_epu64(__m512 __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((unsigned long long *)&__r)[__i] = (unsigned long long)__a[__i];
    for (int __i = 4; __i < 8; __i++)
        ((unsigned long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvttpd_epi64: convert with truncation, 4 float64 -> 4 int64 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttpd_epi64(__m512d __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((long long *)&__r)[__i] = (long long)__builtin_trunc(__a[__i]);
    for (int __i = 4; __i < 8; __i++)
        ((long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvttpd_epu32: convert with truncation, 4 float64 -> 8 uint32 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttpd_epu32(__m512d __a)
{
    __m512i __r;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        __p[__i * 2] = (unsigned int)__builtin_trunc(__a[__i]);
        __p[__i * 2 + 1] = 0;
    }
    return __r;
}

/* _mm512_cvttpd_epu64: convert with truncation, 4 float64 -> 4 uint64 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttpd_epu64(__m512d __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((unsigned long long *)&__r)[__i] = (unsigned long long)__builtin_trunc(__a[__i]);
    for (int __i = 4; __i < 8; __i++)
        ((unsigned long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvttps_epi64: convert with truncation, 4 float32 -> 4 int64 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epi64(__m512 __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((long long *)&__r)[__i] = (long long)__builtin_truncf(__a[__i]);
    for (int __i = 4; __i < 8; __i++)
        ((long long *)&__r)[__i] = 0;
    return __r;
}

/* _mm512_cvttps_epu32: convert with truncation, 8 float32 -> 8 uint32 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epu32(__m512 __a)
{
    __m512i __r;
    unsigned int *__p = (unsigned int *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __p[__i] = (unsigned int)__builtin_truncf(__a[__i]);
    return __r;
}

/* _mm512_cvttps_epu64: convert with truncation, 4 float32 -> 4 uint64 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvttps_epu64(__m512 __a)
{
    __m512i __r;
    for (int __i = 0; __i < 4; __i++)
        ((unsigned long long *)&__r)[__i] = (unsigned long long)__builtin_truncf(__a[__i]);
    for (int __i = 4; __i < 8; __i++)
        ((unsigned long long *)&__r)[__i] = 0;
    return __r;
}

/* === DBSAD_EPU8 === */

static __inline__ unsigned __attribute__((__always_inline__))
_mm512_dbsad_epu8(__m512i __a, __m512i __b, unsigned __c)
{
    /* Row-wise sum of absolute differences */
    unsigned __r = __c;
    unsigned char *__pa = (unsigned char *)&__a;
    unsigned char *__pb = (unsigned char *)&__b;
    for (int __i = 0; __i < 64; __i++) {
        unsigned char __va = __pa[__i];
        unsigned char __vb = __pb[__i];
        __r += (__va > __vb) ? (__va - __vb) : (__vb - __va);
    }
    return __r;
}

/* === CVTSD_F64 / CVTSS_F32 (scalar extract) === */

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

/* === CVTEPI* / CVTSEPI* / CVTUSEPI* narrowing conversions === */

/* _mm512_cvtepi16_epi8: truncate 32 int16 to 32 int8 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi16_epi8(__m512i __a)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 32; __i++)
        __pr[__i] = (char)__pa[__i];
    return __r;
}

/* _mm512_cvtepi32_epi16: truncate 16 int32 to 16 int16 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi32_epi16(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = (short)__pa[__i];
    return __r;
}

/* _mm512_cvtepi32_epi8: truncate 8 int32 to 8 int8 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi32_epi8(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = (char)__pa[__i];
    return __r;
}

/* _mm512_cvtepi64_epi16: truncate 4 int64 to 4 int16 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi64_epi16(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __pr[__i] = (short)__pa[__i];
    return __r;
}

/* _mm512_cvtepi64_epi32: truncate 4 int64 to 4 int32 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi64_epi32(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 4; __i++)
        __pr[__i] = (int)__pa[__i];
    return __r;
}

/* _mm512_cvtepi64_epi8: truncate 2 int64 to 2 int8 */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtepi64_epi8(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 2; __i++)
        __pr[__i] = (char)__pa[__i];
    return __r;
}

/* Saturating conversions */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi16_epi8(__m512i __a)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        int __v = __pa[__i];
        if (__v < -128) __v = -128;
        if (__v > 127) __v = 127;
        __pr[__i] = (char)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi32_epi16(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        long long __v = __pa[__i];
        if (__v < -32768) __v = -32768;
        if (__v > 32767) __v = 32767;
        __pr[__i] = (short)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi32_epi8(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = __pa[__i];
        if (__v < -128) __v = -128;
        if (__v > 127) __v = 127;
        __pr[__i] = (char)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi16(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = __pa[__i];
        if (__v < -32768) __v = -32768;
        if (__v > 32767) __v = 32767;
        __pr[__i] = (short)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi32(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        long long __v = __pa[__i];
        if (__v < -2147483648LL) __v = -2147483648LL;
        if (__v > 2147483647LL) __v = 2147483647LL;
        __pr[__i] = (int)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtsepi64_epi8(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        long long __v = __pa[__i];
        if (__v < -128) __v = -128;
        if (__v > 127) __v = 127;
        __pr[__i] = (char)__v;
    }
    return __r;
}

/* Unsigned saturating conversions */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi16_epi8(__m512i __a)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 32; __i++) {
        int __v = __pa[__i];
        if (__v < 0) __v = 0;
        if (__v > 255) __v = 255;
        __pr[__i] = (char)(unsigned char)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi32_epi16(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 16; __i++) {
        long long __v = __pa[__i];
        if (__v < 0) __v = 0;
        if (__v > 65535) __v = 65535;
        __pr[__i] = (short)(unsigned short)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi32_epi8(__m512i __a)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 8; __i++) {
        long long __v = __pa[__i];
        if (__v < 0) __v = 0;
        if (__v > 255) __v = 255;
        __pr[__i] = (char)(unsigned char)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi16(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = __pa[__i];
        if (__v > 65535) __v = 65535;
        __pr[__i] = (short)(unsigned short)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi32(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 4; __i++) {
        unsigned long long __v = __pa[__i];
        if (__v > 4294967295ULL) __v = 4294967295ULL;
        __pr[__i] = (int)(unsigned int)__v;
    }
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_cvtusepi64_epi8(__m512i __a)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    char *__pr = (char *)&__r;
    for (int __i = 0; __i < 2; __i++) {
        unsigned long long __v = __pa[__i];
        if (__v > 255) __v = 255;
        __pr[__i] = (char)(unsigned char)__v;
    }
    return __r;
}

/* === SLL/SLLV/SRL/SRLV/SRA/SRAV (variable shifts) === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi16(__m512i __a, __m128i __count)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    short *__pc = (short *)&__count;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        __pr[__i] = (short)((unsigned short)__pa[__i] << __pc[__i]);
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi32(__m512i __a, __m128i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = __pa[__i] << __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sll_epi64(__m512i __a, __m128i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pc = (int *)&__count;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] << __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi16(__m512i __a, __m512i __count)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    short *__pc = (short *)&__count;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        __pr[__i] = (short)((unsigned short)__pa[__i] << __pc[__i]);
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi32(__m512i __a, __m512i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = __pa[__i] << __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sllv_epi64(__m512i __a, __m512i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pc = (long long *)&__count;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] << __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi16(__m512i __a, __m128i __count)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    short *__pc = (short *)&__count;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        __pr[__i] = __pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi32(__m512i __a, __m128i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = __pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_sra_epi64(__m512i __a, __m128i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pc = (int *)&__count;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srav_epi32(__m512i __a, __m512i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = __pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srav_epi64(__m512i __a, __m512i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pc = (long long *)&__count;
    long long *__pr = (long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = __pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi16(__m512i __a, __m128i __count)
{
    __m512i __r;
    short *__pa = (short *)&__a;
    short *__pc = (short *)&__count;
    short *__pr = (short *)&__r;
    for (int __i = 0; __i < 32; __i++)
        __pr[__i] = (short)((unsigned short)__pa[__i] >> __pc[__i]);
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi32(__m512i __a, __m128i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = (unsigned)__pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srl_epi64(__m512i __a, __m128i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    int *__pc = (int *)&__count;
    unsigned long long *__pr = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = (unsigned long long)__pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srlv_epi32(__m512i __a, __m512i __count)
{
    __m512i __r;
    int *__pa = (int *)&__a;
    int *__pc = (int *)&__count;
    int *__pr = (int *)&__r;
    for (int __i = 0; __i < 16; __i++)
        __pr[__i] = (unsigned)__pa[__i] >> __pc[__i];
    return __r;
}

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_srlv_epi64(__m512i __a, __m512i __count)
{
    __m512i __r;
    long long *__pa = (long long *)&__a;
    long long *__pc = (long long *)&__count;
    unsigned long long *__pr = (unsigned long long *)&__r;
    for (int __i = 0; __i < 8; __i++)
        __pr[__i] = (unsigned long long)__pa[__i] >> __pc[__i];
    return __r;
}

/* === Stream load === */

static __inline__ __m512i __attribute__((__always_inline__))
_mm512_stream_load_si512(void const *__p)
{
    return *(__m512i *)(__lccc_simd512_i_vmovdqu64_load(0, __p));
}

/* === Unpack FP PD/PS (already added above, but need hi/lo variants) === */
/* Already defined: _mm512_unpackhi_pd, _mm512_unpacklo_pd, _mm512_unpackhi_ps, _mm512_unpacklo_ps */

/* === Additional mask variants for arithmetic === */

/* _mm512_mask_add_epi32: merge add with mask */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_mask_add_epi32(__m512i __src, __mmask16 __k, __m512i __a, __m512i __b)
{
    __m512i __r = __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpaddd512(0, __a, __b));
    __m512i __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
    return (__m512i)((__m512)(__r & __m) | (__m512)(__src & ~__m));
}

/* _mm512_maskz_add_epi32: zeroing add with mask */
static __inline__ __m512i __attribute__((__always_inline__))
_mm512_maskz_add_epi32(__mmask16 __k, __m512i __a, __m512i __b)
{
    __m512i __r = __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_vpaddd512(0, __a, __b));
    __m512i __m = (__m512i){
        (__k & 0x0001) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0002) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0004) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0008) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0010) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0020) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0040) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0080) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0100) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0200) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0400) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x0800) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x1000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x2000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x4000) ? ~(__m512i)0 : (__m512i)0,
        (__k & 0x8000) ? ~(__m512i)0 : (__m512i)0,
    };
    return __r & __m;
}

/* === END OF ADDITIONS ===
 */

#endif /* _AVX512FINTRIN_H_INCLUDED */