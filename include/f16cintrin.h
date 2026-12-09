/* CCC compiler bundled f16cintrin.h - F16C half-precision conversions */
#ifndef _F16CINTRIN_H_INCLUDED
#define _F16CINTRIN_H_INCLUDED
#include <avxintrin.h>
/* Every packed F16C intrinsic is defined in <lcccsimd.h> (pulled in by
 * <xmmintrin.h>), next to the native helpers that carry it:
 *
 *   _mm_cvtph_ps     : vcvtph2ps  xmm -> xmm  (four halves to four floats)
 *   _mm256_cvtph_ps  : vcvtph2ps  xmm -> ymm  (eight halves to eight floats)
 *   _mm_cvtps_ph     : vcvtps2ph  xmm -> xmm  (imm8 rounding control)
 *   _mm256_cvtps_ph  : vcvtps2ph  ymm -> xmm  (imm8 rounding control)
 *
 * The rounding control of the two _cvtps_ph forms is a builtin immediate
 * and must be an integer constant expression in [0, 255].
 *
 * The scalar converts below are defined here, not in lcccsimd.h: they call
 * _mm_cvtss_f32, _mm_cvtsi32_si128 and _mm_extract_epi16, which are declared
 * after lcccsimd.h is included. GCC 16.2 defines the same two names in its own
 * f16cintrin.h, so a program written against GCC compiles unchanged.
 */

/* _cvtsh_ss: the low 16 bits widened to one float by VCVTPH2PS. The widening
 * is exact for every input except NaN, which is quieted with its sign kept and
 * raises Invalid when unmasked (Intel SDM, VCVTPH2PS, Table 14-9). A denormal
 * half yields the correct normal float; MXCSR.DAZ does not apply.
 *
 * Without -mf16c the body is the vector form, whose _mm_cvtph_ps builtin
 * diagnoses the missing extension at the use site, as GCC 16.2 does. A
 * header-level _Static_assert would fire for every intrinsic user instead.
 *
 * With -mf16c the 16-bit pattern is bit-cast to `_Float16` and widened. The
 * bit cast is a value operation, so no stack slot is involved: a literal folds
 * to a constant at -O1 and above, and a runtime input lowers to the scalar
 * F16ToF32 intrinsic whose result stays in an XMM register. (A memcpy or union
 * bit cast goes through memory, which -O1 does not promote; that form folded
 * at -O2 only.) */
#ifdef __F16C__
static __inline__ __attribute__((__always_inline__, __artificial__)) float
_cvtsh_ss(unsigned short __S)
{
    return (float)__builtin_bit_cast(_Float16, __S);
}
#else
static __inline__ __attribute__((__always_inline__, __artificial__)) float
_cvtsh_ss(unsigned short __S)
{
    return _mm_cvtss_f32(_mm_cvtph_ps(_mm_cvtsi32_si128((int)__S)));
}
#endif

/* _cvtss_sh: one float rounded to binary16 by VCVTPS2PH. The immediate selects
 * the rounding: imm8[2] = 0 uses imm8[1:0] (00 nearest-even, 01 down, 10 up,
 * 11 toward zero); imm8[2] = 1 uses MXCSR.RC. The processor ignores imm8[7:3].
 * It is a macro, like _mm_cvtps_ph, so the builtin sees a literal immediate.
 * The result is lane 0 of the 128-bit form, zero-extended by PEXTRW. */
#define _cvtss_sh(__F, __I) \
    ((unsigned short)_mm_extract_epi16(_mm_cvtps_ph(_mm_set_ss(__F), (__I)), 0))

#endif /* _F16CINTRIN_H_INCLUDED */
