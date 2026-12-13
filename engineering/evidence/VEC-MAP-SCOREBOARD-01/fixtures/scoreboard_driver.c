#define _POSIX_C_SOURCE 200809L
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define N_SCORE 8192
#define N_KSEL 4096
#define N_KCOND_C 65536
#define N_KCOND_DYN 4096
#define N_KCOND_ODD 8193

extern float abs_src[N_SCORE], abs_dst[N_SCORE];
extern float sel_cond[N_SCORE], sel_true[N_SCORE], sel_false[N_SCORE], sel_dst[N_SCORE];
extern float ch_a[N_KSEL], ch_b[N_KSEL], ch_x[N_KSEL], ch_y[N_KSEL], ch_z[N_KSEL], ch_dst[N_KSEL];
extern float old_cond[N_SCORE], old_value[N_SCORE], old_dst[N_SCORE];
extern float cond_c[N_KCOND_C], value_c[N_KCOND_C], dst_c[N_KCOND_C];
extern float cond_dyn[N_KCOND_DYN], value_dyn[N_KCOND_DYN], dst_dyn[N_KCOND_DYN];
extern float guard_dyn_b[N_KCOND_DYN], guard_dyn_c[N_KCOND_DYN];
extern float cond_odd[N_KCOND_ODD], value_odd[N_KCOND_ODD], dst_odd[N_KCOND_ODD];

extern void bench_abs_ternary(int);
extern void bench_select_of_load(const float *, const float *, const float *, float *, int);
extern void bench_ksel_ch(const float *, const float *, const float *, const float *,
                          const float *, float *, int);
extern void bench_conditional_store(int);
extern void bench_kcond_constant(int);
extern void bench_kcond_dynamic(int);
extern void bench_kcond_dynamic_and(int);
extern void bench_kcond_dynamic_or(int);
extern void bench_kcond_dynamic_mixed(int);
extern void bench_kcond_odd(int);

typedef void (*kernel_fn)(int);

/* The measurement table uses a uniform dispatcher signature.  These
 * noinline adapters keep the pointer-parameter kernels in a separate TU and
 * preserve their exact alias/masked-load codegen contract. */
__attribute__((noinline)) static void call_select_of_load(int trip)
{
    bench_select_of_load(sel_cond, sel_true, sel_false, sel_dst, trip);
}

__attribute__((noinline)) static void call_ksel_ch(int trip)
{
    bench_ksel_ch(ch_a, ch_b, ch_x, ch_y, ch_z, ch_dst, trip);
}

struct case_def {
    const char *name;
    kernel_fn fn;
    int trip;
    int output_len;
    float *output;
};

static struct case_def cases[] = {
    {"abs_ternary", bench_abs_ternary, N_SCORE, N_SCORE, abs_dst},
    {"select_of_load", call_select_of_load, N_SCORE, N_SCORE, sel_dst},
    {"ksel_ch", call_ksel_ch, N_KSEL, N_KSEL, ch_dst},
    {"conditional_store", bench_conditional_store, N_SCORE, N_SCORE, old_dst},
    {"kcond_constant", bench_kcond_constant, N_KCOND_C, N_KCOND_C, dst_c},
    {"kcond_dynamic", bench_kcond_dynamic, N_KCOND_DYN, N_KCOND_DYN, dst_dyn},
    {"kcond_dynamic_and", bench_kcond_dynamic_and, N_KCOND_DYN, N_KCOND_DYN, dst_dyn},
    {"kcond_dynamic_or", bench_kcond_dynamic_or, N_KCOND_DYN, N_KCOND_DYN, dst_dyn},
    {"kcond_dynamic_mixed", bench_kcond_dynamic_mixed, N_KCOND_DYN, N_KCOND_DYN, dst_dyn},
    {"kcond_odd", bench_kcond_odd, N_KCOND_ODD, N_KCOND_ODD, dst_odd},
};

static uint64_t rng_state;
static uint32_t next_u32(void)
{
    uint64_t z = (rng_state += UINT64_C(0x9e3779b97f4a7c15));
    z = (z ^ (z >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)) * UINT64_C(0x94d049bb133111eb);
    z ^= z >> 31;
    return (uint32_t)(z >> 32);
}

static float next_float(void)
{
    int v = (int)(next_u32() % 2001u) - 1000;
    return (float)v * (1.0f / 128.0f);
}

static uint32_t fbits(float f)
{
    uint32_t u;
    memcpy(&u, &f, sizeof u);
    return u;
}

static uint64_t hash_floats(const float *p, int n)
{
    uint64_t h = UINT64_C(14695981039346656037);
    for (int i = 0; i < n; ++i) {
        h ^= (uint64_t)fbits(p[i]);
        h *= UINT64_C(1099511628211);
    }
    return h;
}

static void init_arrays(uint64_t seed)
{
    rng_state = seed;
    for (int i = 0; i < N_SCORE; ++i) {
        abs_src[i] = next_float();
        sel_cond[i] = next_float();
        sel_true[i] = next_float();
        sel_false[i] = next_float();
        old_cond[i] = next_float();
        old_value[i] = next_float();
        old_dst[i] = next_float();
    }
    for (int i = 0; i < N_KSEL; ++i) {
        ch_a[i] = next_float();
        ch_b[i] = next_float();
        ch_x[i] = next_float();
        ch_y[i] = next_float();
        ch_z[i] = next_float();
    }
    for (int i = 0; i < N_KCOND_C; ++i) {
        cond_c[i] = next_float();
        value_c[i] = next_float();
        dst_c[i] = next_float();
    }
    for (int i = 0; i < N_KCOND_DYN; ++i) {
        cond_dyn[i] = next_float();
        value_dyn[i] = next_float();
        dst_dyn[i] = next_float();
    }
    for (int i = 0; i < N_KCOND_DYN; ++i) {
        guard_dyn_b[i] = next_float();
        guard_dyn_c[i] = next_float();
    }
    for (int i = 0; i < N_KCOND_ODD; ++i) {
        cond_odd[i] = next_float();
        value_odd[i] = next_float();
        dst_odd[i] = next_float();
    }
}

static void reference(struct case_def *c, float *out)
{
    switch ((size_t)(c - cases)) {
    case 0:
        for (int i = 0; i < N_SCORE; ++i)
            out[i] = abs_src[i] > 0.0f ? abs_src[i] : -abs_src[i];
        break;
    case 1:
        for (int i = 0; i < N_SCORE; ++i)
            out[i] = sel_cond[i] < 0.0f ? sel_true[i] : sel_false[i];
        break;
    case 2:
        for (int i = 0; i < N_KSEL; ++i)
            out[i] = ch_a[i] < ch_b[i]
                         ? (ch_a[i] > 0.0f ? ch_x[i] : ch_y[i])
                         : ch_z[i];
        break;
    case 3:
        memcpy(out, old_dst, sizeof old_dst);
        for (int i = 0; i < N_SCORE; ++i)
            if (old_cond[i] > 0.0f)
                out[i] = old_value[i];
        break;
    case 4:
        memcpy(out, dst_c, sizeof dst_c);
        for (int i = 0; i < N_KCOND_C; ++i)
            if (cond_c[i] > 0.0f)
                out[i] = value_c[i];
        break;
    case 5:
        memcpy(out, dst_dyn, sizeof dst_dyn);
        for (int i = 0; i < c->trip; ++i)
            if (cond_dyn[i] > 0.0f)
                out[i] = value_dyn[i];
        break;
    case 6:
        memcpy(out, dst_dyn, sizeof dst_dyn);
        for (int i = 0; i < c->trip; ++i)
            if (cond_dyn[i] > 0.0f && guard_dyn_b[i] < 0.0f)
                out[i] = value_dyn[i];
        break;
    case 7:
        memcpy(out, dst_dyn, sizeof dst_dyn);
        for (int i = 0; i < c->trip; ++i)
            if (cond_dyn[i] > 0.0f || guard_dyn_b[i] < 0.0f)
                out[i] = value_dyn[i];
        break;
    case 8:
        memcpy(out, dst_dyn, sizeof dst_dyn);
        for (int i = 0; i < c->trip; ++i)
            if (cond_dyn[i] > 0.0f &&
                (guard_dyn_b[i] > 0.0f || guard_dyn_c[i] < 0.0f))
                out[i] = value_dyn[i];
        break;
    case 9:
        memcpy(out, dst_odd, sizeof dst_odd);
        for (int i = 0; i < N_KCOND_ODD; ++i)
            if (cond_odd[i] > 0.0f)
                out[i] = value_odd[i];
        break;
    default:
        abort();
    }
}

static int same_bits(const float *a, const float *b, int n)
{
    for (int i = 0; i < n; ++i)
        if (fbits(a[i]) != fbits(b[i]))
            return 0;
    return 1;
}

static int find_case(const char *name)
{
    for (size_t i = 0; i < sizeof cases / sizeof cases[0]; ++i)
        if (strcmp(cases[i].name, name) == 0)
            return (int)i;
    return -1;
}

static uint64_t now_ns(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &ts) != 0) {
        perror("clock_gettime");
        exit(2);
    }
    return (uint64_t)ts.tv_sec * UINT64_C(1000000000) + (uint64_t)ts.tv_nsec;
}

static void usage(const char *argv0)
{
    fprintf(stderr, "usage: %s check NAME SEED | bench NAME SEED REPS\n", argv0);
}

int main(int argc, char **argv)
{
    if (argc < 4) {
        usage(argv[0]);
        return 2;
    }
    int ci = find_case(argv[2]);
    if (ci < 0) {
        fprintf(stderr, "unknown kernel: %s\n", argv[2]);
        return 2;
    }
    struct case_def *c = &cases[ci];
    char *end = NULL;
    uint64_t seed = strtoull(argv[3], &end, 0);
    if (!end || *end) {
        fprintf(stderr, "invalid seed: %s\n", argv[3]);
        return 2;
    }
    int is_bench = strcmp(argv[1], "bench") == 0;
    if (!is_bench && strcmp(argv[1], "check") != 0) {
        usage(argv[0]);
        return 2;
    }
    uint64_t reps = 0;
    if (is_bench) {
        if (argc != 5) {
            usage(argv[0]);
            return 2;
        }
        reps = strtoull(argv[4], &end, 0);
        if (!end || *end || reps == 0) {
            fprintf(stderr, "invalid repetitions: %s\n", argv[4]);
            return 2;
        }
    }

    float *want = malloc((size_t)c->output_len * sizeof *want);
    if (!want) {
        perror("malloc");
        return 2;
    }
    init_arrays(seed);
    reference(c, want);
    c->fn(c->trip);
    if (!same_bits(c->output, want, c->output_len)) {
        for (int i = 0; i < c->output_len; ++i) {
            if (fbits(c->output[i]) != fbits(want[i])) {
                fprintf(stderr, "mismatch %s[%d]: got %08" PRIx32 " expected %08" PRIx32 "\n",
                        c->name, i, fbits(c->output[i]), fbits(want[i]));
                break;
            }
        }
        free(want);
        return 1;
    }
    uint64_t checksum = hash_floats(c->output, c->output_len);
    if (!is_bench) {
        printf("RESULT %s seed=%" PRIu64 " trip=%d hash=%016" PRIx64 "\n",
               c->name, seed, c->trip, checksum);
        free(want);
        return 0;
    }

    /* Reset after the untimed exact-output check. */
    init_arrays(seed);
    for (int i = 0; i < 5; ++i)
        c->fn(c->trip);
    uint64_t start = now_ns();
    for (uint64_t i = 0; i < reps; ++i)
        c->fn(c->trip);
    uint64_t elapsed = now_ns() - start;
    checksum = hash_floats(c->output, c->output_len);
    printf("RESULT %s seed=%" PRIu64 " trip=%d hash=%016" PRIx64 "\n",
           c->name, seed, c->trip, checksum);
    printf("BENCH elapsed_ns=%" PRIu64 " reps=%" PRIu64 " ns_per_call=%.3f\n",
           elapsed, reps, (double)elapsed / (double)reps);
    free(want);
    return 0;
}
