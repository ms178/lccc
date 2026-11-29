#define _GNU_SOURCE
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

static uint32_t g32[32];

__attribute__((noinline))
uint32_t xor_local_32(uint32_t seed, uint32_t bit) {
    uint32_t a[32];
    for (int i = 0; i < 32; i++) {
        a[i] = seed ^ (uint32_t)(i * 0x9e3779b9u + 7u);
    }
    uint32_t acc = 0;
    for (int i = 0; i < 32; i++) {
        acc ^= (a[i] >> (bit & 31u)) & 1u;
    }
    return acc;
}

__attribute__((noinline))
uint32_t xor_local_24(uint32_t seed, uint32_t bit) {
    uint32_t a[24];
    for (int i = 0; i < 24; i++) {
        a[i] = seed + (uint32_t)(i * 0x85ebca6bu);
    }
    uint32_t acc = 0;
    for (int i = 0; i < 24; i++) {
        acc ^= (a[i] >> (bit & 31u)) & 1u;
    }
    return acc;
}

__attribute__((noinline))
uint32_t xor_global_32(uint32_t bit) {
    uint32_t acc = 0;
    for (int i = 0; i < 32; i++) {
        acc ^= (g32[i] >> (bit & 31u)) & 1u;
    }
    return acc;
}

__attribute__((noinline))
uint32_t bittest_table_xor_global(uint32_t mask) {
    uint32_t acc = 0;
    for (int i = 0; i < 32; i++) {
        if ((mask >> i) & 1u) {
            acc ^= g32[i];
        }
    }
    return acc;
}

__attribute__((noinline))
uint32_t bittest_table_xor_local(uint32_t mask, uint32_t seed) {
    uint32_t tbl[32];
    for (unsigned i = 0; i < 32u; i++) {
        tbl[i] = seed + i * 0x9e3779b9u;
    }
    uint32_t acc = 0;
    for (unsigned i = 0; i < 32u; i++) {
        if ((mask >> i) & 1u) {
            acc ^= tbl[i];
        }
    }
    return acc;
}

__attribute__((noinline))
uint32_t bittest_table_xor_local_24(uint32_t mask, uint32_t seed) {
    uint32_t tbl[24];
    for (unsigned i = 0; i < 24u; i++) {
        tbl[i] = seed + i * 0x85ebca6bu;
    }
    uint32_t acc = 0;
    for (unsigned i = 0; i < 24u; i++) {
        if ((mask >> i) & 1u) {
            acc ^= tbl[i];
        }
    }
    return acc;
}

__attribute__((noinline))
uint32_t xor_guarded_ptr(const uint32_t *p, int n, uint32_t bit) {
    uint32_t acc = 0;
    for (int i = 0; i < n; i++) {
        acc ^= (p[i] >> (bit & 31u)) & 1u;
    }
    return acc;
}

int main(void) {
    long page = sysconf(_SC_PAGESIZE);
    if (page <= 0) return 2;
    char *mem = mmap(0, (size_t)page * 2, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mem == MAP_FAILED) return 3;
    if (mprotect(mem + page, (size_t)page, PROT_NONE) != 0) return 4;

    for (int i = 0; i < 32; i++) g32[i] = (uint32_t)(i * 0x45d9f3bu + 17u);
    uint32_t h = 0;
    for (uint32_t bit = 0; bit < 32; bit += 5) {
        h = h * 3u + xor_local_32(bit * 131u, bit);
        h = h * 3u + xor_local_24(bit * 97u, bit);
        h = h * 3u + xor_global_32(bit);
        h = h * 3u + bittest_table_xor_global(bit * 0x10204081u + 1u);
        h = h * 3u + bittest_table_xor_local(bit * 0x08040201u + 3u, bit * 71u);
        h = h * 3u + bittest_table_xor_local_24(bit * 0x01020408u + 5u, bit * 53u);
    }
    for (int n = 0; n <= 32; n++) {
        uint32_t *p = (uint32_t *)(mem + page) - n;
        for (int i = 0; i < n; i++) p[i] = (uint32_t)(i * 0x11111111u + (unsigned)n);
        h = h * 3u + xor_guarded_ptr(p, n, (uint32_t)n);
    }
    printf("%u\n", h);
    return munmap(mem, (size_t)page * 2) != 0;
}
