/* GCC-built common driver; production/baseline/disabled kernels are separate
 * translation units. Inaccessible neighboring pages catch widened accesses;
 * all accessible bytes are canaries except the operation's exact write range. */
#define _GNU_SOURCE 1
#include <stddef.h>
#include <sys/mman.h>
#include <unistd.h>

#define EQUALITY(N) extern int eq_##N(const void *, const void *);
EQUALITY(2)
EQUALITY(3)
EQUALITY(7)
EQUALITY(8)
EQUALITY(9)
EQUALITY(15)
EQUALITY(16)
extern int empty_length_at_end(const char *);
extern int search_one_at_end(char *, int);
#define DECLARE(NAME) extern long NAME(char *,const char *,int);
DECLARE(copy_string)
DECLARE(copy_string_end)
DECLARE(copy_padded)
DECLARE(copy_padded_end)
DECLARE(copy_memory_end)
DECLARE(format_literal)
DECLARE(format_bounded)
DECLARE(format_character)
DECLARE(format_character_one)
DECLARE(format_zero)

static char *region(size_t page) {
    char *base = mmap(0, page*3, PROT_NONE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED) { return 0; }
    if (mprotect(base+page, page, PROT_READ|PROT_WRITE)) { munmap(base,page*3); return 0; }
    return base;
}

int main(void) {
    long queried = sysconf(_SC_PAGESIZE);
    if (queried < 32) { return 90; }
    size_t page = (size_t)queried;
    char *a = region(page), *b = region(page);
    if (!a || !b) { return 91; }
    static const struct { size_t n; int (*equal)(const void *, const void *); } comparisons[] = {
        {2,eq_2},{3,eq_3},{7,eq_7},{8,eq_8},{9,eq_9},{15,eq_15},{16,eq_16}
    };
    for (size_t k = 0; k < sizeof(comparisons)/sizeof(comparisons[0]); ++k) {
        size_t n = comparisons[k].n;
        for (unsigned edge = 0; edge < 2; ++edge) {
            char *p = a + (edge ? page*2-n : page), *q = b + (edge ? page*2-n : page);
            for (size_t mismatch = 0; mismatch <= n; ++mismatch) {
                for (size_t j = 0; j < n; ++j) { p[j] = q[j] = (char)(j*19+7); }
                if (mismatch < n) { q[mismatch] ^= 1; }
                if (comparisons[k].equal(p,q) != (mismatch == n)) { return 1; }
            }
        }
    }
    static const struct {
        long (*copy)(char *,const char *,int);
        size_t n;
        long result;
        unsigned char bytes[16];
    } copies[] = {
        {copy_string,4,0,{97,98,99,0}},
        {copy_string_end,4,3,{97,98,99,0}},
        {copy_padded,16,0,{97,98,99,0}},
        {copy_padded_end,16,3,{97,98,99,0}},
        {copy_memory_end,16,16,{1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16}},
        {format_literal,6,5,{104,101,108,108,111,0}},
        {format_bounded,4,5,{104,101,108,0}},
        {format_character,2,1,{255,0}},
        {format_character_one,1,1,{0}},
        {format_zero,0,5,{0}}
    };
    for (size_t k = 0; k < sizeof(copies)/sizeof(copies[0]); ++k) {
        size_t n = copies[k].n;
        for (unsigned edge = 0; edge < 2; ++edge) {
            size_t offset = edge ? page*2-n : page;
            char *p = a+offset, *q = b+page*2-16;
            for (size_t j = 0; j < page; ++j) { a[page+j] = (char)165; b[page+j] = (char)165; }
            for (size_t j = 0; j < 16; ++j) { q[j] = (char)(j+1); }
            if (copies[k].copy(p,q,255) != copies[k].result) { return 2; }
            for (size_t j = 0; j < page; ++j) {
                size_t position = page+j;
                unsigned expected = position >= offset && position < offset+n ? copies[k].bytes[position-offset] : 165;
                if ((unsigned char)a[position] != expected) { return 3; }
                expected = j >= page-16 ? (unsigned)(j-(page-16)+1) : 165;
                if ((unsigned char)b[position] != expected) { return 4; }
            }
        }
    }
    char *p = a+page*2-1;
    *p = 0;
    if (!empty_length_at_end(p) || !search_one_at_end(p,256) || search_one_at_end(p,255)) { return 5; }
    *p = (char)255;
    if (!search_one_at_end(p,-1) || search_one_at_end(p,0)) { return 6; }
    if (munmap(a,page*3) || munmap(b,page*3)) { return 92; }
    return 0;
}
