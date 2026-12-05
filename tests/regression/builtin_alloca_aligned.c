/* GP-18: aligned stack allocations, not a heap/libcall fallback.
 * MAX_HINT_ONLY is deliberately smaller than the runtime request: GCC says
 * it is diagnostic metadata and must not cap bytes or introduce a check.
 * SHARED_CLANG excludes the GCC-only max builtin and floating immediates. */
typedef __SIZE_TYPE__ size_type;
typedef __UINTPTR_TYPE__ pointer_bits;

#if !__has_builtin(__builtin_alloca) || !__has_builtin(__builtin_alloca_with_align)
#error missing stack allocation builtin
#endif
#ifndef SHARED_CLANG
#if !__has_builtin(__builtin_alloca_with_align_and_max)
#error missing bounded diagnostic-hint spelling
#endif
#endif
#if __has_builtin(__builtin_alloca_with_align_and_maximum)
#error invented builtin spelling
#endif

#ifdef __OPTIMIZE__
enum { optimized = 1 };
#else
enum { optimized = 0 };
#endif

static volatile unsigned int calls;
static volatile unsigned int seed = 17;

__attribute__((noinline)) static size_type requested(size_type n)
{
    ++calls;
    return n;
}

__attribute__((noinline)) static int touch(unsigned char *p, size_type n, unsigned int tag)
{
    size_type i;
    for (i = 0; i < n; ++i) p[i] = (unsigned char)(tag + i * 13);
    for (i = 0; i < n; ++i)
        if (p[i] != (unsigned char)(tag + i * 13)) return 1;
    return 0;
}

#define CHECK_ALLOC(EXPR, ALIGN) do { \
    unsigned int before = calls; \
    unsigned char *p = (unsigned char *)(EXPR); \
    if (calls != before + 1 || ((pointer_bits)p & ((ALIGN) - 1)) != 0) return 1; \
    if (touch(p, n, seed)) return 2; \
} while (0)

__attribute__((noinline)) static int run(size_type n)
{
    enum { alignment_bits = 512 };
    volatile unsigned char sentinel[64];
    size_type i;
    for (i = 0; i < sizeof(sentinel); ++i) sentinel[i] = (unsigned char)(i + 37);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 1U << 9), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 512UL), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), alignment_bits), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), sizeof(long long) * 512), 512);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 8), 1);
    CHECK_ALLOC(__builtin_alloca(requested(n)), 16);
#ifndef SHARED_CLANG
    {
        static const unsigned int context_alignment = 512;
        /* These choices differ at O0: lowering must consume sema's verdict,
         * not its more permissive ordinary constant-object cache. */
        CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                    __builtin_constant_p(context_alignment) ? 512 : 4096),
                    optimized ? 64 : 512);
#if !__OPTIMIZE__
        CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                    __builtin_constant_p(context_alignment) ? 3 : 512), 64);
#endif
        /* Aggregate initializer canonicalization may clone these expressions. */
        unsigned char *buffers[2] = {
            __builtin_alloca_with_align(n, (__builtin_constant_p(context_alignment) ? 512 : 4096)
                                           * sizeof(char)),
            __builtin_alloca_with_align(n, 512)
        };
        if (((pointer_bits)buffers[0] & (optimized ? 63 : 511))
            || ((pointer_bits)buffers[1] & 63)) return 9;
        if (touch(buffers[0], n, 71) || touch(buffers[1], n, 99)) return 10;
    }
    /* The immediate does not need a resolved query when its value is
     * invariant. Even a query of a side-effecting expression is unevaluated. */
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                __builtin_constant_p(n) ? 512UL : 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                __builtin_constant_p(requested(n)) ? 512 : 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                __builtin_constant_p(n) * 0 + 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), n ? 512 : 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), n * 0 + 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                __builtin_choose_expr(__builtin_constant_p(n), n, 512)), 64);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 512, 1), 64);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 512, 0), 64);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 512, (size_type)-1), 64);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 1U << 12, 1 << 14), 512);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 512.5, 3.5), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 512.5L), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 512.5 + 3.0i), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 512.5f + 3.0fi), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 512.5L + 3.0Li), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), (_Complex double)512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                (_Complex float)(16777217.0 + 1.0i) - 16776704.0), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                (9007199254740993.0L + 3.0Li) - 9007199254740481.0L), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), 4.0i * -128.0i), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                (1024.0 + 4.0i) / (2.0 + 0.0i)), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n), __imag__(3.0 + 512.0i)), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                (512.0 + 1024.0i) / (1.0 + 2.0i)), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                ((134217729.0 + 134217728.0i) * (134217727.0 + 134217728.0i)) + 513.0), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(requested(n),
                __builtin_complex(512.0, (double)n)), 64);
    CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), 512,
                __builtin_complex(3.5, (double)n)), 64);
#if __OPTIMIZE__
    {
        static const unsigned int optimized_alignment = 512;
        CHECK_ALLOC(__builtin_alloca_with_align_and_max(requested(n), optimized_alignment,
                                                       optimized_alignment), 64);
    }
#endif
#endif
    /* Complex runtime sizes discard the imaginary VALUE, not evaluation of
     * the request. The same once-only and byte/sentinel checks apply. */
    CHECK_ALLOC(__builtin_alloca_with_align((_Complex double)requested(n) + 99.0i, 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(__builtin_complex((double)requested(n), 99.0), 512), 64);
    CHECK_ALLOC(__builtin_alloca_with_align(__builtin_complex((long double)requested(n), 99.0L), 512), 64);
    /* size_t conversion must happen before DynAlloca, not use FP bit images. */
    {
        unsigned int before = calls;
        unsigned char *p = __builtin_alloca_with_align((double)requested(n) + 0.75, 512);
        if (calls != before + 1 || ((pointer_bits)p & 63)) return 3;
        if (touch(p, n, seed + 7)) return 4;
    }
    {
        unsigned char *p = __builtin_alloca_with_align(n, 512);
        unsigned char *q;
        if (touch(p, n, 41)) return 6;
        q = __builtin_alloca_with_align(n, 4096);
        if (touch(q, n, 93)) return 7;
        for (i = 0; i < n; ++i)
            if (p[i] != (unsigned char)(41 + i * 13)) return 8;
    }
    for (i = 0; i < sizeof(sentinel); ++i)
        if (sentinel[i] != (unsigned char)(i + 37)) return 5;
    return 0;
}

/* Equal-arm folding must compare converted values and preserve signed zero
 * and condition effects in ordinary value contexts too. */
__attribute__((noinline)) static unsigned long long zero_bits(unsigned int n)
{
    union { double value; unsigned long long bits; } result;
    result.value = n ? 0.0 : -0.0;
    return result.bits;
}

__attribute__((noinline)) static unsigned long converted_arms(unsigned int n)
{
    return n ? 512 : 512UL;
}

__attribute__((noinline)) static unsigned int effectful_equal_arms(void)
{
    return ++calls ? 512 : 512;
}

#ifdef __SIZEOF_INT128__
typedef unsigned __int128 wide_type;
__attribute__((noinline)) static wide_type wide_product(unsigned long n)
{
    return n * ((wide_type)1 << 64);
}
__attribute__((noinline)) static wide_type wide_condition(unsigned int n)
{
    return n ? ((wide_type)1 << 100) : ((wide_type)1 << 101);
}
__attribute__((noinline)) static wide_type wide_constant(void)
{
    return 1 ? ((wide_type)1 << 100) : 0;
}
__attribute__((noinline)) static wide_type wide_gnu(void)
{
    return ((wide_type)1 << 100) ?: 7;
}
#endif

int main(void)
{
    size_type n;
#ifdef __SIZEOF_INT128__
    if (wide_product(3) != ((wide_type)3 << 64)) return 5;
    if (wide_condition(0) != ((wide_type)1 << 101)
        || wide_condition(1) != ((wide_type)1 << 100)) return 6;
    if (wide_constant() != ((wide_type)1 << 100)
        || wide_gnu() != ((wide_type)1 << 100)) return 7;
#endif
    if (zero_bits(0) != (1ULL << 63) || zero_bits(1) != 0) return 2;
    if (converted_arms(0) != 512UL || converted_arms(1) != 512UL) return 3;
    calls = 0;
    if (effectful_equal_arms() != 512 || calls != 1) return 4;
    for (n = 0; n <= 257; ++n)
        if (run(n)) return 1;
    return 0;
}
