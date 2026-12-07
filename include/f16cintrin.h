/* CCC compiler bundled f16cintrin.h - F16C half-precision conversions */
#ifndef _F16CINTRIN_H_INCLUDED
#define _F16CINTRIN_H_INCLUDED

#include <avxintrin.h>

/* Every F16C intrinsic is defined in <lcccsimd.h> (pulled in by
 * <xmmintrin.h>), next to the native helpers that carry it:
 *
 *   _mm_cvtph_ps     : vcvtph2ps  xmm -> xmm  (four halves to four floats)
 *   _mm256_cvtph_ps  : vcvtph2ps  xmm -> ymm  (eight halves to eight floats)
 *   _mm_cvtps_ph     : vcvtps2ph  xmm -> xmm  (imm8 rounding control)
 *   _mm256_cvtps_ph  : vcvtps2ph  ymm -> xmm  (imm8 rounding control)
 *
 * The rounding control of the two _cvtps_ph forms is a builtin immediate
 * and must be an integer constant expression in [0, 255].
 */

#endif /* _F16CINTRIN_H_INCLUDED */
