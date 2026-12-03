/* Separate-TU runtime benchmark driver. Compile this TU once with GCC and
 * link it to each compiler's kernel object, without LTO. No QEMU timing. */
#define _POSIX_C_SOURCE 200809L
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

extern uint32_t scan_add32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_xor32(uint32_t *, const uint32_t *, int, uint32_t);
extern uint32_t scan_add16(uint32_t *, const uint16_t *, int, uint32_t);
extern uint32_t scan_adds16(uint32_t *, const int16_t *, int, uint32_t);
extern uint32_t scan_exadd32(uint32_t *, const uint32_t *, int, uint32_t);

typedef uint32_t (*kernel)(uint32_t *, const void *, int, uint32_t);
static uint32_t add32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_add32(d, s, n, seed); }
static uint32_t xor32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_xor32(d, s, n, seed); }
static uint32_t add16(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_add16(d, s, n, seed); }
static uint32_t adds16(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_adds16(d, s, n, seed); }
static uint32_t exadd32(uint32_t *d, const void *s, int n, uint32_t seed) { return scan_exadd32(d, s, n, seed); }
static double now(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) { perror("clock_gettime"); exit(2); }
    return (double)ts.tv_sec + (double)ts.tv_nsec * 1e-9;
}
int main(int argc, char **argv) {
    if (argc != 4) return 2;
    int which = atoi(argv[1]), n = atoi(argv[2]);
    unsigned long long rounds = strtoull(argv[3], NULL, 10);
    if (which < 0 || which > 4 || n < 1 || n > 8388608 || rounds < 1) return 2;
    kernel functions[] = {add32, xor32, add16, adds16, exadd32};
    kernel fn = functions[which];
    uint32_t *src = malloc((size_t)n * 4), *dst = malloc((size_t)n * 4);
    if (!src || !dst) return 2;
    uint32_t random = UINT32_C(0x98137825);
    for (int i = 0; i < n; ++i) { random ^= random << 13; random ^= random >> 17; random ^= random << 5; src[i] = random; }
    for (int i = 0; i < 32; ++i) (void)fn(dst, src, n, (uint32_t)i);
    uint64_t sum = 0;
    double begin = now();
    for (unsigned long long i = 0; i < rounds; ++i) sum += fn(dst, src, n, (uint32_t)i);
    double seconds = now() - begin;
    sum ^= dst[n-1];
    printf("%.9f %016llx\n", seconds, (unsigned long long)sum);
    free(src); free(dst);
    return 0;
}
