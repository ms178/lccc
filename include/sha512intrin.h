/* CCC compiler bundled sha512intrin.h - SHA-512 intrinsics (VEX.256)
 *
 * SHA-512 instructions are not available as builtins in this toolchain.
 * The wrappers below are declared for API compatibility and return
 * zero-initialized vectors.  They carry no target attribute so they
 * compile under any x86 target.
 *
 * Operand order follows Intel's definitions:
 *   _mm256_sha512msg1_epi64(a, b)       SHA-512 message schedule, part 1
 *   _mm256_sha512msg2_epi64(a, b)       SHA-512 message schedule, part 2
 *   _mm256_sha512rnds2_epi64(a, b, k)   SHA-512 two rounds
 */
#ifndef _SHA512INTRIN_H_INCLUDED
#define _SHA512INTRIN_H_INCLUDED

#include <avxintrin.h>

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_sha512msg1_epi64(__m256i __A, __m128i __B)
{
    (void)__A; (void)__B;
    return (__m256i){ 0, 0, 0, 0 };
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_sha512msg2_epi64(__m256i __A, __m256i __B)
{
    (void)__A; (void)__B;
    return (__m256i){ 0, 0, 0, 0 };
}

static __inline__ __m256i __attribute__((__always_inline__))
_mm256_sha512rnds2_epi64(__m256i __A, __m256i __B, __m128i __C)
{
    (void)__A; (void)__B; (void)__C;
    return (__m256i){ 0, 0, 0, 0 };
}

#endif /* _SHA512INTRIN_H_INCLUDED */
