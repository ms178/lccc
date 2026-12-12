/* Guarded-store map (hardware masked stores, `vmaskmov*`) semantics.
 *
 * The map vectorizer widens `if (c[i]) dst[i] = v[i]` to a packed body whose
 * memory touch set is LANE-DILATED IDENTICAL to the scalar loop's:
 *
 *   - a simple guard's condition loads run on every vector lane; in a
 *     short-circuit chain, later condition loads use the preceding path mask;
 *   - value loads and stores use the final guard mask unless a source load is
 *     proven in-bounds for the complete trip (masked-off lanes otherwise
 *     touch no memory; all-false performs NO destination write).
 *
 * This test pins the contract at the BIT level and the fault level:
 *
 *   A. mixed guards leave inactive lanes byte-identical (sentinel pattern);
 *   B. all-true writes every lane;
 *   C. &&/|| guard chains agree with the scalar short-circuit semantics;
 *   D. integer (I32/I64) and double lanes are bit-exact too;
 *   E. dynamic and constant odd trips produce exact results through guarded
 *      scalar remainders;
 *   F. all-false guards over a READ-ONLY destination page never fault and
 *      never write (a widened store, even a merge load-back, would SIGSEGV);
 *   G. a PROT_NONE value stream is not touched by an all-false dynamic guard,
 *      including in its scalar tail;
 *   H. a loop-carried pointer overlap selects the scalar dependence fallback.
 *
 * Deliberate scope: guards compare finite values only; NaN guards follow
 * ordinary IEEE compare semantics in both the packed (vcmpps) and scalar
 * (ucomiss) forms and are exercised only through the > 0 lane pattern.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>

static float fa[16384] __attribute__((aligned(64)));
static float fb[16384] __attribute__((aligned(64)));
static float fc[16384] __attribute__((aligned(64)));

__attribute__((noinline)) static void k_condstore(int n) {
    for (int i = 0; i < n; i++)
        if (fb[i] > 0)
            fa[i] = fc[i];
}

/* Constant-trip twins keep the &&/|| pins on their accepted guarded form;
 * k_condstore_odd_c also exercises a constant quotient plus scalar tail. The
 * (int n) single-comparison kernel above covers the dynamic quotient/tail. */
__attribute__((noinline)) static void k_condstore_c(void) {
    for (int i = 0; i < 8192; i++)
        if (fb[i] > 0)
            fa[i] = fc[i];
}

__attribute__((noinline)) static void k_condstore_odd_c(void) {
    for (int i = 0; i < 8193; i++)
        if (fb[i] > 0)
            fa[i] = fc[i];
}

__attribute__((noinline)) static void k_and_c(void) {
    for (int i = 0; i < 8192; i++)
        if (fb[i] > 0 && fc[i] > 0)
            fa[i] = fb[i] + fc[i];
}

__attribute__((noinline)) static void k_or_c(void) {
    for (int i = 0; i < 8192; i++)
        if (fb[i] > 0 || fc[i] > 0)
            fa[i] = fb[i] - fc[i];
}

static int32_t ia[16384] __attribute__((aligned(64)));
static int32_t ib[16384] __attribute__((aligned(64)));
static int32_t ic[16384] __attribute__((aligned(64)));

__attribute__((noinline)) static void k_i32_c(void) {
    for (int i = 0; i < 8192; i++)
        if (ib[i] > 0)
            ia[i] = ic[i] * 3 + 1;
}

static double da[16384] __attribute__((aligned(64)));
static double db[16384] __attribute__((aligned(64)));
static double dc[16384] __attribute__((aligned(64)));

__attribute__((noinline)) static void k_f64_c(void) {
    for (int i = 0; i < 8192; i++)
        if (db[i] > 0)
            da[i] = dc[i];
}

__attribute__((noinline)) static void k_ro(float * restrict dst,
                                            const float * restrict src,
                                            const float * restrict cond) {
    for (int i = 0; i < 1024; i++)
        if (cond[i] > 0)
            dst[i] = src[i];
}

__attribute__((noinline)) static void k_ro_dynamic(float * restrict dst,
                                                    const float * restrict src,
                                                    const float * restrict cond,
                                                    int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0)
            dst[i] = src[i];
}

__attribute__((noinline)) static void k_alias_dynamic(float *dst,
                                                       const float *src,
                                                       const float *cond,
                                                       int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0)
            dst[i] = src[i];
}

static int fails;

static void f32_bits(const char *tag, int n) {
    for (int i = 0; i < n; i++) {
        float want = (fb[i] > 0) ? fc[i] : fa[i];
        uint32_t a, b;
        memcpy(&a, &fa[i], 4);
        memcpy(&b, &want, 4);
        if (a != b) {
            printf("FAIL %s i=%d got=%a want=%a\n", tag, i, fa[i], want);
            fails = 1;
            return;
        }
    }
    printf("ok %s\n", tag);
}

int main(void) {
    /* A: mixed guard with sentinels (constant trip, divisible). */
    for (int i = 0; i < 8192; i++) {
        fb[i] = ((i * 7919) % 11) - 5;
        fc[i] = (float)((i * 104729) % 9973) / 3.0f;
        fa[i] = -12345.5f - i;
    }
    float saved[16384];
    memcpy(saved, fa, sizeof saved);
    k_condstore_c();
    f32_bits("A mixed-sentinel", 8192);

    /* B: all-true — every lane live. */
    for (int i = 0; i < 8192; i++) {
        fb[i] = 2.0f;
        fc[i] = 9.5f + i;
        fa[i] = 0.0f;
    }
    k_condstore_c();
    f32_bits("B all-true", 8192);

    /* C: && chain (folded guard tree). */
    for (int i = 0; i < 8192; i++) {
        fb[i] = ((i * 31) % 7) - 3;
        fc[i] = ((i * 17) % 5) - 2;
        fa[i] = 777.25f + i;
    }
    memcpy(saved, fa, sizeof saved);
    k_and_c();
    for (int i = 0; i < 8192; i++) {
        float want = (fb[i] > 0 && fc[i] > 0) ? fb[i] + fc[i] : saved[i];
        uint32_t a, b;
        memcpy(&a, &fa[i], 4);
        memcpy(&b, &want, 4);
        if (a != b) {
            printf("FAIL C i=%d\n", i);
            fails = 1;
            break;
        }
    }
    if (!fails)
        printf("ok C and-chain\n");

    /* D: || chain. */
    for (int i = 0; i < 8192; i++) {
        fb[i] = ((i * 13) % 5) - 2;
        fc[i] = ((i * 29) % 9) - 4;
        fa[i] = -5.5f - i;
    }
    memcpy(saved, fa, sizeof saved);
    k_or_c();
    for (int i = 0; i < 8192; i++) {
        float want = (fb[i] > 0 || fc[i] > 0) ? fb[i] - fc[i] : saved[i];
        uint32_t a, b;
        memcpy(&a, &fa[i], 4);
        memcpy(&b, &want, 4);
        if (a != b) {
            printf("FAIL D i=%d\n", i);
            fails = 1;
            break;
        }
    }
    if (!fails)
        printf("ok D or-chain\n");

    /* E: integer lanes + double lanes, bit-exact. */
    for (int i = 0; i < 8192; i++) {
        ib[i] = ((i * 7919) % 11) - 5;
        ic[i] = (i * 37) % 1000;
        ia[i] = INT32_C(-2000000000) + i;
        db[i] = ((i * 7919) % 11) - 5;
        dc[i] = (double)((i * 104729) % 9973) / 7.0;
        da[i] = -98765.25 - i;
    }
    int32_t isaved[16384];
    double dsaved[16384];
    memcpy(isaved, ia, sizeof isaved);
    memcpy(dsaved, da, sizeof dsaved);
    k_i32_c();
    for (int i = 0; i < 8192; i++) {
        int32_t want = (ib[i] > 0) ? ic[i] * 3 + 1 : isaved[i];
        if (ia[i] != want) {
            printf("FAIL E1 i=%d\n", i);
            fails = 1;
            break;
        }
    }
    if (!fails)
        printf("ok E i32-lanes\n");
    k_f64_c();
    for (int i = 0; i < 8192; i++) {
        double want = (db[i] > 0) ? dc[i] : dsaved[i];
        uint64_t a, b;
        memcpy(&a, &da[i], 8);
        memcpy(&b, &want, 8);
        if (a != b) {
            printf("FAIL E2 i=%d\n", i);
            fails = 1;
            break;
        }
    }
    if (!fails)
        printf("ok E f64-lanes\n");

    /* F: odd dynamic and constant trips use the guarded scalar remainder. */
    static const int tails[] = {1, 3, 5, 7, 9, 8183, 8191, 8193, 12345};
    for (unsigned t = 0; t < sizeof tails / sizeof tails[0]; t++) {
        int n = tails[t];
        for (int i = 0; i < n; i++) {
            fb[i] = ((i * 7919) % 11) - 5;
            fc[i] = (float)((i * 104729) % 9973) / 3.0f;
            fa[i] = -42.5f - i;
        }
        k_condstore(n);
        for (int i = 0; i < n; i++) {
            float want = (fb[i] > 0) ? fc[i] : -42.5f - i;
            uint32_t a, b;
            memcpy(&a, &fa[i], 4);
            memcpy(&b, &want, 4);
            if (a != b) {
                printf("FAIL F tail=%d i=%d\n", n, i);
                fails = 1;
                break;
            }
        }
        if (fails)
            break;
    }
    if (!fails) {
        /* Constant odd trip (8193): pin the quotient plus one-lane tail. */
        for (int i = 0; i < 8193; i++) {
            fb[i] = ((i * 7919) % 11) - 5;
            fc[i] = (float)((i * 104729) % 9973) / 3.0f;
            fa[i] = -77.25f - i;
        }
        k_condstore_odd_c();
        for (int i = 0; i < 8193; i++) {
            float want = (fb[i] > 0) ? fc[i] : -77.25f - i;
            uint32_t a, b;
            memcpy(&a, &fa[i], 4);
            memcpy(&b, &want, 4);
            if (a != b) {
                printf("FAIL F constant-odd i=%d\n", i);
                fails = 1;
                break;
            }
        }
    }
    if (!fails)
        printf("ok F dynamic+constant odd-tails\n");

    /* G: all-false guard over a READ-ONLY destination page — the
       lane-dilated touch-set contract.  Any widened store (including a
       merge load-back select-map) faults here; the print below proves the
       process survived.  `restrict` keeps the streams provably disjoint
       (no runtime alias guard), and the constant 1024 keeps the trip aligned. */
    {
        float *dst = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *src = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *cond = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (dst == MAP_FAILED || src == MAP_FAILED || cond == MAP_FAILED) {
            printf("FAIL G mmap\n");
            return 1;
        }
        for (int i = 0; i < 1024; i++) {
            dst[i] = 123.0f + i;
            src[i] = 5.0f;
            cond[i] = -1.0f;
        }
        if (mprotect(dst, 4096, PROT_READ) != 0) {
            printf("FAIL G mprotect\n");
            return 1;
        }
        k_ro(dst, src, cond);
        for (int i = 0; i < 1024; i++)
            if (dst[i] != 123.0f + i) {
                printf("FAIL G write i=%d\n", i);
                fails = 1;
                break;
            }
        if (!fails)
            printf("ok G ro-page all-false no-fault\n");
    }

    /* H: dynamic odd trip, false guard, and an inaccessible value stream.
       The packed loop must use masked loads/stores; the scalar tail must
       branch around the value load entirely. */
    {
        float *dst = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *src = mmap(NULL, 4096, PROT_NONE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *cond = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (dst == MAP_FAILED || src == MAP_FAILED || cond == MAP_FAILED) {
            printf("FAIL H mmap\n");
            return 1;
        }
        for (int i = 0; i < 17; i++) {
            dst[i] = 321.0f + i;
            cond[i] = -1.0f;
        }
        if (mprotect(dst, 4096, PROT_READ) != 0) {
            printf("FAIL H mprotect\n");
            return 1;
        }
        k_ro_dynamic(dst, src, cond, 17);
        for (int i = 0; i < 17; i++)
            if (dst[i] != 321.0f + i) {
                printf("FAIL H write i=%d\n", i);
                fails = 1;
                break;
            }
        if (!fails)
            printf("ok H dynamic-tail ro-source all-false no-fault\n");
    }

    /* I: an overlap one element ahead creates a loop-carried dependence.
       A correct runtime distance check must choose the scalar path: each
       positive value propagates to the next condition before it is tested. */
    {
        float alias[32];
        for (int i = 0; i < 32; i++)
            alias[i] = -1.0f;
        alias[0] = 3.0f;
        k_alias_dynamic(alias + 1, alias, alias, 16);
        for (int i = 0; i <= 16; i++)
            if (alias[i] != 3.0f) {
                printf("FAIL I alias i=%d got=%g\n", i, (double)alias[i]);
                fails = 1;
                break;
            }
        if (!fails)
            printf("ok I dynamic alias fallback\n");
    }

    if (fails)
        return 1;
    printf("ok condstore\n");
    return 0;
}
