/* A late hot-web steal may spill a pointer AFTER load-hazard refinement.
 * The second word load then stages its address through ecx, so the first
 * loaded word must not remain live there. Reduced from the size-3 failures
 * in memcpy_inline_window_i686_Os. PIC/non-PIC and optimization matrices are
 * also exercised by check_library_fold.py; do not disable either pass. */
#include <stdio.h>
#include <string.h>

struct triple { unsigned char b[3]; };
struct guarded { unsigned char lo[8]; struct triple v; unsigned char hi[8]; };
static struct triple global;
static int failures;

__attribute__((noinline)) void pointer_copy(struct triple *d, const struct triple *s) {
    memcpy(d, s, 3);
}
__attribute__((noinline)) void assign_copy(struct triple *d, const struct triple *s) {
    *d = *s;
}
__attribute__((noinline)) void global_copy(struct triple *d) {
    *d = global;
}

static void check(void) {
    struct guarded src, dst;
    for (int i = 0; i < 3; ++i)
        src.v.b[i] = global.b[i] = (unsigned char)(i * 13 + 3);
    void (*copies[3])(struct triple *, const struct triple *) = {
        pointer_copy, assign_copy, 0
    };
    for (int kind = 0; kind < 3; ++kind) {
        memset(&dst, 0x5a, sizeof dst);
        if (copies[kind]) copies[kind](&dst.v, &src.v);
        else global_copy(&dst.v);
        int bad = 0;
        for (int i = 0; i < 8; ++i)
            bad |= (dst.lo[i] != 0x5a) | (dst.hi[i] != 0x5a);
        bad |= memcmp(&dst.v, &src.v, 3) != 0;
        if (bad) {
            printf("FAIL kind %d\n", kind);
            ++failures;
        }
    }
}

int main(void) {
    check();
    printf("%s %d\n", failures ? "FAIL" : "OK", failures);
    return failures != 0;
}
