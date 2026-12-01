/* Where `vzeroupper` stands, and what it must not destroy.
 *
 * With AVX on, a function that leaves the upper halves of the vector
 * registers in use hands that state to whatever runs next, and legacy SSE
 * code then pays for every write of an XMM register (measured on an Ice
 * Lake Xeon: 7 to 8 times slower, tests/bench/cpu_model/avx_upper_state.c).
 * The compiler places `vzeroupper` where control leaves for code that was
 * handed no wide register (src/backend/x86_vzeroupper.rs).  What it places
 * zeroes bits 128 and up of every one of the sixteen registers, so each of
 * the functions below is a way to lose a value if it stands in the wrong
 * place:
 *
 *  - a wide argument on its way into a call or a sibling call, and one
 *    that is merely passed on;
 *  - a wide result on its way back, through a return and through a call
 *    that hands it back;
 *  - a wide value that lives across a branch whose other arm leaves the
 *    function (a conditional sibling call), across the arm of a branch that
 *    dirties, round a loop with a call in it, and round a loop in which
 *    only some rounds call;
 *  - the registers of a caller that passed nothing wide: every helper here
 *    that takes none also checks none was needed.
 *
 * The variants build it with AVX2 and AVX-512 (the `.flags` files); without
 * them the vectors travel in memory and the file is an ordinary program.
 * The output is compared with the reference compiler's.
 * tests/regression/check_sibcall_shapes.sh and
 * scripts/check_vzeroupper_placement.py read the assembly. */
#include <stdio.h>

typedef float v8 __attribute__((vector_size(32)));
typedef float v4 __attribute__((vector_size(16)));
typedef double d8 __attribute__((vector_size(64)));

#define NOINLINE __attribute__((noinline))

static unsigned long long checksum = 0xcbf29ce484222325ull;
static long calls;

NOINLINE static void mix(double v)
{
    union {
        double d;
        unsigned long long u;
    } bits = {.d = v};
    checksum = (checksum ^ bits.u) * 0x100000001b3ull;
}

static void mix8(v8 v)
{
    for (int i = 0; i < 8; i++)
        mix(v[i]);
}

/* Scalar code as a build without AVX has it: independent of every vector. */
NOINLINE static void sink(void)
{
    volatile double a = 1.5, b = 2.25;
    calls++;
    mix(a * b + (double)calls);
}

NOINLINE static int isink(int x)
{
    volatile double a = 0.5;
    calls++;
    return x + (int)(a * 4.0);
}

NOINLINE static double scal(double x)
{
    volatile double k = 3.0;
    calls++;
    return x * k;
}

NOINLINE static void take(v8 a)
{
    calls++;
    mix8(a);
}

NOINLINE static v8 take8(v8 a, v8 b)
{
    calls++;
    return a * b + a;
}

NOINLINE static v8 make(void)
{
    volatile float base = 2.0f;
    v8 r;
    for (int i = 0; i < 8; i++)
        r[i] = base + (float)i;
    calls++;
    return r;
}

/* ---- The state a caller made ---- */

NOINLINE static void st(v8 *p, v8 a) { *p = a; }

NOINLINE static void st_call(v8 *p, v8 a)
{
    *p = a;
    sink();
}

NOINLINE static int st_tail(v8 *p, v8 a, int x)
{
    *p = a;
    return isink(x);
}

NOINLINE static void dead_call(v8 a)
{
    (void)a;
    sink();
    sink();
}

/* ---- A wide value on its way out ---- */

NOINLINE static void pass_ret(v8 *p) { take(*p); }

NOINLINE static void pass_then(v8 *p)
{
    take(*p);
    sink();
}

NOINLINE static void fwd(v8 a) { take(a); }

NOINLINE static v8 ret8(v8 *p) { return *p + *p; }

NOINLINE static v8 pass8_tail(v8 a, v8 b) { return take8(b, a); }

NOINLINE static v8 pass8_then(v8 a, v8 b)
{
    v8 r = take8(b, a);
    sink();
    return r;
}

/* ---- A wide value on its way back ---- */

NOINLINE static void recv(v8 *p) { *p = make(); }

NOINLINE static void recv_call(v8 *p)
{
    *p = make();
    sink();
}

NOINLINE static double recv_scalar(v8 *p)
{
    v8 m = make();
    *p = m;
    return scal((double)m[3]);
}

/* ---- What this function makes ---- */

NOINLINE static void own2(v8 *p, v8 *q)
{
    *p = *p + *q;
    sink();
    sink();
}

NOINLINE static double mixed(v8 *p, v8 a, double x)
{
    *p = a;
    return scal(x) * 2.0;
}

/* The call stands above the write of the same round. */
NOINLINE static void loopy(v8 *p, int n)
{
    for (int i = 0; i < n; i++) {
        sink();
        p[i] = p[i] + p[i];
    }
}

/* Only some rounds call. */
NOINLINE static void rare(v8 *p, int n, int every)
{
    for (int i = 0; i < n; i++) {
        p[i] = p[i] * p[i];
        if (i % every == 0)
            sink();
    }
}

/* One arm dirties. */
NOINLINE static void arm(v8 *p, int c)
{
    if (c)
        *p = *p + *p;
    sink();
}

/* A wide value lives across the test; one way leaves for a callee that takes
 * nothing wide, the other goes on with the value. */
NOINLINE static void across(v8 *p, int c)
{
    v8 x = *p + *p;
    if (c) {
        sink();
        return;
    }
    *p = x * x;
}

/* The same with the value needed on both ways. */
NOINLINE static int across_both(v8 *p, v8 *q, int c)
{
    v8 x = *p + *q;
    if (c) {
        *q = x;
        return isink(c);
    }
    *p = x * x;
    return 0;
}

/* A scalar loop behind the wide work. */
NOINLINE static double tail_loop(v8 *p, const double *s, int n)
{
    *p = *p * *p;
    double acc = 0;
    for (int i = 0; i < n; i++)
        acc += s[i] * s[i];
    return acc;
}

/* A switch: the wide work is in two of four arms, every arm calls. */
NOINLINE static int dispatch(v8 *p, v8 *q, int k)
{
    switch (k & 3) {
    case 0:
        *p = *p + *q;
        return isink(1);
    case 1:
        return isink(2);
    case 2:
        *q = *q - *p;
        sink();
        return isink(3);
    default:
        sink();
        return 4;
    }
}

/* A 64-byte structure copy (two 32-byte moves under AVX2) and a call. */
struct block {
    unsigned long long w[8];
};

NOINLINE static unsigned long long copy_then(struct block *d, const struct block *s)
{
    *d = *s;
    sink();
    return d->w[0] + d->w[7];
}

/* A zero fill, which is wide stores of a register written at 128 bits. */
NOINLINE static unsigned long long clear_then(struct block *d)
{
    struct block zero = {{0}};
    *d = zero;
    sink();
    return d->w[3];
}

#ifdef __AVX512F__
/* 512 bits: the same rules, twice the register. */
NOINLINE static void take512(d8 a)
{
    calls++;
    for (int i = 0; i < 8; i++)
        mix(a[i]);
}

NOINLINE static d8 ret512(const d8 *p) { return *p * *p; }

NOINLINE static void own512(d8 *p)
{
    *p = *p + *p;
    sink();
    take512(*p);
    sink();
}
#endif

#ifdef __AVX__
#include <immintrin.h>
/* What the program writes itself stays where it wrote it. */
NOINLINE static void clean(void) { _mm256_zeroupper(); }

NOINLINE static double clean_then(const double *p, int n)
{
    _mm256_zeroupper();
    double s = 0;
    for (int i = 0; i < n; i++)
        s += p[i] * p[i];
    return s;
}

NOINLINE static void store_then_clean(__m256 a, __m256 *p)
{
    *p = a;
    _mm256_zeroupper();
}
#endif

NOINLINE static int run(void)
{
    v8 a = {1, 2, 3, 4, 5, 6, 7, 8};
    v8 b = {.5f, 1.5f, 2.5f, 3.5f, 4.5f, 5.5f, 6.5f, 7.5f};
    v8 slot, other;
    v8 many[6];
    double scalars[5] = {1.5, -2.5, 3.25, 4.0, -0.125};

    st(&slot, a);
    mix8(slot);
    st_call(&slot, b);
    mix8(slot);
    mix((double)st_tail(&slot, a + b, 7));
    mix8(slot);
    dead_call(a);

    pass_ret(&slot);
    pass_then(&slot);
    fwd(b);
    mix8(ret8(&slot));
    mix8(pass8_tail(a, b));
    mix8(pass8_then(a, b));

    recv(&slot);
    mix8(slot);
    recv_call(&other);
    mix8(other);
    mix(recv_scalar(&slot));
    mix8(slot);

    own2(&slot, &other);
    mix8(slot);
    mix(mixed(&other, a, 1.25));
    mix8(other);

    for (int i = 0; i < 6; i++)
        many[i] = a + (float)i * b;
    loopy(many, 6);
    rare(many, 6, 2);
    rare(many, 6, 7);
    for (int i = 0; i < 6; i++)
        mix8(many[i]);

    for (int c = 0; c < 2; c++) {
        slot = a + (float)c;
        arm(&slot, c);
        mix8(slot);
        slot = b - (float)c;
        across(&slot, c);
        mix8(slot);
        slot = a;
        other = b;
        mix((double)across_both(&slot, &other, c));
        mix8(slot);
        mix8(other);
    }

    slot = a;
    mix(tail_loop(&slot, scalars, 5));
    mix8(slot);

    for (int k = 0; k < 8; k++) {
        slot = a + (float)k;
        other = b;
        mix((double)dispatch(&slot, &other, k));
        mix8(slot);
        mix8(other);
    }

    {
        struct block src, dst;
        for (int i = 0; i < 8; i++)
            src.w[i] = 0x0101010101010101ull * (unsigned long long)(i + 1);
        mix((double)copy_then(&dst, &src));
        for (int i = 0; i < 8; i++)
            mix((double)dst.w[i]);
        mix((double)clear_then(&dst));
        for (int i = 0; i < 8; i++)
            mix((double)dst.w[i]);
    }

#ifdef __AVX512F__
    {
        d8 w = {1, 2, 3, 4, 5, 6, 7, 8};
        d8 r = ret512(&w);
        for (int i = 0; i < 8; i++)
            mix(r[i]);
        own512(&w);
        for (int i = 0; i < 8; i++)
            mix(w[i]);
    }
#else
    /* The same numbers by other means, so that the variants print alike. */
    {
        double w[8] = {1, 2, 3, 4, 5, 6, 7, 8};
        for (int i = 0; i < 8; i++)
            mix(w[i] * w[i]);
        sink();
        calls++;
        for (int i = 0; i < 8; i++)
            mix(w[i] + w[i]);
        sink();
        for (int i = 0; i < 8; i++)
            mix(w[i] + w[i]);
    }
#endif

#ifdef __AVX__
    {
        __m256 v = _mm256_set_ps(8, 7, 6, 5, 4, 3, 2, 1);
        __m256 out;
        clean();
        mix(clean_then(scalars, 5));
        store_then_clean(v, &out);
        mix8((v8)out);
    }
#else
    {
        double s = 0;
        for (int i = 0; i < 5; i++)
            s += scalars[i] * scalars[i];
        mix(s);
        mix8(a);
    }
#endif

    printf("%016llx %ld\n", checksum, calls);
    return 0;
}

int main(void)
{
#ifdef __AVX__
    /* Built for a vector extension the host may not have (a CI runner
     * without AVX-512): then there is nothing to run, for either compiler. */
    __builtin_cpu_init();
    if (!__builtin_cpu_supports("avx2")
#ifdef __AVX512F__
        || !__builtin_cpu_supports("avx512f")
#endif
    ) {
        printf("SKIP host lacks the vector extension this was built for\n");
        return 0;
    }
#endif
    return run();
}
