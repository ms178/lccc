/* Pure affine loops: wrapped equality, zero/one trips and effectful controls.
 * No system headers, so the same fixture can run in the freestanding i686
 * harness. The very long trips are executed only after codegen proves they
 * have become straight-line code; -O0 and the ablation run the short trips. */
int printf(const char *, ...);
typedef unsigned long long u64;
#define NOINLINE __attribute__((noinline))

NOINLINE unsigned cf_wrap_up(unsigned a) {
    unsigned i = ~0u - 6;
    while (i != 8) { a += 7; i += 3; }
    return a;
}
NOINLINE unsigned cf_wrap_down(unsigned a) {
    unsigned i = 4;
    while (i != ~0u - 3) { a += 7; i -= 2; }
    return a;
}
NOINLINE unsigned cf_signed_cross(unsigned a) {
    int i = 6;
    while (i != -6) { a += 7; i -= 3; }
    return a;
}
NOINLINE unsigned cf_long_odd(unsigned a) {
    unsigned i = 0;
    while (i != 1) { a += 7; i += 3; }
    return a;
}
NOINLINE unsigned cf_long_even(unsigned a) {
    unsigned i = 0;
    while (i != 2) { a += 7; i += 6; }
    return a;
}
NOINLINE u64 cf_long_64(u64 a) {
    u64 i = 0;
    while (i != 1) { a += 7; i += 3; }
    return a;
}
NOINLINE u64 cf_full_orbit(u64 a) {
    u64 i = 0;
    do { a += 7; ++i; } while (i != 0);
    return a;
}
NOINLINE unsigned cf_rotated(unsigned a) {
    unsigned i = ~0u - 6;
    do { a -= 7; i += 3; } while (i != 8);
    return a + i;
}
NOINLINE unsigned cf_zero(unsigned a) {
    unsigned i = 7;
    while (i < 3) { a += 7; ++i; }
    return a;
}
NOINLINE unsigned cf_once(unsigned a) {
    unsigned i = 7;
    do { a += 7; ++i; } while (i < 3);
    return a;
}
NOINLINE unsigned cf_narrow(unsigned a) {
    unsigned char i = 250;
    do { a += 7; ++i; } while (i != 6);
    return a;
}
/* The bound is not in the IV's residue class. Never call this function. */
NOINLINE unsigned cf_unreachable(unsigned a) {
    unsigned i = 0;
    while (i != 3) { a += 7; i += 6; }
    return a;
}
volatile unsigned cf_reads, cf_calls;
NOINLINE unsigned cf_effect(unsigned a) {
    unsigned i = ~0u - 6;
    while (i != 8) { ++cf_reads; a += 7; i += 3; }
    return a;
}
static NOINLINE void cf_touch(void) { ++cf_calls; }
NOINLINE unsigned cf_call(unsigned a) {
    unsigned i = ~0u - 6;
    while (i != 8) { cf_touch(); a += 7; i += 3; }
    return a;
}

static u64 hash = 0xcbf29ce484222325ull;
#define CHECK(F, A, E) do { \
    u64 actual = F(A), expected = (E); \
    if (actual != expected) { \
        printf("FAIL %s %llx %llx\n", #F, actual, expected); return 1; \
    } \
    hash = (hash ^ actual) * 0x100000001b3ull; \
} while (0)

int main(void) {
    static const unsigned edges[] = {0, 1, 127, 255, 256, 0x7fffffffu, 0x80000000u, ~0u};
    unsigned state = 0x12345678u;
    for (unsigned n = 0; n < 520; ++n) {
        state = state * 1664525u + 1013904223u;
        unsigned a = n < 8 ? edges[n] : state;
        unsigned reads = cf_reads, calls = cf_calls;
        CHECK(cf_wrap_up, a, a + 35u);
        CHECK(cf_wrap_down, a, a + 28u);
        CHECK(cf_signed_cross, a, a + 28u);
        CHECK(cf_rotated, a, a - 35u + 8u);
        CHECK(cf_zero, a, a);
        CHECK(cf_once, a, a + 7u);
        CHECK(cf_narrow, a, a + 84u);
        CHECK(cf_effect, a, a + 35u);
        CHECK(cf_call, a, a + 35u);
        if (cf_reads != reads + 5u || cf_calls != calls + 5u) return 2;
#ifdef CLOSED_FORM_LONG_TRIPS
        CHECK(cf_long_odd, a, a + 0xaaaaaaadu);
        CHECK(cf_long_even, a, a + 0x2aaaaaadu);
        u64 wide = ((u64)a << 32) | state;
        CHECK(cf_long_64, wide, wide + 0xaaaaaaaaaaaaaaadull);
        CHECK(cf_full_orbit, wide, wide);
#endif
    }
    printf("%llx %u %u\n", hash, cf_reads, cf_calls);
    return 0;
}
