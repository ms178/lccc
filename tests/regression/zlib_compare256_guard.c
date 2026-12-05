/* MB-44: every unrolled load remains behind the preceding mismatch guard.
 * Link with the canonical benchmark kernel, not a rewritten approximation. */
#include <stdint.h>
#include <stddef.h>
#include <sys/mman.h>
#include <unistd.h>

extern uint32_t zlib_compare256_64(const unsigned char *, const unsigned char *);

static void fill(unsigned char *p, size_t n)
{
    size_t i;
    for (i = 0; i < n; ++i) p[i] = (unsigned char)(i * 29 + 113);
}

int main(void)
{
    long query = sysconf(_SC_PAGESIZE);
    size_t page, n, pos, bit, offset;
    unsigned char *a, *b, *left, *right;
    if (query < 1024) return 10;
    page = (size_t)query;
    a = mmap(0, page * 3, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    b = mmap(0, page * 3, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (a == MAP_FAILED || b == MAP_FAILED) return 11;
    if (mprotect(a + page, page, PROT_READ | PROT_WRITE)
        || mprotect(b + page, page, PROT_READ | PROT_WRITE)) return 12;

    /* The normal exit may read exactly 256 bytes, never the following chunk.
     * Vary both base alignments and check identical/overlapping input ranges. */
    for (offset = 0; offset < 8; ++offset) {
        left = a + page * 2 - 256 - offset;
        right = b + page * 2 - 256 - (7 - offset);
        fill(left, 256);
        fill(right, 256);
        if (zlib_compare256_64(left, right) != 256) return 1;
        if (zlib_compare256_64(left, left) != 256) return 2;
        if (zlib_compare256_64(left, left + 1) != 0) return 6;
    }
    left = a + page * 2 - 256;
    right = b + page * 2 - 256;
    fill(left, 256);
    fill(right, 256);
    if (zlib_compare256_64(left, right) != 256) return 3;

    /* Only n bytes are mapped. A mismatch in the LAST readable word must
     * return without loading any later word, even in the same unroll group.
     * All eight bit positions guard the ctz nonzero precondition/byte index. */
    for (n = 8; n <= 256; n += 8) {
        left = a + page * 2 - n;
        right = b + page * 2 - n;
        fill(left, n);
        fill(right, n);
        for (pos = n - 8; pos < n; ++pos) {
            for (bit = 0; bit < 8; ++bit) {
                right[pos] ^= (unsigned char)(1U << bit);
                if (zlib_compare256_64(left, right) != pos) return 4;
                if (zlib_compare256_64(right, left) != pos) return 5;
                right[pos] ^= (unsigned char)(1U << bit);
            }
        }
    }
    if (munmap(a, page * 3) || munmap(b, page * 3)) return 13;
    return 0;
}
