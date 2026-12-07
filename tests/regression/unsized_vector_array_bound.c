/*
 * Unsized arrays of vectors, `V a[] = init` (C11 6.7.9p22).
 *
 * The bound used to stay at the incomplete-array placeholder (256 elements)
 * for every vector element type, so sizeof(a) was 8192 bytes for a three
 * element initializer, and the extra elements were zero. GCC counts vector
 * lanes as scalar subobjects: a flat list fills one element per `lanes`
 * items, and a braced item is one whole element. Each count below is
 * checked against GCC 16.2 by printing both the element count and every lane.
 */
#include <stdio.h>

typedef int v4si __attribute__((vector_size(16)));
typedef int v8si __attribute__((vector_size(32)));
typedef float v4sf __attribute__((vector_size(16)));

static const v8si wide[] = {{1, 1, 1, 1, 1, 1, 1, 1}, {2, 2, 2, 2, 2, 2, 2, 2}};
v4si braced[] = {{1, 2, 3, 4}, {5, 6, 7, 8}};
v4si flat[] = {1, 2, 3, 4, 5, 6, 7, 8};
v4si mixed[] = {{1, 2}, {3}, {4, 5, 6, 7}};
v4si partial[] = {1, 2, 3, 4, 5, 6, 7, 8, 9};
v4si indexed[] = {[3] = {9, 9, 9, 9}, [1] = {7}};
v4sf float_flat[] = {1.5f, 2.5f, 3.5f, 4.5f, 5.5f};

static void dump_v4si(const char *tag, const v4si *a, unsigned n) {
    printf("%s n=%u", tag, n);
    for (unsigned i = 0; i < n; i++)
        for (int j = 0; j < 4; j++)
            printf(" %d", a[i][j]);
    printf("\n");
}

int main(void) {
    printf("wide n=%zu bytes=%zu\n", sizeof wide / sizeof wide[0], sizeof wide);
    dump_v4si("braced", braced, sizeof braced / sizeof braced[0]);
    dump_v4si("flat", flat, sizeof flat / sizeof flat[0]);
    dump_v4si("mixed", mixed, sizeof mixed / sizeof mixed[0]);
    dump_v4si("partial", partial, sizeof partial / sizeof partial[0]);
    dump_v4si("indexed", indexed, sizeof indexed / sizeof indexed[0]);
    printf("float_flat n=%zu\n", sizeof float_flat / sizeof float_flat[0]);
    for (unsigned i = 0; i < 4 * (sizeof float_flat / sizeof float_flat[0]); i++)
        printf(" %g", (double)float_flat[i / 4][i % 4]);
    printf("\n");

    /* A block-scope array takes the same bound. */
    const v4si local[] = {{10, 11, 12, 13}, 14, 15, 16, 17, 18};
    printf("local n=%zu\n", sizeof local / sizeof local[0]);
    dump_v4si("local", local, sizeof local / sizeof local[0]);
    return 0;
}
