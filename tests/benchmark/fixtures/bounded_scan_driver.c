/* Neutral, separately compiled driver for the bounded compare256 kernel.
 * Setup and exact-result checks are outside the timer. No LTO, indirect calls,
 * source-level manual unrolling or compiler-specific input distributions. */
#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

extern uint32_t zlib_compare256_64(const unsigned char *, const unsigned char *);
static unsigned char left[64][264], right[64][264];

int main(int argc, char **argv)
{
    struct timespec begin, end;
    unsigned int c, i, mode, mismatch;
    unsigned long long pass, passes, checksum = 0, expected = 0, elapsed;
    if (argc != 3) return 10;
    mode = (unsigned int)strtoul(argv[1], 0, 10);
    passes = strtoull(argv[2], 0, 10);
    if (mode > 3 || passes < 1 || passes > 10000000) return 11;
    for (c = 0; c < 64; ++c) {
        unsigned int la = c % 8, ra = c / 8;
        mismatch = mode == 0 ? c % 8 : mode == 1 ? 248 + c % 8
                   : mode == 2 ? 256 : c == 63 ? 256 : (c * 73) % 256;
        for (i = 0; i < 264; ++i) left[c][i] = (unsigned char)(i * 17 + c * 31 + (i >> 3));
        memcpy(right[c] + ra, left[c] + la, 256);
        if (mismatch < 256) right[c][ra + mismatch] ^= 0x40;
        if (zlib_compare256_64(left[c] + la, right[c] + ra) != mismatch) return 12;
        expected += mismatch + c;
    }
    expected *= passes;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &begin)) return 13;
    for (pass = 0; pass < passes; ++pass) {
        for (c = 0; c < 64; ++c) {
            unsigned int n = (unsigned int)(c + pass) & 63;
            checksum += zlib_compare256_64(left[n] + n % 8, right[n] + n / 8) + n;
        }
    }
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &end)) return 14;
    if (checksum != expected) return 15;
    elapsed = (unsigned long long)(end.tv_sec - begin.tv_sec) * 1000000000ULL
              + (unsigned long long)end.tv_nsec - (unsigned long long)begin.tv_nsec;
    printf("%llu %llu %llu\n", elapsed, passes * 64, checksum);
    return 0;
}
