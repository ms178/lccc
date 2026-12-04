/* Separate-TU runtime benchmark driver. Compile this TU once with GCC and
 * link it to each compiler's kernel object, without LTO. No QEMU timing. */
#define _POSIX_C_SOURCE 200809L
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

extern uint32_t scan_add32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_xor32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_add16(uint32_t *, const uint16_t *, int, uint32_t);
extern uint32_t scan_adds16(uint32_t *, const int16_t *, int, uint32_t);
extern uint32_t scan_exadd32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_sub32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_exsub32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_exand32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_store_before_load(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_store_first16(uint32_t *, const uint16_t *, int, uint32_t);

typedef uint32_t (*kernel)(uint32_t *, const void *, int, uint32_t);
static uint32_t add32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_add32(d, s, n, seed); }
static uint32_t xor32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_xor32(d, s, n, seed); }
static uint32_t add16(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_add16(d, s, n, seed); }
static uint32_t adds16(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_adds16(d, s, n, seed); }
static uint32_t exadd32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_exadd32(d, s, n, seed); }
static uint32_t sub32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_sub32(d, s, n, seed); }
static uint32_t exsub32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_exsub32(d, s, n, seed); }
static uint32_t exand32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_exand32(d, s, n, seed); }
static uint32_t storefirst32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_store_before_load(d, s, n, seed); }
static uint32_t storefirst16(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_store_first16(d, s, n, seed); }
static kernel functions[] = {add32, xor32, add16, adds16, exadd32, sub32, exsub32, exand32, storefirst32, storefirst16};
/* Outside the timed interval: check every prefix and carry, including AND
 * cases whose eventual carry is zero. memcpy avoids type-punning UB in this
 * GCC-built driver; volatile recurrence keeps the reference scalar. */
static void verify(int which, const uint32_t *dst, const void *src, int n, uint32_t seed, uint32_t got) {
    volatile uint32_t s = seed;
    for (int i = 0; i < n; ++i) {
        uint32_t x;
        if (which == 2 || which == 9) {
            uint16_t v; memcpy(&v, (const unsigned char *)src + (size_t)i * 2, 2); x = v;
        } else if (which == 3) {
            int16_t v; memcpy(&v, (const unsigned char *)src + (size_t)i * 2, 2); x = (uint32_t)v;
        } else {
            memcpy(&x, (const unsigned char *)src + (size_t)i * 4, 4);
        }
        uint32_t before = s;
        if (which == 1) s ^= x;
        else if (which == 5 || which == 6) s -= x;
        else if (which == 7) s &= x;
        else s += x;
        uint32_t want = which == 4 || which >= 6 ? before : s;
        if (dst[i] != want) {
            fprintf(stderr, "prefix benchmark mismatch case=%d n=%d i=%d got=%08x want=%08x\n", which, n, i, dst[i], want);
            exit(1);
        }
    }
    if (s != got) { fprintf(stderr, "prefix benchmark carry mismatch\n"); exit(1); }
}

static double now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) { perror("clock_gettime"); exit(2); }
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}
int main(int argc, char **argv) {
    if (argc != 4) return 2;
    int which = atoi(argv[1]), n = atoi(argv[2]);
    unsigned long long rounds = strtoull(argv[3], NULL, 10);
    if (which < 0 || (unsigned)which >= sizeof(functions) / sizeof(functions[0]) || n < 1 || n > 8388608 || rounds < 1) return 2;
    kernel fn = functions[which];
    uint32_t *src = malloc((size_t)n * 4), *dst = malloc((size_t)n * 4);
    if (!src || !dst) return 2;
    uint32_t random = UINT32_C(0x98137825);
    for (int i = 0; i < n; ++i) { random ^= random << 13; random ^= random >> 17; random ^= random << 5; src[i] = random; }
    for (int i = 0; i < 32; ++i) {
        uint32_t seed = UINT32_MAX - (uint32_t)i * UINT32_C(0x1020304);
        uint32_t got = fn(dst, src, n, seed);
        verify(which, dst, src, n, seed, got);
    }
    uint64_t sum = 0;
    uint32_t got = 0;
    double begin = now();
    for (unsigned long long i = 0; i < rounds; ++i) {
        got = fn(dst, src, n, (uint32_t)i);
        sum += got;
    }
    double seconds = now() - begin;
    verify(which, dst, src, n, (uint32_t)(rounds - 1), got);
    for (int i = 0; i < n; ++i) sum = sum * 33 + dst[i];
    printf("%.9f %016llx\n", seconds, (unsigned long long)sum);
    free(src); free(dst);
    return 0;
}
