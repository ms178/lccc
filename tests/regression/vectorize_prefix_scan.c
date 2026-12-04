/* Every stored prefix is observable. Arithmetic is modulo 2^32, not an
 * unordered reduction. Define PREFIX_SCAN_KERNELS_ONLY for separate-TU timing.
 * Widening overlap cases use the supported GNU -fno-strict-aliasing contract. */
#include <stdint.h>
#include <stddef.h>
#define NI __attribute__((noinline))

#define SCAN(NAME, T, INDEX, OP, START) \
NI uint32_t NAME(uint32_t *d, const T *a, INDEX n, uint32_t s) { \
    for (INDEX i = START; i < n; ++i) { s = s OP (uint32_t)a[i]; d[i] = s; } \
    return s; \
}
#define EXSCAN(NAME, T, OP) \
NI uint32_t NAME(uint32_t *d, const T *a, int n, uint32_t s) { \
    for (int i = 0; i < n; ++i) { uint32_t v = (uint32_t)a[i]; d[i] = s; s = s OP v; } \
    return s; \
}
SCAN(scan_add32, uint32_t, int, +, 0)
SCAN(scan_xor32, uint32_t, int, ^, 0)
SCAN(scan_or32, uint32_t, int, |, 0)
SCAN(scan_and32, uint32_t, int, &, 0)
SCAN(scan_add16, uint16_t, int, +, 0)
SCAN(scan_adds16, int16_t, int, +, 0)
SCAN(scan_xor16, uint16_t, int, ^, 0)
SCAN(scan_xors16, int16_t, int, ^, 0)
SCAN(scan_or16, uint16_t, int, |, 0)
SCAN(scan_and16, uint16_t, int, &, 0)
SCAN(scan_add_unsigned, uint32_t, unsigned, +, 0)
SCAN(scan_add_size, uint32_t, size_t, +, 0)
SCAN(scan_add_long, uint32_t, long long, +, 0)
SCAN(scan_add_start3, uint32_t, int, +, 3)
EXSCAN(scan_exadd32, uint32_t, +)
EXSCAN(scan_exxor32, uint32_t, ^)
EXSCAN(scan_exor32, uint32_t, |)
EXSCAN(scan_exadd16, uint16_t, +)
EXSCAN(scan_exadds16, int16_t, +)
SCAN(scan_sub16, uint16_t, int, -, 0)
SCAN(scan_subs16, int16_t, int, -, 0)
EXSCAN(scan_exsub32, uint32_t, -)
EXSCAN(scan_exsub16, uint16_t, -)
EXSCAN(scan_exsubs16, int16_t, -)
EXSCAN(scan_exand32, uint32_t, &)
EXSCAN(scan_exand16, uint16_t, &)
EXSCAN(scan_exands16, int16_t, &)
NI uint32_t scan_reverse_sub(uint32_t *d, const uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s = a[i] - s; d[i] = s; }
    return s;
}
NI uint32_t scan_store_first16(uint32_t *d, const uint16_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { d[i] = s; s += a[i]; }
    return s;
}

NI uint32_t scan_inplace(uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; a[i] = s; }
    return s;
}
NI uint32_t scan_restrict(uint32_t *restrict d, const uint32_t *restrict a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; d[i] = s; }
    return s;
}
NI uint32_t scan_fixed257(uint32_t *d, const uint32_t *a, uint32_t s) {
    for (int i = 0; i < 257; ++i) { s += a[i]; d[i] = s; }
    return s;
}
/* One function can contain several scans. Later seeds consume earlier live-outs;
 * a sibling map or volatile loop must neither suppress nor be absorbed by them. */
NI uint32_t scan_two_loops(uint32_t *d, const uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; d[i] = s; }
    s ^= UINT32_C(0x6123785);
    for (int j = 0; j < n; ++j) { s ^= d[j]; d[j] = s; }
    return s;
}
NI uint32_t scan_map_between(uint32_t *d, const uint32_t *a, uint32_t *m, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; d[i] = s; }
    for (int j = 0; j < n; ++j) { m[j] = a[j] + 3u; }
    for (int k = 0; k < n; ++k) { s ^= d[k]; d[k] = s; }
    return s;
}
NI uint32_t scan_after_volatile(uint32_t *d, const uint32_t *a, volatile uint32_t *m, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; m[i] = s; }
    for (int j = 0; j < n; ++j) { s ^= a[j]; d[j] = s; }
    return s;
}
/* Subtraction and load/store-order-sensitive exclusive folds. */
SCAN(scan_sub32, uint32_t, int, -, 0)
NI uint32_t scan_volatile(uint32_t *d, const volatile uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[i]; d[i] = s; }
    return s;
}
NI uint32_t scan_store_before_load(uint32_t *d, const uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { d[i] = s; s += a[i]; }
    return s;
}
NI uint32_t scan_truncated_address(uint32_t *d, const uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { s += a[(unsigned char)i]; d[i] = s; }
    return s;
}
NI uint32_t scan_conditional(uint32_t *d, const uint32_t *a, int n, uint32_t s) {
    for (int i = 0; i < n; ++i) { if (a[i] & 1) s += a[i]; d[i] = s; }
    return s;
}

#ifndef PREFIX_SCAN_KERNELS_ONLY
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <limits.h>
#ifndef PREFIX_SCAN_FREESTANDING
#include <sys/mman.h>
#include <unistd.h>
#endif

#ifdef PREFIX_SCAN_FREESTANDING
int memcmp(const void *a, const void *b, size_t n) {
    const volatile unsigned char *x = a, *y = b;
    for (size_t i = 0; i < n; ++i) { if (x[i] != y[i]) return x[i] < y[i] ? -1 : 1; }
    return 0;
}
#endif

enum { ADD, XOR, OR, AND, SUB, REVERSE_SUB };
static uint64_t checksum = UINT64_C(0x531268ace);
static unsigned cases;
static uint32_t combine(uint32_t s, uint32_t a, int op) {
    switch (op) { case ADD: return s + a; case XOR: return s ^ a;
        case OR: return s | a; case AND: return s & a; case REVERSE_SUB: return a - s; default: return s - a; }
}
/* Volatile reference: cannot be vectorized, CSE'd or interchanged with stores. */
static uint32_t reference(uint32_t *d, const void *a, int n, uint32_t s,
                          int bits, int sign, int op, int exclusive, int start) {
    volatile uint32_t *out = d;
    for (int i = start; i < n; ++i) {
        uint32_t v = bits == 32 ? ((const volatile uint32_t *)a)[i] :
            sign ? (uint32_t)((const volatile int16_t *)a)[i] : ((const volatile uint16_t *)a)[i];
        if (exclusive) out[i] = s;
        s = combine(s, v, op);
        if (!exclusive) out[i] = s;
    }
    return s;
}
static void verify(const char *name, uint32_t got, uint32_t want,
                   const void *actual, const void *expected, size_t bytes) {
    if (got != want || memcmp(actual, expected, bytes)) {
#ifdef PREFIX_SCAN_FREESTANDING
        (void)name;
        __builtin_trap();
#else
        fprintf(stderr, "prefix scan FAIL %s case=%u return=%08x expected=%08x\n", name, cases, got, want);
        exit(1);
#endif
    }
    checksum = checksum * 33 + got;
    const unsigned char *p = actual;
    for (size_t i = 0; i < bytes; i += 37) checksum = checksum * 33 + p[i];
    ++cases;
}
static void fill(void *p, size_t n, unsigned salt) {
    unsigned char *a = p;
    uint32_t r = UINT32_C(0x9e3779b9) ^ salt;
    for (size_t i = 0; i < n; ++i) { r ^= r << 13; r ^= r >> 17; r ^= r << 5; a[i] = (unsigned char)r; }
}
#define RUN(FN, T, BITS, SIGN, OP, EXCLUSIVE, START) do { \
    fill(actual, sizeof(actual), (unsigned)n + seed); memcpy(expected, actual, sizeof(actual)); \
    uint32_t want = reference(expected + 8, input, n, seed, BITS, SIGN, OP, EXCLUSIVE, START); \
    uint32_t got = FN(actual + 8, (const T *)input, n, seed); \
    verify(#FN, got, want, actual, expected, sizeof(actual)); \
} while (0)
static void separate_arrays(void) {
    static uint32_t actual[1056], expected[1056], input[1056];
    static const int lengths[] = {INT_MIN, -17, -1, 0, 1, 2, 3, 4, 7, 8, 12, 15, 16, 17, 19, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257, 511, 512, 513, 1023};
    static const uint32_t seeds[] = {0, 1, UINT32_MAX, UINT32_C(0x80000000), UINT32_C(0xf12567ab)};
    for (unsigned j = 0; j < sizeof(lengths) / sizeof(lengths[0]); ++j) {
        int n = lengths[j];
        fill(input, sizeof(input), (unsigned)n);
        for (unsigned q = 0; q < sizeof(seeds) / sizeof(seeds[0]); ++q) {
            uint32_t seed = seeds[q];
            RUN(scan_add32, uint32_t, 32, 0, ADD, 0, 0);
            RUN(scan_xor32, uint32_t, 32, 0, XOR, 0, 0);
            RUN(scan_or32, uint32_t, 32, 0, OR, 0, 0);
            RUN(scan_and32, uint32_t, 32, 0, AND, 0, 0);
            RUN(scan_add16, uint16_t, 16, 0, ADD, 0, 0);
            RUN(scan_adds16, int16_t, 16, 1, ADD, 0, 0);
            RUN(scan_xor16, uint16_t, 16, 0, XOR, 0, 0);
            RUN(scan_xors16, int16_t, 16, 1, XOR, 0, 0);
            RUN(scan_or16, uint16_t, 16, 0, OR, 0, 0);
            RUN(scan_and16, uint16_t, 16, 0, AND, 0, 0);
            RUN(scan_add_start3, uint32_t, 32, 0, ADD, 0, 3);
            RUN(scan_exadd32, uint32_t, 32, 0, ADD, 1, 0);
            RUN(scan_exxor32, uint32_t, 32, 0, XOR, 1, 0);
            RUN(scan_exor32, uint32_t, 32, 0, OR, 1, 0);
            RUN(scan_exadd16, uint16_t, 16, 0, ADD, 1, 0);
            RUN(scan_exadds16, int16_t, 16, 1, ADD, 1, 0);
            RUN(scan_sub32, uint32_t, 32, 0, SUB, 0, 0);
            RUN(scan_reverse_sub, uint32_t, 32, 0, REVERSE_SUB, 0, 0);
            RUN(scan_sub16, uint16_t, 16, 0, SUB, 0, 0);
            RUN(scan_subs16, int16_t, 16, 1, SUB, 0, 0);
            RUN(scan_exsub32, uint32_t, 32, 0, SUB, 1, 0);
            RUN(scan_exsub16, uint16_t, 16, 0, SUB, 1, 0);
            RUN(scan_exsubs16, int16_t, 16, 1, SUB, 1, 0);
            RUN(scan_exand32, uint32_t, 32, 0, AND, 1, 0);
            RUN(scan_exand16, uint16_t, 16, 0, AND, 1, 0);
            RUN(scan_exands16, int16_t, 16, 1, AND, 1, 0);
            RUN(scan_store_before_load, uint32_t, 32, 0, ADD, 1, 0);
            RUN(scan_store_first16, uint16_t, 16, 0, ADD, 1, 0);
            RUN(scan_volatile, uint32_t, 32, 0, ADD, 0, 0);
            RUN(scan_restrict, uint32_t, 32, 0, ADD, 0, 0);
            if (n >= 0) {
                RUN(scan_add_unsigned, uint32_t, 32, 0, ADD, 0, 0);
                RUN(scan_add_size, uint32_t, 32, 0, ADD, 0, 0);
                RUN(scan_add_long, uint32_t, 32, 0, ADD, 0, 0);
            }
        }
    }
    fill(actual, sizeof(actual), 777); memcpy(expected, actual, sizeof(actual));
    uint32_t want = reference(expected + 8, input, 257, 13, 32, 0, ADD, 0, 0);
    uint32_t got = scan_fixed257(actual + 8, input, 13);
    verify("scan_fixed257", got, want, actual, expected, sizeof(actual));
}
static void sibling_loops(void) {
    static uint32_t actual[288], expected[288], input[288], map[288], expected_map[288];
    for (int n = -1; n <= 257; ++n) {
        uint32_t seed = UINT32_C(0xb927593d) + (uint32_t)n;
        fill(input, sizeof(input), (unsigned)n);
        fill(actual, sizeof(actual), seed); memcpy(expected, actual, sizeof(actual));
        uint32_t want = reference(expected + 8, input, n, seed, 32, 0, ADD, 0, 0);
        want = reference(expected + 8, expected + 8, n, want ^ UINT32_C(0x6123785), 32, 0, XOR, 0, 0);
        uint32_t got = scan_two_loops(actual + 8, input, n, seed);
        verify("sibling-scans", got, want, actual, expected, sizeof(actual));

        fill(actual, sizeof(actual), seed); memcpy(expected, actual, sizeof(actual));
        fill(map, sizeof(map), seed + 1); memcpy(expected_map, map, sizeof(map));
        want = reference(expected + 8, input, n, seed, 32, 0, ADD, 0, 0);
        for (int i = 0; i < n; ++i) ((volatile uint32_t *)expected_map)[i + 8] = ((const volatile uint32_t *)input)[i] + 3u;
        want = reference(expected + 8, expected + 8, n, want, 32, 0, XOR, 0, 0);
        got = scan_map_between(actual + 8, input, map + 8, n, seed);
        verify("scan-map-scan", got, want, actual, expected, sizeof(actual));
        verify("sibling-map", got, want, map, expected_map, sizeof(map));

        fill(actual, sizeof(actual), seed); memcpy(expected, actual, sizeof(actual));
        fill(map, sizeof(map), seed + 1); memcpy(expected_map, map, sizeof(map));
        want = reference(expected_map + 8, input, n, seed, 32, 0, ADD, 0, 0);
        want = reference(expected + 8, input, n, want, 32, 0, XOR, 0, 0);
        got = scan_after_volatile(actual + 8, input, map + 8, n, seed);
        verify("scan-after-volatile", got, want, actual, expected, sizeof(actual));
        verify("volatile-sibling", got, want, map, expected_map, sizeof(map));
    }
}
static void overlapping_arrays(void) {
    static uint32_t actual[2048], expected[2048];
    for (int n = 0; n <= 257; ++n) {
        for (int off = -40; off <= 40; off += 4) {
            fill(actual, sizeof(actual), (unsigned)(n * 127 + off)); memcpy(expected, actual, sizeof(actual));
            uint32_t seed = UINT32_C(0xff102030) + (uint32_t)n;
            uint32_t want = reference(expected + 512 + off / 4, expected + 512, n, seed, 32, 0, ADD, 0, 0);
            uint32_t got = scan_add32(actual + 512 + off / 4, actual + 512, n, seed);
            verify("overlap32", got, want, actual, expected, sizeof(actual));
            fill(actual, sizeof(actual), (unsigned)(n + off)); memcpy(expected, actual, sizeof(actual));
            want = reference(expected + 512 + off / 4, expected + 512, n, seed, 32, 0, XOR, 1, 0);
            got = scan_exxor32(actual + 512 + off / 4, actual + 512, n, seed);
            verify("exclusive-overlap32", got, want, actual, expected, sizeof(actual));
            fill(actual, sizeof(actual), (unsigned)(n * 23 + off)); memcpy(expected, actual, sizeof(actual));
            want = reference(expected + 512 + off / 4, expected + 512, n, seed, 32, 0, SUB, 1, 0);
            got = scan_exsub32(actual + 512 + off / 4, actual + 512, n, seed);
            verify("exclusive-sub-overlap32", got, want, actual, expected, sizeof(actual));
            fill(actual, sizeof(actual), (unsigned)(n * 29 + off)); memcpy(expected, actual, sizeof(actual));
            want = reference(expected + 512 + off / 4, expected + 512, n, seed, 32, 0, AND, 1, 0);
            got = scan_exand32(actual + 512 + off / 4, actual + 512, n, seed);
            verify("exclusive-and-overlap32", got, want, actual, expected, sizeof(actual));
            /* Independent scalar order: the load sees this iteration's store. */
            fill(actual, sizeof(actual), (unsigned)(n * 31 + off)); memcpy(expected, actual, sizeof(actual));
            want = seed;
            for (int i = 0; i < n; ++i) {
                ((volatile uint32_t *)expected)[512 + off / 4 + i] = want;
                want += ((const volatile uint32_t *)expected)[512 + i];
            }
            got = scan_store_before_load(actual + 512 + off / 4, actual + 512, n, seed);
            verify("store-first-overlap32", got, want, actual, expected, sizeof(actual));
            fill(actual, sizeof(actual), (unsigned)(n * 37 + off)); memcpy(expected, actual, sizeof(actual));
            want = seed;
            for (int i = 0; i < n; ++i) {
                ((volatile uint32_t *)expected)[512 + off / 4 + i] = want;
                want += ((const volatile uint16_t *)(expected + 512))[i];
            }
            got = scan_store_first16(actual + 512 + off / 4, (const uint16_t *)(actual + 512), n, seed);
            verify("store-first-overlap16", got, want, actual, expected, sizeof(actual));
            fill(actual, sizeof(actual), (unsigned)(n * 17 + off)); memcpy(expected, actual, sizeof(actual));
            want = reference(expected + 512 + off / 4, expected + 512, n, seed, 16, 0, ADD, 0, 0);
            got = scan_add16(actual + 512 + off / 4, (const uint16_t *)(actual + 512), n, seed);
            verify("overlap16", got, want, actual, expected, sizeof(actual));
        }
        fill(actual, sizeof(actual), (unsigned)n); memcpy(expected, actual, sizeof(actual));
        uint32_t want = reference(expected, expected, n, 77, 32, 0, ADD, 0, 0);
        uint32_t got = scan_inplace(actual, n, 77);
        verify("in-place", got, want, actual, expected, sizeof(actual));
        /* Store-before-load is NOT a valid in-place exclusive scan. */
        fill(actual, sizeof(actual), (unsigned)n); memcpy(expected, actual, sizeof(actual));
        uint32_t s = 13;
        for (int i = 0; i < n; ++i) { ((volatile uint32_t *)expected)[i] = s; s += ((volatile uint32_t *)expected)[i]; }
        got = scan_store_before_load(actual, actual, n, 13);
        verify("store-before-load", got, s, actual, expected, sizeof(actual));
    }
}
#ifndef PREFIX_SCAN_FREESTANDING
static void guard_pages(void) {
    size_t page = (size_t)sysconf(_SC_PAGESIZE);
    unsigned char *input = mmap(NULL, page * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    unsigned char *output = mmap(NULL, page * 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (input == MAP_FAILED || output == MAP_FAILED || mprotect(input + page, page, PROT_NONE) || mprotect(output + page, page, PROT_NONE)) { perror("guard pages"); exit(2); }
    uint32_t expected[128];
    for (int n = 0; n < 80; ++n) {
        uint32_t *dst = (uint32_t *)(output + page) - n;
        const uint32_t *src32 = (const uint32_t *)(input + page) - n;
        const uint16_t *src16 = (const uint16_t *)(input + page) - n;
        fill(input, page, (unsigned)n);
        uint32_t want = reference(expected, src32, n, UINT32_MAX, 32, 0, ADD, 0, 0);
        uint32_t got = scan_add32(dst, src32, n, UINT32_MAX);
        verify("guard32", got, want, dst, expected, (size_t)n * 4);
        want = reference(expected, src16, n, 71, 16, 0, ADD, 0, 0);
        got = scan_add16(dst, src16, n, 71);
        verify("guard16", got, want, dst, expected, (size_t)n * 4);
        want = reference(expected, src16, n, 71, 16, 1, ADD, 0, 0);
        got = scan_adds16(dst, (const int16_t *)src16, n, 71);
        verify("guard-signed16", got, want, dst, expected, (size_t)n * 4);
        want = reference(expected, src32, n, 71, 32, 0, SUB, 1, 0);
        got = scan_exsub32(dst, src32, n, 71);
        verify("guard-exsub", got, want, dst, expected, (size_t)n * 4);
        want = reference(expected, src16, n, UINT32_MAX, 16, 0, AND, 1, 0);
        got = scan_exand16(dst, src16, n, UINT32_MAX);
        verify("guard-exand16", got, want, dst, expected, (size_t)n * 4);
    }
    /* No speculation on zero/negative trip counts, even with inaccessible pointers. */
    if (scan_add32((uint32_t *)(output + page), (const uint32_t *)(input + page), -1, 19) != 19) exit(1);
    munmap(input, page * 2); munmap(output, page * 2);
}
#endif
int main(void) {
    separate_arrays(); overlapping_arrays(); sibling_loops();
#ifndef PREFIX_SCAN_FREESTANDING
    guard_pages();
#endif
#ifndef PREFIX_SCAN_FREESTANDING
    printf("prefix-scan %016llx %u\n", (unsigned long long)checksum, cases);
#endif
    return 0;
}
#endif
