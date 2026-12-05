/* A local SSE2 grant is valid even under a no-SSE TU. Keep the inputs and
 * result scalar so this exercises instruction permission, not a vector ABI. */
#include <emmintrin.h>

__attribute__((noinline, target("sse2")))
int explicit_sse2(const void *a, const void *b) {
    __m128i left = _mm_loadu_si128((const __m128i *)a);
    __m128i right = _mm_loadu_si128((const __m128i *)b);
    return _mm_movemask_epi8(_mm_cmpeq_epi8(left, right)) == 65535;
}

int main(void) {
    unsigned char left[32], right[32];
    for (unsigned i = 0; i < 32; ++i)
        left[i] = right[i] = (unsigned char)(i * 37 + 128);
    for (unsigned offset = 0; offset < 16; ++offset) {
        if (!explicit_sse2(left + offset, right + offset))
            return 1;
        for (unsigned byte = 0; byte < 16; ++byte) {
            right[offset + byte] ^= 128;
            if (explicit_sse2(left + offset, right + offset))
                return 2;
            right[offset + byte] ^= 128;
        }
    }
    return 0;
}
