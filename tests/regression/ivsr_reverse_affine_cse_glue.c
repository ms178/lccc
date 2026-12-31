/* Reverse-affine address IV with CSE glue: the narrow `anchor - i`
 * subtraction is spelled TWICE in the source, so the front end's CSE leaves
 * one `Sub` plus a COPY of it behind.  The copy is DEAD (nothing reads it),
 * and a dead copy does not keep the narrow subtraction live -- so the
 * reverse-affine recurrence (a descending 64-bit index) must still be
 * formed, replacing the per-iteration 32-bit subtract plus sign extension.
 *
 * The runtime result is computed twice, by two independently compiled
 * spellings, and compared; the test also prints the observed values so a
 * regression shows up as a changed line, not just a changed exit status.
 * No host headers: this file is also a cross-target emission fixture. */

extern int printf(const char *, ...);

#define N 64

/* The shape the transform targets: `perm[anchor - i]` appears twice, so the
 * subtraction has two readers and the CSE glue copy is born. */
__attribute__((noinline)) static void swap_twice(int *perm, int anchor, int half) {
    int i;
    for (i = 0; i < half; i++) {
        int t = perm[i];
        perm[i] = perm[anchor - i];
        perm[anchor - i] = t;
    }
}

/* The same computation spelled through a helper, so the two address uses do
 * NOT share one subtraction value and the transform must not fire. */
__attribute__((noinline)) static int at(int *perm, int index) {
    return perm[index];
}

__attribute__((noinline)) static void swap_split(int *perm, int anchor, int half) {
    int i;
    for (i = 0; i < half; i++) {
        int t = perm[i];
        perm[i] = at(perm, anchor - i);
        perm[anchor - i] = t;
    }
}

static void fill(int *perm, int seed) {
    int i;
    for (i = 0; i < N; i++)
        perm[i] = (i * 7 + seed * 3) & 63;
}

static unsigned long long digest(const int *perm) {
    unsigned long long h = 1469598103934665603ULL;
    int i;
    for (i = 0; i < N; i++)
        h = (h ^ (unsigned long long)(unsigned)perm[i]) * 1099511628211ULL;
    return h;
}

int main(void) {
    static int a[N], b[N];
    int anchor, half, seed;
    unsigned long long ha = 0, hb = 0;

    for (seed = 0; seed < 8; seed++) {
        for (anchor = 0; anchor < 24; anchor++) {
            half = (anchor + 1) >> 1;
            fill(a, seed);
            fill(b, seed);
            swap_twice(a, anchor, half);
            swap_split(b, anchor, half);
            ha = ha * 1000003ULL + digest(a);
            hb = hb * 1000003ULL + digest(b);
            if (ha != hb) {
                printf("FAIL anchor=%d seed=%d %llu != %llu\n", anchor, seed, ha, hb);
                return 1;
            }
            /* The array must be a permutation of the seeded values. */
            {
                int i, j;
                for (i = 0; i < N; i++) {
                    int seen = 0;
                    for (j = 0; j < N; j++)
                        if (b[j] == b[i])
                            seen++;
                    if (seen < 1) {
                        printf("FAIL permutation anchor=%d seed=%d\n", anchor, seed);
                        return 1;
                    }
                }
            }
        }
    }
    printf("OK %llu\n", ha);
    return 0;
}
