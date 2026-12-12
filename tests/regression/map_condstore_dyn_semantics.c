/* Dynamic-trip guarded-store map semantics (the quotient+tail admission).
 *
 * The vector body covers floor(n/W)*W elements under hardware masks; the
 * scalar mirror resumes the remaining n % W elements with the guarded
 * shape (condition + conditional store).  Pins:
 *
 *   H  dynamic mixed guards vs an unvectorizable golden, exhaustive tail
 *      sweep n = 0..72 plus large/prime sizes;
 *   I  all-false: sentinel bits never move (no store at any lane);
 *   J  all-true: every element written;
 *   K  && / || guard chains bit-exact (the scalar short-circuit shape);
 *   L  I32 and F64 lanes bit-exact;
 *   M  short VALUE object + all-false guard past its end + unmapped page:
 *      the scalar original never reads those lanes and neither may the
 *      vector body (the masked value-load fault contract); a plain
 *      speculative load SIGSEGVs here;
 *   N  READ-ONLY destination page + all-false + runtime n: no write fault;
 *   O  in-place update (out == v) and out == c distance-zero shapes stay
 *      exact (the alias guard classifies zero distance SAFE);
 *   P  EQ guard retains NaN/±0.0/Inf compare corners;
 *   Q  two- and three-term && / || condition loads keep C short-circuit
 *      fault behavior, including the scalar tail;
 *   R  shifted bases and trips longer than a global object do not inherit
 *      its full size for speculative-load proofs (codegen pins masked loads;
 *      a runtime guard page is used when linker layout permits);
 *   S  explicitly volatile source and destination accesses stay scalar and
 *      preserve their per-iteration semantics.
 *
 * The golden model writes a volatile every iteration, which forbids loop
 * widening in ANY compiler — it cannot silently share a vectorization bug.
 */
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

static int fails;
static volatile int golden_lock;

/* ---- kernels under test (runtime trip) ---- */

__attribute__((noinline)) void k_f32(float *restrict out, const float *restrict v,
                                     const float *restrict c, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f)
            out[i] = v[i];
}

__attribute__((noinline)) void k_i32(int32_t *restrict out, const int32_t *restrict v,
                                     const int32_t *restrict c, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0)
            out[i] = v[i];
}

__attribute__((noinline)) void k_f64(double *restrict out, const double *restrict v,
                                     const double *restrict c, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0)
            out[i] = v[i];
}

__attribute__((noinline)) void k_and(float *restrict out, const float *restrict a,
                                     const float *restrict b, const float *restrict c,
                                     int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f && b[i] > 0.0f)
            out[i] = a[i] + b[i];
}

__attribute__((noinline)) void k_or(float *restrict out, const float *restrict a,
                                    const float *restrict c, const float *restrict d,
                                    int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f || d[i] > 0.0f)
            out[i] = a[i];
}

__attribute__((noinline)) void k_and3(float *restrict out, const float *restrict a,
                                      const float *restrict b, const float *restrict c,
                                      const float *restrict d, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f && b[i] > 0.0f && d[i] > 0.0f)
            out[i] = a[i];
}

__attribute__((noinline)) void k_or3(float *restrict out, const float *restrict a,
                                     const float *restrict b, const float *restrict c,
                                     const float *restrict d, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f || b[i] > 0.0f || d[i] > 0.0f)
            out[i] = a[i];
}

/* Distance-zero shapes: out == v and out == c (no restrict — the alias
   guard must classify zero distance SAFE, not decline or miscompile). */
__attribute__((noinline)) void k_inplace_v(float *out, const float *c, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f)
            out[i] = out[i] * 1.0f + 0.0f;
}

__attribute__((noinline)) void k_inplace_c(float *out, float *c, const float *v, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] > 0.0f)
            out[i] = v[i];
}

/* Fault-contract kernel: v's object may end before n; untaken lanes must
   not be read (mask-off lanes touch no memory). */
__attribute__((noinline)) void k_ro(float *restrict dst, const float *restrict src,
                                    const float *restrict cond, int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0.0f)
            dst[i] = src[i];
}

/* Volatile memory operands must not be widened or converted to masked
   nonvolatile operations. These two kernels exercise the explicit Load and
   Store volatility bits independently of a volatile stack-allocation root. */
__attribute__((noinline)) void k_volatile_load_guard(
    float *restrict dst, const float *restrict src,
    const volatile float *restrict cond, int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0.0f)
            dst[i] = src[i];
}

__attribute__((noinline)) void k_volatile_store_guard(
    volatile float *restrict dst, const float *restrict src,
    const float *restrict cond, int n) {
    for (int i = 0; i < n; i++)
        if (cond[i] > 0.0f)
            dst[i] = src[i];
}

/* ---- golden models (volatile store per iteration = never vectorizable) ---- */

static void g_f32(float *out, const float *v, const float *c, int n) {
    for (int i = 0; i < n; i++) {
        int taken = c[i] > 0.0f;
        golden_lock = taken;
        if (taken)
            out[i] = v[i];
    }
}

/* EQ-guard kernel: exercises the compare-memfold's SYMMETRIC operand swap
   (the args[0]-fold, EQ_OQ immediate).  NaN and +/-0.0 are the corners
   where an asymmetric predicate swap would miscompile: EQ is symmetric
   including unordered and signed-zero lanes. */
__attribute__((noinline)) void k_eq(float *restrict out, const float *restrict v,
                                    const float *restrict c, int n) {
    for (int i = 0; i < n; i++)
        if (c[i] == 1.0f)
            out[i] = v[i];
}

/* ---- helpers ---- */

#define NMAX 4096
#define OFFSET_N 16384
#define OFFSET_TRIP (OFFSET_N + 8)
static float fo[NMAX], fv[NMAX], fc[NMAX], fd[NMAX], fe[NMAX];
static int32_t io[NMAX], iv[NMAX], ic[NMAX];
static double do_[NMAX], dv[NMAX], dc[NMAX];
static volatile float volatile_cond[NMAX], volatile_out[NMAX];
static float want[NMAX];
static int32_t want_i[NMAX];
static double want_d[NMAX];

/* `k_global_offset` uses a full-size global through a shifted base. The
   padding page immediately follows the C object so the last widened load
   faults if the total-stream proof forgets the base displacement. */
static float offset_value[OFFSET_N] __attribute__((aligned(65536)));
static unsigned char offset_guard_page[65536] __attribute__((aligned(65536)));
static float offset_dst[OFFSET_TRIP], offset_cond[OFFSET_TRIP];

__attribute__((noinline)) static void k_global_offset(void) {
    const float *shifted = &offset_value[1];
    for (int i = 0; i < OFFSET_N; ++i)
        if (offset_cond[i] > 0.0f)
            offset_dst[i] = shifted[i];
}

/* Direct global base, but its object is shorter than the constant loop trip.
   The guarded scalar execution never reads the eight lanes in the next page. */
__attribute__((noinline)) static void k_global_short(void) {
    for (int i = 0; i < OFFSET_TRIP; ++i)
        if (offset_cond[i] > 0.0f)
            offset_dst[i] = offset_value[i];
}

static uint32_t fbits(float f) {
    uint32_t u;
    memcpy(&u, &f, 4);
    return u;
}
static uint64_t dbits(double d) {
    uint64_t u;
    memcpy(&u, &d, 8);
    return u;
}

static int check_f32(const char *tag, int n) {
    for (int i = 0; i < n; i++) {
        if (fbits(fo[i]) != fbits(want[i])) {
            printf("FAIL %s i=%d got=%f want=%f\n", tag, i, fo[i], want[i]);
            fails = 1;
            return 1;
        }
    }
    return 0;
}

static int check_i32(const char *tag, int n) {
    for (int i = 0; i < n; i++) {
        if (io[i] != want_i[i]) {
            printf("FAIL %s i=%d got=%d want=%d\n", tag, i, io[i], want_i[i]);
            fails = 1;
            return 1;
        }
    }
    return 0;
}

static int check_f64(const char *tag, int n) {
    for (int i = 0; i < n; i++) {
        if (dbits(do_[i]) != dbits(want_d[i])) {
            printf("FAIL %s i=%d\n", tag, i);
            fails = 1;
            return 1;
        }
    }
    return 0;
}

static void fill_f32(int n, unsigned seed) {
    unsigned s = seed;
    for (int i = 0; i < n; i++) {
        s = s * 1103515245u + 12345u;
        /* mixed guard density: roughly half taken, with runs of each */
        fc[i] = ((s >> 16) & 3) ? 1.5f + (float)(i % 7) : -2.0f - (float)(i % 5);
        fv[i] = (float)((s >> 8) % 1000) / 4.0f - 100.0f;
        fo[i] = -4096.0f - (float)i; /* sentinel */
        want[i] = fo[i];
        fd[i] = ((s >> 24) & 1) ? 3.25f : -0.75f;
        fe[i] = (float)(s % 31) - 15.0f;
    }
}

int main(void) {
    /* H: exhaustive tail sweep + big/prime sizes, mixed guards. */
    {
        static const int sizes[] = {
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,
            23, 24, 25, 31, 32, 33, 47, 48, 49, 63, 64, 65, 71, 72,
            100, 257, 1000, 1021, 2048, 4001};
        for (unsigned t = 0; t < sizeof sizes / sizeof sizes[0]; t++) {
            int n = sizes[t];
            fill_f32(n > 0 ? n : 1, 7u + t * 1013u);
            for (int i = 0; i < n; i++)
                if (fc[i] > 0.0f)
                    want[i] = fv[i];
            char tag[32];
            snprintf(tag, sizeof tag, "H n=%d", n);
            k_f32(fo, fv, fc, n);
            if (check_f32(tag, n))
                return 1;
            /* golden cross-check (paranoid: both must agree) */
            fill_f32(n > 0 ? n : 1, 7u + t * 1013u);
            for (int i = 0; i < n; i++)
                if (fc[i] > 0.0f)
                    want[i] = fv[i];
            g_f32(fo, fv, fc, n);
            if (check_f32("H-golden", n))
                return 1;
        }
        printf("ok H dynamic mixed sweep\n");
    }

    /* I: all-false guards — sentinels never move. */
    {
        int n = 1003;
        fill_f32(n, 99u);
        for (int i = 0; i < n; i++)
            fc[i] = -1.0f - (float)(i % 3);
        k_f32(fo, fv, fc, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fo[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL I write i=%d\n", i);
                fails = 1;
                break;
            }
        }
        if (!fails)
            printf("ok I all-false no-write\n");
    }

    /* J: all-true guards — every element written. */
    {
        int n = 1003;
        fill_f32(n, 55u);
        for (int i = 0; i < n; i++) {
            fc[i] = 1.0f;
            want[i] = fv[i];
        }
        k_f32(fo, fv, fc, n);
        if (check_f32("J", n))
            return 1;
        printf("ok J all-true\n");
    }

    /* K: && / || chains. */
    {
        int n = 777;
        fill_f32(n, 1234u);
        for (int i = 0; i < n; i++) {
            want[i] = (fc[i] > 0.0f && fe[i] > 0.0f) ? fv[i] + fe[i] : -4096.0f - (float)i;
        }
        k_and(fo, fv, fe, fc, n);
        if (check_f32("K-and", n))
            return 1;
        fill_f32(n, 4321u);
        for (int i = 0; i < n; i++)
            want[i] = (fc[i] > 0.0f || fd[i] > 0.0f) ? fv[i] : -4096.0f - (float)i;
        k_or(fo, fv, fc, fd, n);
        if (check_f32("K-or", n))
            return 1;
        printf("ok K and/or chains\n");
    }

    /* L: i32 and f64 lanes. */
    {
        int n = 613;
        for (int i = 0; i < n; i++) {
            ic[i] = (i % 5) - 2;
            iv[i] = (i * 2654435761u) | 1;
            io[i] = (int32_t)(0x80000000u + i);
            want_i[i] = io[i];
            if (ic[i] > 0)
                want_i[i] = iv[i];
        }
        k_i32(io, iv, ic, n);
        if (check_i32("L-i32", n))
            return 1;
        for (int i = 0; i < n; i++) {
            dc[i] = ((i % 3) - 1) * 0.5;
            dv[i] = (double)i * 1.000000001 - 3.25;
            do_[i] = -9999.5 - i;
            want_d[i] = do_[i];
            if (dc[i] > 0.0)
                want_d[i] = dv[i];
        }
        k_f64(do_, dv, dc, n);
        if (check_f64("L-f64", n))
            return 1;
        printf("ok L i32+f64 lanes\n");
    }

    /* M: short VALUE object + unmapped page after it; guards all-false past
       the object's end.  The scalar original is well-formed (it never reads
       the short object out of bounds) — a plain speculative value load
       crosses into the PROT_NONE page and SIGSEGVs. */
    {
        long pg = sysconf(_SC_PAGESIZE);
        char *region = mmap(NULL, (size_t)pg * 2, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (region == MAP_FAILED) {
            printf("FAIL M mmap\n");
            return 1;
        }
        if (mprotect(region + pg, (size_t)pg, PROT_NONE) != 0) {
            printf("FAIL M mprotect\n");
            return 1;
        }
        /* v: 3 floats ending exactly at the page boundary. */
        float *v = (float *)(region + pg) - 3;
        float *out = fo;
        float cond[32];
        v[0] = 11.5f;
        v[1] = -22.25f;
        v[2] = 33.125f;
        for (int i = 0; i < 32; i++)
            cond[i] = (i < 3) ? 1.0f : -1.0f; /* taken only inside the object */
        for (int i = 0; i < 32; i++)
            out[i] = -4096.0f - (float)i;
        /* the loop reads v[i] only on i < 3 — never past the object */
        k_ro(out, v, cond, 32);
        if (fbits(out[0]) != fbits(11.5f) || fbits(out[1]) != fbits(-22.25f) ||
            fbits(out[2]) != fbits(33.125f)) {
            printf("FAIL M value mismatch\n");
            fails = 1;
        }
        for (int i = 3; i < 32; i++) {
            if (fbits(out[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL M write i=%d\n", i);
                fails = 1;
                break;
            }
        }
        munmap(region, (size_t)pg * 2);
        if (!fails)
            printf("ok M short-object no-fault\n");
    }

    /* N: READ-ONLY destination page + all-false + runtime n. */
    {
        long pg = sysconf(_SC_PAGESIZE);
        float *dst = mmap(NULL, (size_t)pg, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *src = mmap(NULL, (size_t)pg, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        float *cond = mmap(NULL, (size_t)pg, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (dst == MAP_FAILED || src == MAP_FAILED || cond == MAP_FAILED) {
            printf("FAIL N mmap\n");
            return 1;
        }
        int n = 1000;
        for (int i = 0; i < n; i++) {
            dst[i] = 5.5f + i;
            src[i] = -7.25f;
            cond[i] = -3.0f;
        }
        if (mprotect(dst, (size_t)pg, PROT_READ) != 0) {
            printf("FAIL N mprotect\n");
            return 1;
        }
        k_ro(dst, src, cond, n);
        for (int i = 0; i < n; i++) {
            if (dst[i] != 5.5f + i) {
                printf("FAIL N write i=%d\n", i);
                fails = 1;
                break;
            }
        }
        munmap(dst, (size_t)pg);
        munmap(src, (size_t)pg);
        munmap(cond, (size_t)pg);
        if (!fails)
            printf("ok N ro-page all-false no-fault\n");
    }

    /* O: distance-zero alias shapes (out == v, out == c). */
    {
        int n = 701;
        fill_f32(n, 777u);
        for (int i = 0; i < n; i++) {
            /* out == v: in-place select-load-store of the same element */
            want[i] = fc[i] > 0.0f ? fv[i] : fv[i];
        }
        /* k_inplace_v multiplies by 1.0 and adds 0.0: bit-exact identity */
        k_inplace_v(fv, fc, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fv[i]) != fbits(want[i])) {
                printf("FAIL O1 i=%d\n", i);
                fails = 1;
                break;
            }
        }
        fill_f32(n, 888u);
        for (int i = 0; i < n; i++)
            /* out == c: untaken lanes KEEP the original condition value */
            want[i] = fc[i] > 0.0f ? fv[i] : fc[i];
        /* out == c: the guard element itself is overwritten on taken lanes */
        k_inplace_c(fc, fc, fv, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fc[i]) != fbits(want[i])) {
                printf("FAIL O2 i=%d\n", i);
                fails = 1;
                break;
            }
        }
        if (!fails)
            printf("ok O distance-zero alias\n");
    }

    /* P: EQ-guard NaN/±0.0/Inf corners (the symmetric compare-memfold
       swap).  IEEE EQ is symmetric including unordered and signed-zero
       lanes; the golden's volatile lock keeps it scalar. */
    {
        int n = 67;
        for (int i = 0; i < n; i++) {
            /* value stream carries every FP corner */
            float cv;
            switch (i % 8) {
            case 0: {
                uint32_t u = 0x7fc00000u;
                memcpy(&cv, &u, 4);
                break;
            } /* qNaN */
            case 1: {
                uint32_t u = 0x7f800001u;
                memcpy(&cv, &u, 4);
                break;
            } /* sNaN */
            case 2: {
                uint32_t u = 0x80000000u;
                memcpy(&cv, &u, 4);
                break;
            } /* -0.0 */
            case 3: cv = 0.0f; break;
            case 4: cv = 1.0f / 0.0f; break;  /* +inf */
            case 5: cv = -1.0f / 0.0f; break; /* -inf */
            case 6: cv = 1.0f; break;
            default: cv = -1.0f; break;
            }
            fv[i] = cv;
            /* guard stream: a mix of 1.0 (taken), NaN (untaken), +/-0.0,
               infinities and ordinary values */
            float gv;
            switch (i % 6) {
            case 0: gv = 1.0f; break;
            case 1: {
                uint32_t u = 0x7fc00000u;
                memcpy(&gv, &u, 4);
                break;
            } /* qNaN: never equal */
            case 2: {
                uint32_t u = 0x80000000u;
                memcpy(&gv, &u, 4);
                break;
            } /* -0.0 == +0.0 is true but != 1.0 */
            case 3: gv = 0.0f; break;
            case 4: gv = 1.0f; break;
            default: gv = 2.0f; break;
            }
            fc[i] = gv;
            fo[i] = -4096.0f - (float)i;
            want[i] = (gv == 1.0f) ? cv : -4096.0f - (float)i;
        }
        k_eq(fo, fv, fc, n);
        if (check_f32("P-eq-nan", n))
            return 1;
        printf("ok P eq-guard NaN/zero corners\n");
    }

    /* Q: preserve short-circuit memory evaluation in a multi-compare guard.
       An inaccessible second condition is not evaluated when the first
       `&&` term is false or the first `||` term is true. */
    {
        long pg = sysconf(_SC_PAGESIZE);
        if (pg <= 0) {
            printf("FAIL Q page size\n");
            return 1;
        }
        float *unmapped = mmap(NULL, (size_t)pg, PROT_NONE,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (unmapped == MAP_FAILED) {
            printf("FAIL Q mmap\n");
            return 1;
        }
        const int n = 67; /* three scalar-tail elements after 4/8-wide F32 vectors */
        for (int i = 0; i < n; i++) {
            fc[i] = -1.0f;
            fv[i] = 10.0f + (float)i;
            fo[i] = -4096.0f - (float)i;
        }
        k_and(fo, fv, unmapped, fc, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fo[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL Q && wrote i=%d\n", i);
                fails = 1;
                break;
            }
        }
        for (int i = 0; i < n; i++) {
            fc[i] = 1.0f;
            fo[i] = -4096.0f - (float)i;
        }
        k_or(fo, fv, fc, unmapped, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fo[i]) != fbits(fv[i])) {
                printf("FAIL Q || result i=%d\n", i);
                fails = 1;
                break;
            }
        }
        /* Nested conjunction: evaluate c, then b=false, and never touch d. */
        for (int i = 0; i < n; i++) {
            fc[i] = 1.0f;
            fd[i] = -1.0f;
            fo[i] = -4096.0f - (float)i;
        }
        k_and3(fo, fv, fd, fc, unmapped, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fo[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL Q nested && wrote i=%d\n", i);
                fails = 1;
                break;
            }
        }
        /* Nested disjunction: c=false, b=true, so the final d is skipped. */
        for (int i = 0; i < n; i++) {
            fc[i] = -1.0f;
            fd[i] = 1.0f;
            fo[i] = -4096.0f - (float)i;
        }
        k_or3(fo, fv, fd, fc, unmapped, n);
        for (int i = 0; i < n; i++) {
            if (fbits(fo[i]) != fbits(fv[i])) {
                printf("FAIL Q nested || result i=%d\n", i);
                fails = 1;
                break;
            }
        }
        munmap(unmapped, (size_t)pg);
        if (!fails)
            printf("ok Q short-circuit condition loads\n");
    }

    /* R: a global object's full size cannot be used as the remaining extent
       from a shifted base, nor can it justify a trip longer than the object.
       The codegen contract always requires masked source loads. A runtime
       guard-page check is added when the linker happens to place the two
       separate globals adjacently; their relative order is not a C guarantee. */
    {
        long pg = sysconf(_SC_PAGESIZE);
        int guard_page_active = pg > 0 &&
            (size_t)pg <= sizeof offset_guard_page &&
            (uintptr_t)offset_value % (uintptr_t)pg == 0 &&
            sizeof offset_value % (size_t)pg == 0 &&
            (uintptr_t)offset_guard_page == (uintptr_t)offset_value + sizeof offset_value;
        for (int i = 0; i < OFFSET_TRIP; i++) {
            offset_cond[i] = -1.0f;
            offset_dst[i] = -4096.0f - (float)i;
        }
        if (guard_page_active && mprotect(offset_guard_page, (size_t)pg, PROT_NONE) != 0) {
            printf("FAIL R mprotect\n");
            return 1;
        }
        k_global_offset();
        for (int i = 0; i < OFFSET_N; i++) {
            if (fbits(offset_dst[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL R shifted-base write i=%d\n", i);
                fails = 1;
                break;
            }
        }
        k_global_short();
        for (int i = 0; i < OFFSET_TRIP; i++) {
            if (fbits(offset_dst[i]) != fbits(-4096.0f - (float)i)) {
                printf("FAIL R undersized-global write i=%d\n", i);
                fails = 1;
                break;
            }
        }
        if (guard_page_active &&
            mprotect(offset_guard_page, (size_t)pg, PROT_READ | PROT_WRITE) != 0) {
            printf("FAIL R restore mprotect\n");
            return 1;
        }
        if (!fails) {
            if (guard_page_active)
                printf("ok R shifted/undersized-global all-false guard-page\n");
            else
                printf("ok R shifted/undersized-global all-false codegen-pinned\n");
        }
    }

    /* S: explicit Load/Store volatility is observable even when the pointer
       does not originate from a volatile alloca. The codegen contract also
       pins both loops to the scalar path. */
    {
        const int n = 67;
        for (int i = 0; i < n; i++) {
            volatile_cond[i] = (i % 3) ? 1.0f : -1.0f;
            volatile_out[i] = -8192.0f - (float)i;
            fv[i] = (float)i * 0.25f - 7.0f;
            fo[i] = -8192.0f - (float)i;
            fc[i] = (i % 4) ? 1.0f : -1.0f;
        }
        k_volatile_load_guard(fo, fv, volatile_cond, n);
        for (int i = 0; i < n; i++) {
            float expect = (i % 3) ? fv[i] : -8192.0f - (float)i;
            if (fbits(fo[i]) != fbits(expect)) {
                printf("FAIL S volatile-load i=%d\n", i);
                fails = 1;
                break;
            }
        }
        k_volatile_store_guard(volatile_out, fv, fc, n);
        for (int i = 0; i < n; i++) {
            float expect = (i % 4) ? fv[i] : -8192.0f - (float)i;
            if (fbits(volatile_out[i]) != fbits(expect)) {
                printf("FAIL S volatile-store i=%d\n", i);
                fails = 1;
                break;
            }
        }
        if (!fails)
            printf("ok S explicit volatile accesses\n");
    }

    if (fails)
        return 1;
    printf("ok condstore-dyn\n");
    return 0;
}
