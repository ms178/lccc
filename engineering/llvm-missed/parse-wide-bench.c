#include <inttypes.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

struct Input {
    uint16_t ch;
    int prefix;
};

static struct Input inputs[1024];

__attribute__((noinline)) int parse_wide(uint16_t ch, int prefix) {
    uint16_t d = (uint16_t)(ch - 48);
    int w = (int)ch;
    int v = w - 48;
    int ok = d < 10;
    int r = ok ? v : -1;
    return r > -1 ? prefix + r : -1;
}

static void fill_inputs(unsigned mode) {
    uint32_t s = UINT32_C(0x12345678);
    for (unsigned i = 0; i < 1024; ++i) {
        if (mode == 0) {
            inputs[i].ch = (uint16_t)(40 + (i & 31));
            inputs[i].prefix = (int)(i * 97u);
        } else if (mode == 1) {
            s = s * UINT32_C(1664525) + UINT32_C(1013904223);
            inputs[i].ch = (uint16_t)(s >> 16);
            inputs[i].prefix = (int)(s % 2001) - 1000;
        } else {
            inputs[i].ch = (uint16_t)(44 + (i & 15));
            inputs[i].prefix = (i & 1) ? INT_MAX : INT_MIN;
        }
    }
}

static uint64_t bench(uint64_t count) {
    uint64_t s0 = 0, s1 = 0, s2 = 0, s3 = 0;
    for (uint64_t i = 0; i < count; i += 4) {
        const struct Input a = inputs[(i + 0) & 1023];
        const struct Input b = inputs[(i + 1) & 1023];
        const struct Input c = inputs[(i + 2) & 1023];
        const struct Input d = inputs[(i + 3) & 1023];
        s0 += (uint32_t)parse_wide(a.ch, a.prefix);
        s1 += (uint32_t)parse_wide(b.ch, b.prefix);
        s2 += (uint32_t)parse_wide(c.ch, c.prefix);
        s3 += (uint32_t)parse_wide(d.ch, d.prefix);
    }
    return s0 + s1 + s2 + s3;
}

static uint64_t ns(struct timespec t) {
    return (uint64_t)t.tv_sec * UINT64_C(1000000000) + (uint64_t)t.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    const uint64_t count = strtoull(argv[1], NULL, 10);
    const unsigned mode = (unsigned)strtoul(argv[2], NULL, 10);
    if (count == 0 || (count & 3) || mode > 2) return 2;
    fill_inputs(mode);
    struct timespec t0, t1;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &t0)) return 3;
    const uint64_t checksum = bench(count);
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &t1)) return 3;
    printf("%" PRIu64 " %016" PRIx64 "\n", ns(t1) - ns(t0), checksum);
    return 0;
}
