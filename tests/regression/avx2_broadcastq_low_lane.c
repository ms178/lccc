/* LLVM 244943 exposed a missing public AVX2 broadcast interface. The upper
 * input qword must be ignored, all four output lanes must be defined, and
 * a side-effecting argument must be evaluated once. No FP conversion is
 * allowed even for a lane encoding a signaling NaN. */
#include <immintrin.h>
#include <stdint.h>
#include <string.h>

static unsigned calls;

__attribute__((noinline)) static __m128i source(uint64_t lo, uint64_t hi)
{
    uint64_t words[2] = {lo, hi};
    __m128i value;
    memcpy(&value, words, sizeof value);
    ++calls;
    return value;
}

__attribute__((noinline)) static __m256i broadcast(__m128i value)
{
    return _mm256_broadcastq_epi64(value);
}

int main(void)
{
    const uint64_t edges[] = {
        0, 1, UINT64_MAX, UINT64_C(0x8000000000000000),
        UINT64_C(0x0123456789abcdef), UINT64_C(0x7ff0000000000001)
    };
    uint64_t state = UINT64_C(0x5a9f35279a12c409);
    const unsigned old = _mm_getcsr();
    for (unsigned i = 0; i < 4096; ++i) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        uint64_t lo = i < sizeof edges / sizeof edges[0] ? edges[i] : state;
        uint64_t words[4];
        _mm_setcsr(old & ~63u);
        __m256i result = broadcast(source(lo, ~lo));
        unsigned flags = _mm_getcsr() & 63u;
        memcpy(words, &result, sizeof words);
        _mm_setcsr(old);
        for (unsigned lane = 0; lane < 4; ++lane) {
            if (words[lane] != lo) {
                return 1;
            }
        }
        if (flags || calls != i + 1) {
            return 2;
        }
    }
    return 0;
}
