/* A 16-byte vector that a call returns inside an aggregate, or through a
 * function pointer, is the same `%xmm0` a bare vector result is.
 *
 * `struct W { __m128 v; }` has the SysV classes [Sse, SseUp], so
 * `struct W gw(struct W)` returns in `%xmm0` exactly like `__m128 g(__m128)`.
 * Three things treated it differently:
 *
 *   - the call was not marked as returning a vector unless the C type of the
 *     result was a vector, and never when it was made through a pointer, so
 *     `return gw(a);` homed `%xmm0`, read the home back in two halves and
 *     rebuilt the vector (`wrap_tail`, `through_pointer`: eleven instructions
 *     and a 72-byte frame where GCC and Clang have `jmp`);
 *   - `*p = gw(a);` stored the result as two 8-byte halves through `%rax`
 *     (`to_pointer`, `to_unaligned`, `to_element`, `accumulate`), where one
 *     16-byte store writes the same bytes -- to ANY address: the destination
 *     here is misaligned on purpose in `to_unaligned`;
 *   - a 16-byte aggregate of classes [Integer, Integer] that a call returns
 *     and the caller returns in turn was taken apart into two words and put
 *     back together (`pair_through`, `rejoin`).
 *
 * The second group checks the arithmetic the last rewrite relies on: only
 * `(high word << 64) | zero-extended low word` of ONE value is that value.
 *
 * The output is compared with the reference compiler's. */
#include <stdio.h>
#include <string.h>

typedef float f4 __attribute__((vector_size(16)));
typedef long long q2 __attribute__((vector_size(16)));
typedef unsigned long long u64;
#ifdef __SIZEOF_INT128__
typedef unsigned __int128 u128;
#endif

#define NOINLINE __attribute__((noinline))

struct W { f4 v; };
struct Q { q2 v; };
union VQ { f4 v; q2 w; };                 /* [Sse, SseUp] */
union VL { f4 v; long long q[2]; };       /* [Integer, Integer] */
union VD { f4 v; double d[2]; };          /* [Sse, Sse]: %xmm0 and %xmm1 */
struct Pair { long long a, b; };          /* [Integer, Integer] */
struct Mixed { double d; long long l; };  /* [Sse, Integer] */
struct __attribute__((packed)) Unaligned { char c; struct W w; char d; };

static long calls;

NOINLINE struct W gw(struct W a)
{
    calls++;
    a.v = a.v * 2.0f + (f4){1.0f, 2.0f, 3.0f, 4.0f};
    return a;
}
NOINLINE struct Q gq(struct Q a)
{
    calls++;
    a.v = a.v * 3 + (q2){5, -7};
    return a;
}
NOINLINE f4 gv(f4 a) { calls++; return a - (f4){0.5f, 0.25f, 0.125f, 1.0f}; }
NOINLINE union VQ gvq(union VQ a) { calls++; a.w += (q2){1, 2}; return a; }
NOINLINE union VL gvl(union VL a) { calls++; a.q[0] ^= 0x55; a.q[1] += 3; return a; }
NOINLINE union VD gvd(union VD a) { calls++; a.d[0] *= 2.0; a.d[1] -= 1.0; return a; }
NOINLINE struct Pair gpair(struct Pair a) { calls++; a.a += a.b; a.b = ~a.b; return a; }
NOINLINE struct Mixed gmixed(struct Mixed a) { calls++; a.d += 0.5; a.l *= 3; return a; }
#ifdef __SIZEOF_INT128__
NOINLINE u128 g128(u128 a) { calls++; return a * 0x9E3779B97F4A7C15ull + (a >> 61); }
#endif

/* ── a vector in a struct, returned in %xmm0 ─────────────────────────────── */

NOINLINE struct W wrap_tail(struct W a) { return gw(a); }
NOINLINE struct W wrap_copy(struct W a) { struct W t = gw(a); return t; }
NOINLINE f4 wrap_add(struct W a) { return gw(a).v + a.v; }
NOINLINE struct W wrap_chain(struct W a) { return gw(gw(a)); }
NOINLINE float wrap_lane(struct W a, int i) { return gw(a).v[2] + gw(a).v[i & 3]; }
NOINLINE f4 wrap_set_lane(struct W a) { struct W r = gw(a); r.v[1] = -1.0f; return r.v; }
NOINLINE struct Q q_tail(struct Q a) { return gq(a); }
NOINLINE union VQ vq_tail(union VQ a) { return gvq(a); }

NOINLINE void to_pointer(struct W *p, struct W a) { *p = gw(a); }
NOINLINE void to_pointer_twice(struct W *p, struct W *q, struct W a) { *p = gw(a); *q = gw(*p); }
NOINLINE void to_self(struct W *p) { *p = gw(*p); }
NOINLINE void to_unaligned(struct Unaligned *u, struct W a) { u->w = gw(a); }
NOINLINE void to_element(struct W *t, long i, struct W a) { t[i] = gw(a); t[i + 1] = gw(t[i]); }
struct W sink;
NOINLINE void to_global(struct W a) { sink = gw(a); }
NOINLINE void q_to_pointer(struct Q *p, struct Q a) { *p = gq(a); }

NOINLINE struct W accumulate(struct W a, int n)
{
    for (int i = 0; i < n; i++)
        a = gw(a);
    return a;
}

/* The halves are written on two sides of something that reads the object. */
NOINLINE float halves_apart(struct W *p, struct W a)
{
    union { struct W w; u64 q[2]; } t;
    t.w = gw(a);
    u64 lo = t.q[0];
    p->v = t.w.v;
    memcpy(&t.q[1], &lo, 8);
    return t.w.v[0] + t.w.v[2];
}

/* ── through a function pointer ──────────────────────────────────────────── */

NOINLINE f4 through_pointer(f4 (*f)(f4), f4 a) { return f(a); }
NOINLINE f4 through_pointer_add(f4 (*f)(f4), f4 a) { return f(a) + a; }
NOINLINE struct W wrap_through_pointer(struct W (*f)(struct W), struct W a) { return f(a); }
NOINLINE void pointer_to_pointer(struct W (*f)(struct W), struct W *p) { *p = f(*p); }
static struct W (*const table[2])(struct W) = {gw, wrap_chain};
NOINLINE struct W through_table(unsigned i, struct W a) { return table[i & 1](a); }

/* ── two integer words ───────────────────────────────────────────────────── */

NOINLINE union VL vl_tail(union VL a) { return gvl(a); }
NOINLINE union VD vd_tail(union VD a) { return gvd(a); }
NOINLINE struct Pair pair_through(struct Pair a) { return gpair(a); }
NOINLINE struct Pair pair_copy(struct Pair a) { struct Pair t = gpair(a); return t; }
NOINLINE void pair_to_pointer(struct Pair *p, struct Pair a) { *p = gpair(a); }
NOINLINE struct Mixed mixed_through(struct Mixed a) { return gmixed(a); }

#ifdef __SIZEOF_INT128__
NOINLINE u128 wide_through(u128 a) { return g128(a); }

/* `(hi << 64) | lo` of one value is the value ... */
NOINLINE u128 rejoin(u128 a)
{
    u128 r = g128(a);
    return ((u128)(u64)(r >> 64) << 64) | (u64)r;
}
NOINLINE u128 rejoin_signed_shift(u128 a)
{
    __int128 r = (__int128)g128(a);
    return ((u128)(u64)(r >> 64) << 64) | (u64)r;
}
/* ... and nothing else is. */
NOINLINE u128 rejoin_sign_extended_low(u128 a)
{
    u128 r = g128(a);
    return ((u128)(u64)(r >> 64) << 64) | (u128)(__int128)(long long)r;
}
NOINLINE u128 rejoin_swapped(u128 a)
{
    u128 r = g128(a);
    return ((u128)(u64)r << 64) | (u64)(r >> 64);
}
NOINLINE u128 rejoin_two_values(u128 a, u128 b)
{
    u128 r = g128(a), s = g128(b);
    return ((u128)(u64)(s >> 64) << 64) | (u64)r;
}
NOINLINE u128 rejoin_short_shift(u128 a)
{
    u128 r = g128(a);
    return ((u128)(u64)(r >> 63) << 64) | (u64)r;
}
NOINLINE u128 rejoin_low_only(u128 a)
{
    u128 r = g128(a);
    return ((u128)(u64)r << 64) | (u64)r;
}
#endif

/* ── driver ──────────────────────────────────────────────────────────────── */

static void show_f4(const char *what, f4 v)
{
    printf("%-22s %g %g %g %g\n", what, v[0], v[1], v[2], v[3]);
}
static void show_q2(const char *what, q2 v)
{
    printf("%-22s %lld %lld\n", what, v[0], v[1]);
}
#ifdef __SIZEOF_INT128__
static void show_u128(const char *what, u128 v)
{
    printf("%-22s %016llx%016llx\n", what, (u64)(v >> 64), (u64)v);
}
#endif

int main(void)
{
    struct W a = {{1.0f, -2.0f, 3.5f, 0.25f}};
    struct Q q = {{-9, 1234567890123ll}};

    show_f4("wrap_tail", wrap_tail(a).v);
    show_f4("wrap_copy", wrap_copy(a).v);
    show_f4("wrap_add", wrap_add(a));
    show_f4("wrap_chain", wrap_chain(a).v);
    for (int i = 0; i < 4; i++)
        printf("wrap_lane %d            %g\n", i, wrap_lane(a, i));
    show_f4("wrap_set_lane", wrap_set_lane(a));
    show_q2("q_tail", q_tail(q).v);
    {
        union VQ u;
        u.w = (q2){0x0102030405060708ll, -0x1112131415161718ll};
        show_q2("vq_tail", vq_tail(u).w);
    }

    {
        struct W out = {{0}}, out2 = {{0}};
        to_pointer(&out, a);
        show_f4("to_pointer", out.v);
        to_pointer_twice(&out, &out2, a);
        show_f4("to_pointer_twice p", out.v);
        show_f4("to_pointer_twice q", out2.v);
        to_self(&out);
        show_f4("to_self", out.v);
    }
    {
        /* Every byte around the misaligned member must survive. */
        struct { char pad[7]; struct Unaligned u; char tail[9]; } box;
        memset(&box, 0x5a, sizeof box);
        to_unaligned(&box.u, a);
        struct W got;
        memcpy(&got, &box.u.w, sizeof got);
        show_f4("to_unaligned", got.v);
        int intact = box.u.c == 0x5a && box.u.d == 0x5a;
        for (unsigned i = 0; i < sizeof box.pad; i++) intact &= box.pad[i] == 0x5a;
        for (unsigned i = 0; i < sizeof box.tail; i++) intact &= box.tail[i] == 0x5a;
        printf("to_unaligned intact    %d\n", intact);
    }
    {
        struct W t[4];
        memset(t, 0, sizeof t);
        to_element(t, 1, a);
        show_f4("to_element 0", t[0].v);
        show_f4("to_element 1", t[1].v);
        show_f4("to_element 2", t[2].v);
        show_f4("to_element 3", t[3].v);
    }
    to_global(a);
    show_f4("to_global", sink.v);
    {
        struct Q out = {{0}};
        q_to_pointer(&out, q);
        show_q2("q_to_pointer", out.v);
    }
    for (int n = 0; n < 5; n++) {
        char name[32];
        snprintf(name, sizeof name, "accumulate %d", n);
        show_f4(name, accumulate(a, n).v);
    }
    {
        struct W out = {{0}};
        printf("halves_apart           %g\n", halves_apart(&out, a));
        show_f4("halves_apart p", out.v);
    }

    show_f4("through_pointer", through_pointer(gv, a.v));
    show_f4("through_pointer_add", through_pointer_add(gv, a.v));
    show_f4("wrap_through_pointer", wrap_through_pointer(gw, a).v);
    show_f4("wrap_through_pointer2", wrap_through_pointer(wrap_chain, a).v);
    {
        struct W out = a;
        pointer_to_pointer(gw, &out);
        pointer_to_pointer(wrap_copy, &out);
        show_f4("pointer_to_pointer", out.v);
    }
    show_f4("through_table 0", through_table(0, a).v);
    show_f4("through_table 1", through_table(1, a).v);

    {
        union VL u;
        u.q[0] = 0x7fffffffffffff01ll;
        u.q[1] = -2;
        union VL r = vl_tail(u);
        printf("vl_tail                %llx %llx\n", (u64)r.q[0], (u64)r.q[1]);
        union VD d;
        d.d[0] = 1.5;
        d.d[1] = -8.25;
        union VD e = vd_tail(d);
        printf("vd_tail                %g %g\n", e.d[0], e.d[1]);
        struct Pair p = {0x1122334455667788ll, -0x0102030405060708ll};
        struct Pair s = pair_through(p);
        printf("pair_through           %llx %llx\n", (u64)s.a, (u64)s.b);
        s = pair_copy(p);
        printf("pair_copy              %llx %llx\n", (u64)s.a, (u64)s.b);
        pair_to_pointer(&s, s);
        printf("pair_to_pointer        %llx %llx\n", (u64)s.a, (u64)s.b);
        struct Mixed m = {2.25, -7};
        struct Mixed n = mixed_through(m);
        printf("mixed_through          %g %lld\n", n.d, n.l);
    }

#ifdef __SIZEOF_INT128__
    /* Low words with and without bit 63, high words likewise. */
    static const u64 words[] = {0, 1, 0x7fffffffffffffffull, 0x8000000000000000ull,
                                0xffffffffffffffffull, 0x0123456789abcdefull,
                                0xfedcba9876543210ull};
    u128 fold = 0;
    for (unsigned i = 0; i < sizeof words / sizeof words[0]; i++) {
        for (unsigned j = 0; j < sizeof words / sizeof words[0]; j++) {
            u128 x = ((u128)words[i] << 64) | words[j];
            u128 r = g128(x);
            if (rejoin(x) != r || rejoin_signed_shift(x) != r || wide_through(x) != r) {
                show_u128("rejoin differs for", x);
                return 1;
            }
            fold = fold * 31 + rejoin_sign_extended_low(x);
            fold = fold * 31 + rejoin_swapped(x);
            fold = fold * 31 + rejoin_two_values(x, ~x);
            fold = fold * 31 + rejoin_short_shift(x);
            fold = fold * 31 + rejoin_low_only(x);
        }
    }
    show_u128("rejoin", rejoin(((u128)0x8000000000000001ull << 64) | 0x8000000000000002ull));
    show_u128("sign_extended_low",
              rejoin_sign_extended_low(((u128)3 << 64) | 0x8000000000000002ull));
    show_u128("swapped", rejoin_swapped(((u128)3 << 64) | 5));
    show_u128("not rejoins", fold);
#endif
    printf("calls                  %ld\n", calls);
    return 0;
}
