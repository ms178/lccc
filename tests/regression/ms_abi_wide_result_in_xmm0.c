/* A Microsoft-ABI callee returns `__int128` in `%xmm0`.
 *
 * Its return classes are [Sse, SseUp] -- the classes of a 16-byte vector --
 * and the caller now decides "this call's result is one vector register" from
 * the classes, for a callee known by name and for one reached through a
 * pointer alike.  The readers of this result are integer readers, though:
 * they add to it, shift it, store it, carry it round a loop.  Each of them
 * has to take the two words out of the register the call left them in.
 *
 * A 16-byte struct, by contrast, is returned in memory by this ABI, and the
 * caller must not treat that call as a register result at all.
 *
 * The output is compared with the reference compiler's. */
#include <stdio.h>

typedef unsigned __int128 u128;
typedef unsigned long long u64;
typedef float f4 __attribute__((vector_size(16)));

struct W { f4 v; };

#define NOINLINE __attribute__((noinline))
#define MS __attribute__((ms_abi))

NOINLINE MS u128 ms_wide(u128 a) { return a * 3 + 1; }
NOINLINE MS struct W ms_wrap(struct W a) { a.v = a.v * 2.0f; return a; }

typedef u128 (MS *ms_wide_fn)(u128);
typedef struct W (MS *ms_wrap_fn)(struct W);

NOINLINE u128 by_name(u128 a) { return ms_wide(a) + 5; }
NOINLINE u128 by_name_tail(u128 a) { return ms_wide(a); }
NOINLINE u128 by_pointer(ms_wide_fn f, u128 a) { return f(a) ^ a; }
NOINLINE u128 by_pointer_tail(ms_wide_fn f, u128 a) { return f(a); }
NOINLINE u64 high_word(ms_wide_fn f, u128 a) { return (u64)(f(a) >> 64); }
NOINLINE u64 low_word(ms_wide_fn f, u128 a) { return (u64)f(a); }
NOINLINE void stored(ms_wide_fn f, u128 a, u128 *p) { *p = f(a); }
NOINLINE u128 looped(ms_wide_fn f, u128 a, int n)
{
    for (int i = 0; i < n; i++)
        a = f(a);
    return a;
}
NOINLINE u128 chained(u128 a) { return ms_wide(ms_wide(a)); }
NOINLINE int compared(ms_wide_fn f, u128 a, u128 b) { return f(a) < f(b); }
NOINLINE struct W wrap_by_pointer(ms_wrap_fn f, struct W a) { return f(a); }
NOINLINE struct W wrap_by_name(struct W a) { return ms_wrap(a); }
NOINLINE void wrap_stored(ms_wrap_fn f, struct W *p) { *p = f(*p); }

static void show(const char *name, u128 v)
{
    printf("%-16s %016llx%016llx\n", name, (u64)(v >> 64), (u64)v);
}
static void lanes(const char *name, f4 v)
{
    printf("%-16s %g %g %g %g\n", name, v[0], v[1], v[2], v[3]);
}

int main(void)
{
    u128 a = ((u128)0x0123456789abcdefull << 64) | 0xfedcba9876543210ull;

    show("by_name", by_name(a));
    show("by_name_tail", by_name_tail(a));
    show("by_pointer", by_pointer(ms_wide, a));
    show("by_pointer_tail", by_pointer_tail(ms_wide, a));
    printf("%-16s %llx\n", "high_word", high_word(ms_wide, a));
    printf("%-16s %llx\n", "low_word", low_word(ms_wide, a));
    {
        u128 out = 0;
        stored(ms_wide, a, &out);
        show("stored", out);
    }
    for (int n = 0; n < 6; n++)
        show("looped", looped(ms_wide, a, n));
    show("chained", chained(a));
    printf("%-16s %d %d\n", "compared", compared(ms_wide, a, a + 1), compared(ms_wide, a + 1, a));

    {
        struct W w = {{1, 2, 3, 4}};
        lanes("wrap_by_pointer", wrap_by_pointer(ms_wrap, w).v);
        lanes("wrap_by_name", wrap_by_name(w).v);
        wrap_stored(ms_wrap, &w);
        wrap_stored(ms_wrap, &w);
        lanes("wrap_stored", w.v);
    }
    return 0;
}
