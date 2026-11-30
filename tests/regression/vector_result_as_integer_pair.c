/* Sixteen bytes that change register file between a call and the next reader.
 *
 * A call that returns a vector hands the caller `%xmm0`; one that returns a
 * 16-byte aggregate of two integer words hands it `%rax:%rdx`.  A union of
 * the two is the classic way to ask for the other view, and after forwarding
 * the reader meets a value that lives in the wrong file for it:
 *
 *   - a vector result leaves as two integer words, as `__int128`, as an
 *     argument in two general registers, through memory (`to_words`, ...);
 *   - an integer pair leaves as a vector, alone and inside a struct
 *     (`to_vector`, ...).
 *
 * The first group is what `(high word << 64) | low word => the value`
 * (simplify.rs, `rejoined_words`) feeds: once the pack of the two words is
 * the 128-bit value itself, its readers read a value that is homed in an
 * XMM register, and they have to take both halves from there.
 *
 * The output is compared with the reference compiler's. */
#include <stdio.h>

typedef float f4 __attribute__((vector_size(16)));
typedef unsigned long long u64;
typedef unsigned __int128 u128;

union VL { f4 v; long long q[2]; };
struct W { f4 v; };

#define NOINLINE __attribute__((noinline))

NOINLINE f4 gv(f4 a) { return a * 2.0f + 1.0f; }
NOINLINE struct W gw(struct W a) { a.v = a.v * 3.0f; return a; }
NOINLINE union VL gvl(union VL a) { a.q[0] += 7; a.q[1] ^= 0x1234; return a; }
NOINLINE u128 g128(u128 a) { return a * 5 + 3; }
NOINLINE void take(union VL u, u64 *out) { out[0] = u.q[0]; out[1] = u.q[1]; }

/* ── a vector result read as integers ────────────────────────────────────── */

NOINLINE union VL to_words(f4 a) { union VL u; u.v = gv(a); return u; }
NOINLINE union VL to_words_from_struct(struct W a) { union VL u; u.v = gw(a).v; return u; }
NOINLINE u128 to_wide(f4 a) { union { f4 v; u128 w; } u; u.v = gv(a); return u.w; }
NOINLINE u128 to_wide_rejoined(f4 a)
{
    union { f4 v; u64 q[2]; } u;
    u.v = gv(a);
    return ((u128)u.q[1] << 64) | u.q[0];
}
NOINLINE void to_words_argument(f4 a, u64 *out) { union VL u; u.v = gv(a); take(u, out); }
NOINLINE void to_words_memory(f4 a, union VL *p) { union VL u; u.v = gv(a); *p = u; }
NOINLINE u128 to_wide_plus_one(f4 a) { union { f4 v; u128 w; } u; u.v = gv(a); return u.w + 1; }
NOINLINE u64 to_high_word(f4 a) { union VL u; u.v = gv(a); return (u64)u.q[1]; }
NOINLINE u128 to_wide_in_a_loop(f4 a, int n)
{
    union { f4 v; u128 w; } u;
    u128 sum = 0;
    for (int i = 0; i < n; i++) {
        u.v = gv(a);
        sum += u.w;
        a = u.v;
    }
    return sum;
}
NOINLINE u128 to_wide_on_one_path(f4 a, int c)
{
    union { f4 v; u128 w; } u;
    if (c)
        u.v = gv(a);
    else
        u.w = g128(c + 5);
    return u.w;
}

/* ── an integer pair read as a vector ────────────────────────────────────── */

NOINLINE f4 to_vector(union VL a) { return gvl(a).v; }
NOINLINE f4 to_vector_from_wide(u128 a) { union { u128 w; f4 v; } u; u.w = g128(a); return u.v; }
NOINLINE struct W to_struct(union VL a) { struct W w; w.v = gvl(a).v; return w; }
NOINLINE f4 to_vector_sum(union VL a, f4 b) { return gvl(a).v + b; }
NOINLINE f4 to_vector_argument(union VL a) { return gv(gvl(a).v); }

static void words(const char *name, union VL u)
{
    printf("%-22s %llx %llx\n", name, (u64)u.q[0], (u64)u.q[1]);
}
static void wide(const char *name, u128 v)
{
    printf("%-22s %016llx%016llx\n", name, (u64)(v >> 64), (u64)v);
}
static void lanes(const char *name, f4 v)
{
    printf("%-22s %g %g %g %g\n", name, v[0], v[1], v[2], v[3]);
}

int main(void)
{
    f4 a = {1.5f, -2.25f, 3.0f, 1e10f};
    struct W w = {a};

    words("to_words", to_words(a));
    words("to_words_from_struct", to_words_from_struct(w));
    wide("to_wide", to_wide(a));
    wide("to_wide_rejoined", to_wide_rejoined(a));
    {
        u64 out[2] = {0, 0};
        to_words_argument(a, out);
        printf("%-22s %llx %llx\n", "to_words_argument", out[0], out[1]);
    }
    {
        union VL m;
        to_words_memory(a, &m);
        words("to_words_memory", m);
    }
    wide("to_wide_plus_one", to_wide_plus_one(a));
    printf("%-22s %llx\n", "to_high_word", to_high_word(a));
    for (int n = 0; n < 4; n++)
        wide("to_wide_in_a_loop", to_wide_in_a_loop(a, n));
    wide("to_wide_on_one_path 1", to_wide_on_one_path(a, 1));
    wide("to_wide_on_one_path 0", to_wide_on_one_path(a, 0));

    {
        union VL u;
        u.v = a;
        lanes("to_vector", to_vector(u));
        lanes("to_vector_from_wide",
              to_vector_from_wide(((u128)0x40490fdb3f800000ull << 64) | 0xc0000000bf000000ull));
        lanes("to_struct", to_struct(u).v);
        lanes("to_vector_sum", to_vector_sum(u, a));
        lanes("to_vector_argument", to_vector_argument(u));
    }
    return 0;
}
