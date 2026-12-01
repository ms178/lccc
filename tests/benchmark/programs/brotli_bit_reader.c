/* SPDX-License-Identifier: MIT */
/*
 * Brotli 1.1.0 dec/bit_reader.h: hot 64-bit bit-reader refill & extraction loop.
 * Extracted from ms178/archpkgbuilds/packages/brotli for LCCC benchmarking.
 * Exercises unaligned 64-bit loads, variable shifts, branchy refill, and
 * carry/bitmask arithmetic.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#ifndef PASSES
#define PASSES 4096U
#endif
#if PASSES < 1
#error PASSES must be positive
#endif

#define BUF_SIZE 4096U

typedef struct {
    uint64_t val_;
    uint32_t bit_pos_;
    const uint8_t *next_in;
    const uint8_t *end_in;
} BrotliBitReader;

static uint8_t input_buf[BUF_SIZE + 16U];

__attribute__((noinline))
uint64_t brotli_bit_reader_bench(const uint8_t *buf, size_t len, uint32_t iters)
{
    uint64_t acc = 0;
    for (uint32_t it = 0; it < iters; ++it) {
        BrotliBitReader br;
        br.next_in = buf + 8;
        br.end_in = buf + len;
        memcpy(&br.val_, buf, sizeof(br.val_));
        br.bit_pos_ = 0;

        uint32_t step = 0;
        while (br.next_in + 8 <= br.end_in) {
            uint32_t nbits = 3U + (step & 15U); /* 3..18 bits */
            if (br.bit_pos_ + nbits > 64U) {
                uint32_t bytes_read = br.bit_pos_ >> 3;
                br.next_in += bytes_read;
                br.bit_pos_ &= 7U;
                if (br.next_in + 8 > br.end_in) {
                    break;
                }
                memcpy(&br.val_, br.next_in, sizeof(br.val_));
            }
            uint64_t bits = (br.val_ >> br.bit_pos_) & ((1ULL << nbits) - 1ULL);
            br.bit_pos_ += nbits;
            acc = (acc * 6364136223846793005ULL + 1442695040888963407ULL) ^ bits;
            step++;
        }
    }
    return acc;
}

int main(void)
{
    uint64_t s = 0x9e3779b97f4a7c15ULL;
    for (size_t i = 0; i < sizeof(input_buf); ++i) {
        s ^= s >> 12;
        s ^= s << 25;
        s ^= s >> 27;
        input_buf[i] = (uint8_t)((s * 0x2545F4914F6CDD1DULL) >> 56);
    }
    uint64_t checksum = brotli_bit_reader_bench(input_buf, BUF_SIZE, PASSES);
    printf("brotli_bit_reader checksum=%llu\n", (unsigned long long)checksum);
    return 0;
}
