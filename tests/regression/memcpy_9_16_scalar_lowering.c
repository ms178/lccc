/* Copies of 9 to 16 bytes are lowered to two overlapping 8-byte load/store
 * pairs (offsets 0 and n-8) instead of a memcpy call. This fixture checks the
 * lowering at runtime against GCC 16.2 for every size in that range, in both
 * shapes the pass accepts:
 *
 *  - a partial copy into a local aggregate (the object stays a candidate for
 *    SROA, so the destination offset is a constant GEP into an alloca);
 *  - a copy between two pointer parameters (no local object involved).
 *
 * Each case plants guard bytes on both sides of the copied range and checks
 * that nothing outside [dst, dst + n) changed, and that the copied bytes are
 * exact, including when the source is misaligned and the chunks overlap in
 * the middle. The sizes just outside the range (3, 5, 6, 7, 17) keep their
 * memcpy and are checked the same way, so a change in either direction shows.
 */
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define GUARD 0xA5u

static uint64_t hash_bytes(const unsigned char *p, size_t n, uint64_t h) {
    for (size_t i = 0; i < n; i++)
        h = (h ^ p[i]) * 0x100000001B3ull;
    return h;
}

/* Local destination: the copy is a partial copy into an alloca. */
#define LOCAL_CASE(N)                                                     \
    __attribute__((noinline)) static uint64_t local_##N(                  \
        const unsigned char *src, unsigned fill) {                        \
        unsigned char obj[48];                                            \
        memset(obj, (int)fill, sizeof obj);                               \
        memcpy(obj + 9, src + 3, N);                                      \
        uint64_t h = hash_bytes(obj, sizeof obj, 0xcbf29ce484222325ull); \
        /* Guards: the bytes before and after the copied range are fill. */ \
        for (size_t i = 0; i < 9; i++)                                    \
            h += obj[i] != (unsigned char)fill;                           \
        for (size_t i = 9 + (N); i < sizeof obj; i++)                     \
            h += obj[i] != (unsigned char)fill;                           \
        return h;                                                         \
    }

/* Pointer destination: both roots are parameters, no local object. */
#define PTR_CASE(N)                                                       \
    __attribute__((noinline)) static uint64_t ptr_##N(                    \
        unsigned char *dst, const unsigned char *src) {                   \
        memset(dst, GUARD, 40);                                           \
        memcpy(dst + 4, src + 1, N);                                      \
        return hash_bytes(dst, 40, 0xcbf29ce484222325ull);                \
    }

/* Overlapping-chunk case with source and destination in one buffer. The two
 * regions are disjoint, so the copy is defined; the chunks overlap inside
 * the copied range only. */
#define SELF_CASE(N)                                                      \
    __attribute__((noinline)) static uint64_t self_##N(unsigned char *buf) { \
        memcpy(buf + 24, buf + 1, N);                                     \
        return hash_bytes(buf, 64, 0xcbf29ce484222325ull);                \
    }

LOCAL_CASE(9)  LOCAL_CASE(10) LOCAL_CASE(11) LOCAL_CASE(12)
LOCAL_CASE(13) LOCAL_CASE(14) LOCAL_CASE(15) LOCAL_CASE(16)
LOCAL_CASE(1)  LOCAL_CASE(2)  LOCAL_CASE(4)  LOCAL_CASE(8)
LOCAL_CASE(3)  LOCAL_CASE(5)  LOCAL_CASE(6)  LOCAL_CASE(7)
LOCAL_CASE(17)

PTR_CASE(9)  PTR_CASE(10) PTR_CASE(11) PTR_CASE(12)
PTR_CASE(13) PTR_CASE(14) PTR_CASE(15) PTR_CASE(16)
PTR_CASE(3)  PTR_CASE(17)

SELF_CASE(9)  SELF_CASE(12) SELF_CASE(16)

int main(void) {
    unsigned char src[64];
    for (unsigned i = 0; i < sizeof src; i++)
        src[i] = (unsigned char)(i * 37u + 11u);

    uint64_t total = 0;
#define RUN_LOCAL(N) total = total * 31 + local_##N(src, 0x3Bu + N)
    RUN_LOCAL(9);  RUN_LOCAL(10); RUN_LOCAL(11); RUN_LOCAL(12);
    RUN_LOCAL(13); RUN_LOCAL(14); RUN_LOCAL(15); RUN_LOCAL(16);
    RUN_LOCAL(1);  RUN_LOCAL(2);  RUN_LOCAL(4);  RUN_LOCAL(8);
    RUN_LOCAL(3);  RUN_LOCAL(5);  RUN_LOCAL(6);  RUN_LOCAL(7);
    RUN_LOCAL(17);
    printf("local %016llx\n", (unsigned long long)total);

    unsigned char dst[40];
#define RUN_PTR(N) total = total * 31 + ptr_##N(dst, src)
    RUN_PTR(9);  RUN_PTR(10); RUN_PTR(11); RUN_PTR(12);
    RUN_PTR(13); RUN_PTR(14); RUN_PTR(15); RUN_PTR(16);
    RUN_PTR(3);  RUN_PTR(17);
    printf("ptr %016llx\n", (unsigned long long)total);

    unsigned char buf[64];
    for (unsigned i = 0; i < sizeof buf; i++)
        buf[i] = (unsigned char)(i ^ 0x5Au);
#define RUN_SELF(N) total = total * 31 + self_##N(buf)
    RUN_SELF(9); RUN_SELF(12); RUN_SELF(16);
    printf("self %016llx\n", (unsigned long long)total);
    return 0;
}
