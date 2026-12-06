/* Variant zero is the identical library expression for every compiler.
 * Variants one/two retain the pre-change alternatives for paired costing.
 * memcpy into integer locals avoids alias/alignment UB in those prototypes. */
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#ifndef CASE
#define CASE 0
#endif
#ifndef VARIANT
#define VARIANT 0
#endif
#if VARIANT == 3 && (CASE == 2 || CASE == 7 || CASE == 8)
#include <emmintrin.h>
#elif (VARIANT == 4 || VARIANT == 5) && (CASE == 2 || CASE == 7 || CASE == 9)
#include <immintrin.h>
#endif

__attribute__((noinline)) uint64_t query(const unsigned char *a, const unsigned char *b,
                                        size_t n, int c) {
    (void)a; (void)b; (void)n; (void)c;
#if CASE == 0
#if VARIANT == 0
    return memchr(a, c, 1024) == a;
#elif VARIANT == 1
    /* Address zero can be mapped (e.g. QEMU/kernel code). Only a proven
     * nonzero source makes a later match indistinguishable from no match. */
    if (!a) return memchr(a, c, 1024) == a;
    return *a == (unsigned char)c;
#else
    /* Competing early-match shape: more fallback calls on ordinary input. */
    if (*a == (unsigned char)c) return 1;
    return memchr(a, c, 1024) == a;
#endif
#elif CASE == 1
#if VARIANT == 0
    int result = memcmp(a, b, 8);
    return (uint64_t)(int64_t)((result > 0) - (result < 0));
#elif VARIANT == 1
    uint64_t left, right;
    __builtin_memcpy(&left, a, 8);
    __builtin_memcpy(&right, b, 8);
    left = __builtin_bswap64(left);
    right = __builtin_bswap64(right);
    return (uint64_t)(int64_t)((left > right) - (left < right));
#else
    for (unsigned i=0; i<8; ++i) {
        if (a[i] != b[i]) return (uint64_t)(int64_t)((a[i] > b[i]) - (a[i] < b[i]));
    }
    return 0;
#endif
#elif CASE == 2 || CASE == 7 || CASE == 8 || (CASE == 9 && VARIANT >= 4)
#if CASE == 2
#define COUNT 32
#elif CASE == 7
#define COUNT 64
#elif CASE == 9
#define COUNT 128
#else
#define COUNT 31
#endif
#if VARIANT == 5
    __m256i diff = _mm256_xor_si256(_mm256_loadu_si256((const __m256i *)a),
                                   _mm256_loadu_si256((const __m256i *)b));
#if COUNT >= 64
    __m256i high = _mm256_xor_si256(_mm256_loadu_si256((const __m256i *)(a+32)),
                                   _mm256_loadu_si256((const __m256i *)(b+32)));
    diff = _mm256_or_si256(diff, high);
#endif
#if COUNT == 128
    __m256i tail0 = _mm256_xor_si256(_mm256_loadu_si256((const __m256i *)(a+64)),
                                    _mm256_loadu_si256((const __m256i *)(b+64)));
    __m256i tail1 = _mm256_xor_si256(_mm256_loadu_si256((const __m256i *)(a+96)),
                                    _mm256_loadu_si256((const __m256i *)(b+96)));
    diff = _mm256_or_si256(diff, _mm256_or_si256(tail0, tail1));
#endif
    return _mm256_testz_si256(diff, diff);
#elif VARIANT == 4
    __m256i equal = _mm256_cmpeq_epi8(_mm256_loadu_si256((const __m256i *)a),
                                     _mm256_loadu_si256((const __m256i *)b));
#if COUNT >= 64
    __m256i high = _mm256_cmpeq_epi8(_mm256_loadu_si256((const __m256i *)(a+32)),
                                    _mm256_loadu_si256((const __m256i *)(b+32)));
    equal = _mm256_and_si256(equal, high);
#endif
#if COUNT == 128
    __m256i tail0 = _mm256_cmpeq_epi8(_mm256_loadu_si256((const __m256i *)(a+64)),
                                     _mm256_loadu_si256((const __m256i *)(b+64)));
    __m256i tail1 = _mm256_cmpeq_epi8(_mm256_loadu_si256((const __m256i *)(a+96)),
                                     _mm256_loadu_si256((const __m256i *)(b+96)));
    equal = _mm256_and_si256(equal, _mm256_and_si256(tail0, tail1));
#endif
    return _mm256_movemask_epi8(equal) == -1;
#elif VARIANT == 3
    __m128i lo = _mm_cmpeq_epi8(_mm_loadu_si128((const __m128i *)a),
                               _mm_loadu_si128((const __m128i *)b));
    __m128i hi = _mm_cmpeq_epi8(_mm_loadu_si128((const __m128i *)(a+COUNT-16)),
                               _mm_loadu_si128((const __m128i *)(b+COUNT-16)));
#if COUNT == 64
    __m128i mid0 = _mm_cmpeq_epi8(_mm_loadu_si128((const __m128i *)(a+16)),
                                 _mm_loadu_si128((const __m128i *)(b+16)));
    __m128i mid1 = _mm_cmpeq_epi8(_mm_loadu_si128((const __m128i *)(a+32)),
                                 _mm_loadu_si128((const __m128i *)(b+32)));
    lo = _mm_and_si128(lo, mid0);
    hi = _mm_and_si128(hi, mid1);
#endif
    return _mm_movemask_epi8(_mm_and_si128(lo, hi)) == 65535;
#elif VARIANT == 0
    return memcmp(a, b, COUNT) == 0;
#else
#define DIFF(name, offset) uint64_t name, name##_r; \
    __builtin_memcpy(&name, a+(offset), 8); \
    __builtin_memcpy(&name##_r, b+(offset), 8); name ^= name##_r
    DIFF(x0,0); DIFF(x1,8); DIFF(x2,16);
    DIFF(x3,COUNT == 31 ? 23 : 24);
#if COUNT == 64
    DIFF(x4,32); DIFF(x5,40); DIFF(x6,48); DIFF(x7,56);
#if VARIANT == 1
    return (((x0|x1) | (x2|x3)) | ((x4|x5) | (x6|x7))) == 0;
#else
    return ((((((x0|x1)|x2)|x3)|x4)|x5)|x6|x7) == 0;
#endif
#else
#if VARIANT == 1
    return ((x0|x1) | (x2|x3)) == 0;
#else
    return (((x0|x1)|x2)|x3) == 0;
#endif
#endif
#endif
#elif CASE == 3
#if VARIANT == 0
    return memcmp(a, b, 15) == 0;
#elif VARIANT == 1
    uint64_t l0, r0, l1, r1;
    __builtin_memcpy(&l0, a, 8); __builtin_memcpy(&r0, b, 8);
    __builtin_memcpy(&l1, a+7, 8); __builtin_memcpy(&r1, b+7, 8);
    return ((l0^r0) | (l1^r1)) == 0;
#else
    uint64_t l0, r0; uint32_t l1, r1; uint16_t l2, r2;
    __builtin_memcpy(&l0, a, 8); __builtin_memcpy(&r0, b, 8);
    __builtin_memcpy(&l1, a+8, 4); __builtin_memcpy(&r1, b+8, 4);
    __builtin_memcpy(&l2, a+12, 2); __builtin_memcpy(&r2, b+12, 2);
    return ((l0^r0) | (l1^r1) | (l2^r2) | (a[14]^b[14])) == 0;
#endif
#elif CASE == 10
#if VARIANT == 0
    const char *text = "abac\200";
    return memchr(text, c, 5) == text;
#else
    return (unsigned char)c == 'a';
#endif
#elif CASE == 9
    /* Retained-call control beyond both measured expansion budgets. */
    return memcmp(a, b, 128) == 0;
#elif CASE == 4
#if VARIANT == 0
    return strnlen("abcdefghijklmnopq", n);
#else
    return n < 17 ? n : 17;
#endif
#elif CASE == 5
    const char *text = "ab\0cdefg\200";
#if VARIANT == 0
    const char *found = memchr(text, 'e', n);
#else
    const char *found = n > 5 ? text+5 : (const char *)0;
#endif
    return found ? (uint64_t)(found-text)+1 : 0;
#elif CASE == 6
    const char *text = "abac\200";
    (void)text;
#if VARIANT == 0
    const char *found = memchr(text, c, 5);
#elif VARIANT == 1
    unsigned char needle = (unsigned char)c;
    const char *found = needle == 'a' ? text : needle == 'b' ? text+1 :
        needle == 'c' ? text+3 : needle == 128 ? text+4 : (const char *)0;
#elif VARIANT == 3
    /* Little-endian raw storage, including the high-bit fifth byte. The
     * subtraction may mark bytes AFTER the first zero, never before it.
     * Restrict the mask to the five searched bytes, and guard ctz(0). */
    uint64_t spread = (uint64_t)(unsigned char)c * UINT64_C(0x0101010101010101);
    uint64_t x = UINT64_C(0x8063616261) ^ spread;
    uint64_t mask = (x - UINT64_C(0x0101010101010101)) & ~x & UINT64_C(0x8080808080);
    return mask ? (uint64_t)(__builtin_ctzll(mask) / 8) + 1 : 0;
#else
    unsigned char needle = (unsigned char)c;
    if (needle == 'a') return 1;
    if (needle == 'b') return 2;
    if (needle == 'c') return 4;
    if (needle == 128) return 5;
    return 0;
#endif
#if VARIANT != 2 && VARIANT != 3
    return found ? (uint64_t)(found-text)+1 : 0;
#endif
#else
#error unknown case
#endif
}
