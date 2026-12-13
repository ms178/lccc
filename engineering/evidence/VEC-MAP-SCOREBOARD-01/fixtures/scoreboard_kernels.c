/*
 * VEC-MAP-SCOREBOARD-01 reconstructed native benchmark kernels.
 *
 * Keep each historical shape as a separate externally-visible symbol.  The
 * driver is compiled in another translation unit (without LTO), so neither
 * compiler can fold repeated calls into one call or hoist a kernel across the
 * timed call loop.
 */
#define N_SCORE 8192
#define N_KSEL 4096
#define N_KCOND_C 65536
#define N_KCOND_DYN 4096
#define N_KCOND_ODD 8193

float abs_src[N_SCORE], abs_dst[N_SCORE];
float sel_cond[N_SCORE], sel_true[N_SCORE], sel_false[N_SCORE], sel_dst[N_SCORE];
float ch_a[N_KSEL], ch_b[N_KSEL], ch_x[N_KSEL], ch_y[N_KSEL], ch_z[N_KSEL], ch_dst[N_KSEL];
float old_cond[N_SCORE], old_value[N_SCORE], old_dst[N_SCORE];
float cond_c[N_KCOND_C], value_c[N_KCOND_C], dst_c[N_KCOND_C];
float cond_dyn[N_KCOND_DYN], value_dyn[N_KCOND_DYN], dst_dyn[N_KCOND_DYN];
float guard_dyn_b[N_KCOND_DYN], guard_dyn_c[N_KCOND_DYN];
float cond_odd[N_KCOND_ODD], value_odd[N_KCOND_ODD], dst_odd[N_KCOND_ODD];

__attribute__((noinline)) void bench_abs_ternary(int unused_trip)
{
    (void)unused_trip;
    for (int i = 0; i < N_SCORE; ++i)
        abs_dst[i] = abs_src[i] > 0.0f ? abs_src[i] : -abs_src[i];
}

/* Original select-of-load: the conditional selects a pointer/load arm.
 * This parameter form is also the exact `k_param` shape pinned by
 * check_map_select_codegen.sh; keeping the source and trip runtime exercises
 * the guarded/masked two-arm load path instead of a global-only fast path. */
__attribute__((noinline)) void bench_select_of_load(const float *cond,
                                                     const float *on_true,
                                                     const float *on_false,
                                                     float *out, int trip)
{
    for (int i = 0; i < trip; ++i)
        out[i] = cond[i] < 0.0f ? on_true[i] : on_false[i];
}

/* Fused ksel_ch: the same pointer signature and nested ordered compares as
 * `ksel_ch` in map_select_semantics.c. */
__attribute__((noinline)) void bench_ksel_ch(const float *a, const float *b,
                                              const float *x, const float *y,
                                              const float *z, float *out,
                                              int trip)
{
    for (int i = 0; i < trip; ++i)
        out[i] = a[i] < b[i] ? (a[i] > 0.0f ? x[i] : y[i]) : z[i];
}

/* Original fixed-trip conditional-store fixture (8192 elements). */
__attribute__((noinline)) void bench_conditional_store(int unused_trip)
{
    (void)unused_trip;
    for (int i = 0; i < N_SCORE; ++i)
        if (old_cond[i] > 0.0f)
            old_dst[i] = old_value[i];
}

/* Fused constant-trip guarded store (65536 elements). */
__attribute__((noinline)) void bench_kcond_constant(int unused_trip)
{
    (void)unused_trip;
    for (int i = 0; i < N_KCOND_C; ++i)
        if (cond_c[i] > 0.0f)
            dst_c[i] = value_c[i];
}

/* Fused dynamic-trip guarded store (runtime trip, 4096-element backing). */
__attribute__((noinline)) void bench_kcond_dynamic(int trip)
{
    for (int i = 0; i < trip; ++i)
        if (cond_dyn[i] > 0.0f)
            dst_dyn[i] = value_dyn[i];
}

/* Expanded guarded-map paths: the second and third condition loads are
 * evaluated only on their short-circuit paths in scalar C. The vectorizer
 * must path-mask those loads, then preserve the exact same result and tail. */
__attribute__((noinline)) void bench_kcond_dynamic_and(int trip)
{
    for (int i = 0; i < trip; ++i)
        if (cond_dyn[i] > 0.0f && guard_dyn_b[i] < 0.0f)
            dst_dyn[i] = value_dyn[i];
}

__attribute__((noinline)) void bench_kcond_dynamic_or(int trip)
{
    for (int i = 0; i < trip; ++i)
        if (cond_dyn[i] > 0.0f || guard_dyn_b[i] < 0.0f)
            dst_dyn[i] = value_dyn[i];
}

__attribute__((noinline)) void bench_kcond_dynamic_mixed(int trip)
{
    for (int i = 0; i < trip; ++i)
        if (cond_dyn[i] > 0.0f &&
            (guard_dyn_b[i] > 0.0f || guard_dyn_c[i] < 0.0f))
            dst_dyn[i] = value_dyn[i];
}

/* 8193 is deliberately not divisible by the AVX2 F32 width. */
__attribute__((noinline)) void bench_kcond_odd(int unused_trip)
{
    (void)unused_trip;
    for (int i = 0; i < N_KCOND_ODD; ++i)
        if (cond_odd[i] > 0.0f)
            dst_odd[i] = value_odd[i];
}
