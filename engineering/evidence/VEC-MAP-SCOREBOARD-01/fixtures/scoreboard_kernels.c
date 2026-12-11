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

float abs_src[N_SCORE], abs_dst[N_SCORE];
float sel_cond[N_SCORE], sel_true[N_SCORE], sel_false[N_SCORE], sel_dst[N_SCORE];
float ch_a[N_KSEL], ch_b[N_KSEL], ch_x[N_KSEL], ch_y[N_KSEL], ch_z[N_KSEL], ch_dst[N_KSEL];
float old_cond[N_SCORE], old_value[N_SCORE], old_dst[N_SCORE];
float cond_c[N_KCOND_C], value_c[N_KCOND_C], dst_c[N_KCOND_C];
float cond_dyn[N_KCOND_DYN], value_dyn[N_KCOND_DYN], dst_dyn[N_KCOND_DYN];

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
