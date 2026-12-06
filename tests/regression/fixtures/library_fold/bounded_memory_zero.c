/* This is executed by qemu-i386 with a nonzero guest base, not by relaxing
 * the host's mmap_min_addr. Address zero is real readable guest storage.
 * Compile this driver with GCC -fno-builtin -fno-delete-null-pointer-checks;
 * its oracle is the actual libc scan, not an optimizer's memchr identity. */
#define _GNU_SOURCE
#include <stddef.h>
#include <sys/mman.h>
extern void *memchr(const void *, int, size_t);
extern int bm_head(const void *, int);
extern int bm_head_reverse(const void *, int);
extern int bm_head_effect(const void *, unsigned *, int *);
extern int bm_two_heads(const void *, int, int);
extern int bm_head_branch(const void *, int, int);
extern int bm_head_loop(const void *, int);

int main(void) {
    unsigned char *storage = mmap((void *)0, 4096, PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    if (storage == MAP_FAILED) return 90;
    if (storage != (void *)0) return 91;
    const unsigned positions[] = {0, 1, 7, 255, 1023, 1024};
    const int needles[] = {7, 263, -249, 255, -1, 511};
    for (unsigned offset = 0; offset < 16; ++offset) {
        unsigned char *p = storage + offset;
        for (unsigned k = 0; k < sizeof(positions) / sizeof(positions[0]); ++k) {
            for (unsigned j = 0; j < sizeof(needles) / sizeof(needles[0]); ++j) {
                int c = needles[j];
                for (unsigned i = 0; i < 1024; ++i) p[i] = 3;
                if (positions[k] < 1024) p[positions[k]] = (unsigned char)c;
                int expected = memchr(p, c, 1024) == p;
                if (bm_head(p, c) != expected || bm_head_reverse(p, c) == expected) return 1;
                unsigned calls = 0;
                int copy = c;
                if (bm_head_effect(p, &calls, &copy) != expected || calls != 1 || copy != c + 1) return 2;
                int other = memchr(p, c + 1, 1024) != p;
                if (bm_two_heads(p, c, c + 1) != expected + 2 * other) return 3;
                if (bm_head_branch(p, c, 1) != expected + 1 || bm_head_branch(p, c, 0) != 5) return 4;
                int sum = 0;
                for (int i = 0; i < 3; ++i) sum += memchr(p, c + i, 1024) == p;
                if (bm_head_loop(p, c) != sum) return 5;
            }
        }
    }
    return munmap(storage, 4096) ? 92 : 0;
}
