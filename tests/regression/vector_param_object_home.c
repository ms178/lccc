/* A vector parameter that is live across a call cannot stay in a register --
   every vector register is call-clobbered -- so it lives in memory, and the
   memory it lives in is the parameter object the prologue stores the incoming
   register to.  It used to be copied from there into a second slot of its
   own: the same bytes twice, a load and a store at every entry, and 16 or 32
   more bytes of frame per parameter.

   This file holds the cases in which the object IS the home (`keep_*`,
   `loop_*`, `many`, `mixed`, `rec`, `store_through`, `lane`) next to the ones
   in which it must not be: a parameter that is assigned to, one whose address
   leaves the function, one that arrives on the stack (the ninth vector
   argument), an over-aligned vector type, a variadic function, a function
   with a canary and one with a variable-length array.

   `clobber` really destroys every vector register and scribbles over the
   stack below its caller, so a value read from a register that was not
   reloaded, or from a slot that is not part of the frame, is a wrong
   result and not a lucky one.  The operations are legacy SSE with the home
   as their memory operand wherever the compiler folds it, which faults on a
   home that is not 16-byte aligned.  */
#include <stdarg.h>
#include <stdio.h>
#include <string.h>

typedef float f4 __attribute__((vector_size(16)));
typedef double d2 __attribute__((vector_size(16)));
typedef long long q2 __attribute__((vector_size(16)));
typedef int i4 __attribute__((vector_size(16)));
typedef float f4wide __attribute__((vector_size(16), aligned(64)));
struct wrapped { f4 v; };

#ifdef __AVX__
typedef float f8 __attribute__((vector_size(32)));
typedef double d4 __attribute__((vector_size(32)));
typedef int i8 __attribute__((vector_size(32)));
#endif

static volatile unsigned calls;

__attribute__((noinline)) void clobber(void)
{
    volatile unsigned char scribble[768];
    for (unsigned i = 0; i < sizeof scribble; i++) scribble[i] = 0xA5;
#if defined(__x86_64__) || defined(__i386__)
#ifdef __AVX__
    __asm__ volatile("vpcmpeqd %%ymm0, %%ymm0, %%ymm0\n\tvmovdqa %%ymm0, %%ymm1\n\t"
                     "vmovdqa %%ymm0, %%ymm2\n\tvmovdqa %%ymm0, %%ymm3\n\t"
                     "vmovdqa %%ymm0, %%ymm4\n\tvmovdqa %%ymm0, %%ymm5\n\t"
                     "vmovdqa %%ymm0, %%ymm6\n\tvmovdqa %%ymm0, %%ymm7\n\tvzeroupper"
                     : : : "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7");
#else
    __asm__ volatile("pcmpeqd %%xmm0, %%xmm0\n\tmovdqa %%xmm0, %%xmm1\n\t"
                     "movdqa %%xmm0, %%xmm2\n\tmovdqa %%xmm0, %%xmm3\n\t"
                     "movdqa %%xmm0, %%xmm4\n\tmovdqa %%xmm0, %%xmm5\n\t"
                     "movdqa %%xmm0, %%xmm6\n\tmovdqa %%xmm0, %%xmm7"
                     : : : "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7");
#endif
#ifdef __x86_64__
    __asm__ volatile("pcmpeqd %%xmm8, %%xmm8\n\tmovdqa %%xmm8, %%xmm9\n\t"
                     "movdqa %%xmm8, %%xmm10\n\tmovdqa %%xmm8, %%xmm11\n\t"
                     "movdqa %%xmm8, %%xmm12\n\tmovdqa %%xmm8, %%xmm13\n\t"
                     "movdqa %%xmm8, %%xmm14\n\tmovdqa %%xmm8, %%xmm15"
                     : : : "xmm8", "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15");
#endif
#endif
    calls++;
}

/* ---- the object is the home ------------------------------------------- */

__attribute__((noinline)) f4 keep_f4(f4 a, f4 b) { clobber(); return a + b; }
__attribute__((noinline)) d2 keep_d2(d2 a, d2 b, d2 c) { clobber(); return a * b - c; }
__attribute__((noinline)) q2 keep_q2(q2 a, q2 b) { clobber(); return a - b; }
__attribute__((noinline)) i4 keep_i4(i4 a, i4 b) { clobber(); clobber(); return a ^ b; }

__attribute__((noinline)) f4 loop_f4(f4 a, f4 b, int n)
{
    f4 acc = a;
    for (int i = 0; i < n; i++) {
        clobber();
        acc += b;
    }
    return acc;
}

__attribute__((noinline)) f4 many(f4 a, f4 b, f4 c, f4 d, f4 e, f4 f, f4 g, f4 h)
{
    clobber();
    return a + b * c - d + e * f - g + h;
}

__attribute__((noinline)) f4 mixed(int x, f4 a, double d, f4 b, long y, d2 c)
{
    clobber();
    f4 r = a * (float)d + b;
    r[0] += (float)(x + y);
    r[1] += (float)c[1];
    return r;
}

__attribute__((noinline)) f4 rec(f4 a, int n)
{
    if (n == 0) return a;
    f4 one = {1.0f, 1.0f, 1.0f, 1.0f};
    f4 r = rec(a + one, n - 1);
    return r + a;
}

__attribute__((noinline)) void store_through(f4 a, f4 *p, d2 b, d2 *q)
{
    clobber();
    *p = a;
    *q = b;
}

__attribute__((noinline)) float lane(f4 a, int i) { clobber(); return a[i & 3]; }

__attribute__((noinline)) struct wrapped wrap(struct wrapped a, struct wrapped b)
{
    clobber();
    struct wrapped r;
    r.v = a.v - b.v;
    return r;
}

/* One parameter read on one path only: the home is filled at entry either
   way and read where the path needs it. */
__attribute__((noinline)) f4 one_path(f4 a, f4 b, int c)
{
    clobber();
    if (c) return a;
    clobber();
    return b;
}

/* ---- the object is not the home ---------------------------------------- */

__attribute__((noinline)) f4 reassigned(f4 a, f4 b, int c)
{
    if (c) a = a + b;
    clobber();
    if (c > 1) a = a * b;
    clobber();
    return a;
}

__attribute__((noinline)) void twice(f4 *p) { *p = *p + *p; }

__attribute__((noinline)) f4 address_taken(f4 a, f4 b)
{
    twice(&a);
    clobber();
    return a + b;
}

__attribute__((noinline)) f4 ninth(f4 a0, f4 a1, f4 a2, f4 a3, f4 a4, f4 a5, f4 a6, f4 a7, f4 a8,
                                   f4 a9)
{
    clobber();
    return a8 - a9 + a0 + a7;
}

__attribute__((noinline)) f4wide over_aligned(f4wide a, f4wide b)
{
    clobber();
    return a + b;
}

__attribute__((noinline)) f4 variadic(f4 a, int n, ...)
{
    va_list ap;
    va_start(ap, n);
    clobber();
    f4 sum = a;
    for (int i = 0; i < n; i++) {
        sum += va_arg(ap, f4);
        clobber();
    }
    va_end(ap);
    return sum;
}

__attribute__((noinline)) f4 with_buffer(f4 a, f4 b, const char *text)
{
    char buffer[40];
    strcpy(buffer, text);
    clobber();
    f4 r = a + b;
    r[2] += (float)buffer[0];
    return r;
}

__attribute__((noinline)) f4 with_vla(f4 a, f4 b, int n)
{
    char buffer[n];
    memset(buffer, n, (unsigned)n);
    clobber();
    f4 r = a - b;
    r[3] += (float)buffer[n - 1];
    return r;
}

#ifdef __AVX__
__attribute__((noinline)) f8 keep_f8(f8 a, f8 b) { clobber(); return a + b; }
__attribute__((noinline)) d4 keep_d4(d4 a, d4 b, d4 c) { clobber(); return a * b - c; }
__attribute__((noinline)) i8 keep_i8(i8 a, i8 b) { clobber(); clobber(); return a - b; }

__attribute__((noinline)) f8 loop_f8(f8 a, f8 b, int n)
{
    f8 acc = a;
    for (int i = 0; i < n; i++) {
        clobber();
        acc += b;
    }
    return acc;
}

__attribute__((noinline)) float lane_f8(f8 a, int i) { clobber(); return a[i & 7]; }

__attribute__((noinline)) f8 both_widths(f4 a, f8 b, f4 c, f8 d)
{
    clobber();
    f8 r = b - d;
    r[0] += a[0];
    r[7] += c[3];
    return r;
}

__attribute__((noinline)) f8 ninth_f8(f8 a0, f8 a1, f8 a2, f8 a3, f8 a4, f8 a5, f8 a6, f8 a7,
                                      f8 a8, f8 a9)
{
    clobber();
    return a8 - a9 + a0 + a7;
}

/* The parameter is not read at 256 bits at all. */
__attribute__((noinline)) int unread_f8(f8 a, int x) { clobber(); return x + 1; }
#endif

/* ---- the driver --------------------------------------------------------- */

static void show4(const char *name, f4 v)
{
    printf("%-14s %g %g %g %g\n", name, v[0], v[1], v[2], v[3]);
}

static void show2(const char *name, d2 v) { printf("%-14s %g %g\n", name, v[0], v[1]); }

#ifdef __AVX__
static void show8(const char *name, f8 v)
{
    printf("%-14s %g %g %g %g %g %g %g %g\n", name, v[0], v[1], v[2], v[3], v[4], v[5], v[6],
           v[7]);
}
#endif

int main(void)
{
    f4 a = {1, 2, 3, 4}, b = {10, 20, 30, 40}, c = {100, 200, 300, 400}, d = {5, 6, 7, 8};
    d2 x = {1.5, 2.5}, y = {4, 8}, z = {0.5, 0.25};
    q2 m = {1000000000000LL, -5}, n = {1, 7};
    i4 p = {1, 2, 3, 4}, q = {255, 255, 0, -1};

    show4("keep_f4", keep_f4(a, b));
    show2("keep_d2", keep_d2(x, y, z));
    {
        q2 r = keep_q2(m, n);
        printf("%-14s %lld %lld\n", "keep_q2", r[0], r[1]);
    }
    {
        i4 r = keep_i4(p, q);
        printf("%-14s %d %d %d %d\n", "keep_i4", r[0], r[1], r[2], r[3]);
    }
    show4("loop_f4", loop_f4(a, b, 5));
    show4("loop_f4 none", loop_f4(a, b, 0));
    show4("many", many(a, b, c, d, a, d, c, b));
    show4("mixed", mixed(3, a, 2.0, b, 4L, x));
    show4("rec", rec(a, 6));
    {
        f4 out4 = {0, 0, 0, 0};
        d2 out2 = {0, 0};
        store_through(c, &out4, y, &out2);
        show4("store_through", out4);
        show2("store_through", out2);
    }
    printf("%-14s %g %g %g %g\n", "lane", lane(d, 0), lane(d, 1), lane(d, 2), lane(d, 7));
    {
        struct wrapped wa = {c}, wb = {a};
        show4("wrap", wrap(wa, wb).v);
    }
    show4("one_path a", one_path(a, b, 1));
    show4("one_path b", one_path(a, b, 0));

    show4("reassigned 0", reassigned(a, b, 0));
    show4("reassigned 1", reassigned(a, b, 1));
    show4("reassigned 2", reassigned(a, b, 2));
    show4("address_taken", address_taken(a, b));
    show4("ninth", ninth(a, b, c, d, a, b, c, d, c, a));
    {
        f4wide wa = a, wb = c;
        f4 r = over_aligned(wa, wb);
        show4("over_aligned", r);
    }
    show4("variadic 0", variadic(a, 0));
    show4("variadic 3", variadic(a, 3, b, c, d));
    show4("with_buffer", with_buffer(a, b, "A string that fits"));
    show4("with_vla", with_vla(c, a, 24));

#ifdef __AVX__
    {
        f8 e = {1, 2, 3, 4, 5, 6, 7, 8}, f = {10, 20, 30, 40, 50, 60, 70, 80};
        d4 g = {1.5, 2.5, 3.5, 4.5}, h = {2, 4, 8, 16}, k = {0.5, 0.25, 0.125, 1};
        i8 s = {1, 2, 3, 4, 5, 6, 7, 8}, t = {8, 7, 6, 5, 4, 3, 2, 1};
        show8("keep_f8", keep_f8(e, f));
        {
            d4 r = keep_d4(g, h, k);
            printf("%-14s %g %g %g %g\n", "keep_d4", r[0], r[1], r[2], r[3]);
        }
        {
            i8 r = keep_i8(s, t);
            printf("%-14s %d %d %d %d %d %d %d %d\n", "keep_i8", r[0], r[1], r[2], r[3], r[4],
                   r[5], r[6], r[7]);
        }
        show8("loop_f8", loop_f8(e, f, 4));
        printf("%-14s %g %g %g\n", "lane_f8", lane_f8(f, 0), lane_f8(f, 5), lane_f8(f, 15));
        show8("both_widths", both_widths(a, f, d, e));
        show8("ninth_f8", ninth_f8(e, f, e, f, e, f, e, f, f, e));
        printf("%-14s %d\n", "unread_f8", unread_f8(e, 41));
    }
#endif
    printf("calls %u\n", calls);
    return 0;
}
