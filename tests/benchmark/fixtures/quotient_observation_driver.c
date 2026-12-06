/* One fixed GCC-built driver links separately compiled kernels, without LTO.
 * Correctness is checked element-by-element outside the timing window; every
 * measurement also checks its checksum. Generated-input mode includes the
 * branchy pattern selection/PRNG in the timed loop, unlike array-input mode.
 */
#define _GNU_SOURCE
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#define N 4096
#if BATCH_MODE
typedef void (*kernel_fn)(const uint64_t *, const uint64_t *, uint64_t *, size_t);
#define DECLARE(name) extern void kernel_##name(const uint64_t *, const uint64_t *, uint64_t *, size_t)
#else
typedef uint64_t (*kernel_fn)(uint64_t, uint64_t);
#define DECLARE(name) extern uint64_t kernel_##name(uint64_t, uint64_t)
#endif
DECLARE(baseline);
DECLARE(candidate);
DECLARE(control);
DECLARE(gcc);
DECLARE(clang);
#if WITH_ICX
DECLARE(icx);
#endif
static kernel_fn const kernels[] = {
    kernel_baseline, kernel_candidate, kernel_control, kernel_gcc, kernel_clang
#if WITH_ICX
    , kernel_icx
#endif
};
static const char *const names[] = {"baseline", "candidate", "control", "gcc", "clang"
#if WITH_ICX
    , "icx"
#endif
};
#define KERNEL_COUNT (sizeof kernels / sizeof kernels[0])
static uint64_t x[N], y[N], out[N];
static volatile uint64_t sink;
static unsigned input_pattern;
static uint64_t expected_sum;

static uint64_t random_word(uint64_t *state) {
    uint64_t z = (*state += UINT64_C(0x9e3779b97f4a7c15));
    z = (z ^ (z >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)) * UINT64_C(0x94d049bb133111eb);
    return z ^ (z >> 31);
}

static uint64_t reference(uint64_t a, uint64_t b) {
#if BENCH_CASE == 0
    return a / ((uint64_t)(uint32_t)b | 1) > 1;
#elif BENCH_CASE == 1
    return a / (b | 1) >= 2;
#elif BENCH_CASE == 2
    (void)a;
    uint32_t p = 2u << ((unsigned)b & 31);
    return p | (0u - p);
#elif BENCH_CASE == 4
    return a / (((uint64_t)(uint32_t)b & ~UINT64_C(1)) | 2) > 1;
#elif BENCH_CASE == 5
    return a / ((b & ~UINT64_C(1)) | 2) >= 2;
#else
    return (a + b) ^ UINT64_C(0xa071cd381b293e46);
#endif
}

static uint64_t nanoseconds(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &ts)) abort();
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

#if GENERATED_INPUTS
static uint64_t generated_word(unsigned pattern, unsigned i, uint64_t *state) {
    if (pattern == 0) return 0;
    if (pattern == 1) return i;
    if (pattern == 2) return (i & 1) ? UINT64_MAX : UINT64_C(0x80000000);
    return random_word(state);
}
#endif

static void initialize(unsigned pattern) {
    input_pattern = pattern;
    uint64_t state = 0x238952;
    static const uint64_t edge[] = {0, 1, 2, 3, 7, 15, 31, 32, 63, 64,
        UINT32_MAX, UINT64_MAX / 2, UINT64_MAX / 2 + 1, UINT64_MAX - 1, UINT64_MAX};
    for (unsigned i = 0; i < N; ++i) {
        if (pattern == 0) x[i] = y[i] = 0;
        else if (pattern == 1) { x[i] = i; y[i] = i * 17u; }
        else if (pattern == 2) { x[i] = edge[i % 15]; y[i] = edge[(i / 15) % 15]; }
        else { x[i] = random_word(&state); y[i] = random_word(&state); }
    }
}

static void verify(kernel_fn f) {
#if GENERATED_INPUTS
    uint64_t state = 0x238952;
    for (unsigned i = 0; i < N; ++i) {
        x[i] = generated_word(input_pattern, i, &state);
        y[i] = generated_word(input_pattern, i * 17u, &state);
    }
#endif
#if BATCH_MODE
    f(x, y, out, N);
#else
    for (unsigned i = 0; i < N; ++i) out[i] = f(x[i], y[i]);
#endif
    for (unsigned i = 0; i < N; ++i) {
        uint64_t want = reference(x[i], y[i]);
        if (out[i] != want) {
            fprintf(stderr, "mismatch %u: got=%" PRIu64 " expected=%" PRIu64 "\n", i, out[i], want);
            exit(2);
        }
    }
}

static uint64_t measure(kernel_fn f, unsigned repetitions) {
    uint64_t sum = 0, start = nanoseconds();
#if GENERATED_INPUTS
    uint64_t state = 0x238952;
#endif
    for (unsigned r = 0; r < repetitions; ++r) {
#if BATCH_MODE
        f(x, y, out, N);
        sum += out[r & (N - 1)];
#else
        for (unsigned i = 0; i < N; ++i) {
#if GENERATED_INPUTS
            uint64_t a = generated_word(input_pattern, i, &state);
            uint64_t b = generated_word(input_pattern, i * 17u, &state);
            sum += f(a, b);
#else
            sum += f(x[i], y[i]);
#endif
        }
#endif
    }
    uint64_t elapsed = nanoseconds() - start;
    sink = sum;
    if (sum != expected_sum) {
        fprintf(stderr, "timed checksum mismatch: got=%" PRIu64 " expected=%" PRIu64 "\n", sum, expected_sum);
        exit(5);
    }
    return elapsed;
}

int main(int argc, char **argv) {
    if (argc != 4) return 3;
    unsigned pairs = (unsigned)strtoul(argv[1], 0, 10);
    unsigned repetitions = (unsigned)strtoul(argv[2], 0, 10);
    unsigned pattern = (unsigned)strtoul(argv[3], 0, 10);
    if (!pairs || !repetitions || pattern > 3) return 4;
    initialize(pattern);
#if GENERATED_INPUTS
    uint64_t state = 0x238952;
#endif
    for (unsigned r = 0; r < repetitions; ++r) {
#if BATCH_MODE
        expected_sum += reference(x[r & (N - 1)], y[r & (N - 1)]);
#else
        for (unsigned i = 0; i < N; ++i) {
#if GENERATED_INPUTS
            uint64_t a = generated_word(input_pattern, i, &state);
            uint64_t b = generated_word(input_pattern, i * 17u, &state);
            expected_sum += reference(a, b);
#else
            expected_sum += reference(x[i], y[i]);
#endif
        }
#endif
    }
    for (unsigned k = 0; k < KERNEL_COUNT; ++k) {
        verify(kernels[k]);
        (void)measure(kernels[k], repetitions);
    }
    for (unsigned r = 0; r < pairs; ++r) {
        /* Rotate and reverse the measurement order, not the data. */
        for (unsigned k = 0; k < KERNEL_COUNT; ++k) {
            unsigned j = (r + ((r & 1) ? KERNEL_COUNT - 1 - k : k)) % KERNEL_COUNT;
            uint64_t ns = measure(kernels[j], repetitions);
            printf("%u\t%s\t%" PRIu64 "\n", r, names[j], ns);
        }
    }
    return 0;
}
