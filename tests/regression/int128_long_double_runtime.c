/* `__int128` to and from `long double`, converted at run time.

   A long double is the x87 format on x86-64, and libgcc converts it with
   the `xf` routines: `__floattixf` and `__floatuntixf` return in %st(0),
   `__fixxfti` and `__fixunsxfti` take their argument in memory. lccc called
   the `tf` routines, which are binary128's: the result of `__floattitf` was
   left in %xmm0 and the x87 image read afterwards was 0, for every value.
   A following conversion of that long double to an integer was an internal
   error ("F128->int cast reached the accumulator rail").

   Every operand is `volatile` or the parameter of a function that is not
   inlined, so each conversion is the emitted one. GCC is the oracle for the
   output. */
#include <stdio.h>

typedef __int128 i128;
typedef unsigned __int128 u128;

#define NOINLINE __attribute__((noinline))

NOINLINE static long double s2ld(i128 x) { return (long double)x; }
NOINLINE static long double u2ld(u128 x) { return (long double)x; }
NOINLINE static i128 ld2s(long double x) { return (i128)x; }
NOINLINE static u128 ld2u(long double x) { return (u128)x; }
NOINLINE static long ld_chain(i128 x) { return (long)(long double)x; }
NOINLINE static double ld_to_double(u128 x) { return (double)(long double)x; }
NOINLINE static float ld_to_float(i128 x) { return (float)(long double)x; }
NOINLINE static i128 round_trip(i128 x) { return (i128)(long double)x; }
NOINLINE static u128 uround_trip(u128 x) { return (u128)(long double)x; }
NOINLINE static long double sum(i128 a, u128 b, long double c) { return a + c + b; }
NOINLINE static int compare(i128 a, long double b) { return (a > b) + 2 * (a == b) + 4 * (a < b); }
/* the conversion between other live values: registers on both sides of the call */
NOINLINE static long double among(long p, double q, i128 x, long r, double s) {
    long double v = (long double)x;
    return v + p + q + r + s;
}
NOINLINE static i128 among_back(long p, double q, long double x, long r, double s) {
    i128 v = (i128)x;
    return v + p + (long)q + r + (long)s;
}

static void hex(u128 v) {
    printf("%016llx%016llx", (unsigned long long)(v >> 64), (unsigned long long)v);
}

int main(void) {
    volatile i128 one = 1, big = ((i128)1 << 100) + 12345;
    volatile i128 neg = -(((i128)1 << 126) + ((i128)1 << 62) + 1);
    volatile u128 above = (((u128)1) << 127) + (((u128)1) << 63) + 1; /* above an x87 midpoint */
    volatile u128 tie = (((u128)1) << 127) + (((u128)1) << 63);       /* the midpoint */
    volatile u128 all = ~(u128)0;
    volatile long double five = 5.9L, huge = 0x1.8p120L, minus = -0x1p100L, most = 0x1.fffffffffffffffep127L;

    printf("to    %La %La %La %La %La\n", s2ld(one), s2ld(-big), s2ld(neg), s2ld(0), s2ld(-one));
    printf("uto   %La %La %La %La\n", u2ld(above), u2ld(tie), u2ld(all), u2ld((u128)big * 3));
    printf("from  "); hex(ld2s(five)); printf(" "); hex(ld2s(minus)); printf(" "); hex(ld2s(-five));
    printf("\nufrom "); hex(ld2u(huge)); printf(" "); hex(ld2u(0.99L)); printf(" "); hex(ld2u(most));
    printf("\nchain %ld %a %a ", ld_chain(-big >> 50), ld_to_double(above), (double)ld_to_float(neg));
    hex(round_trip(neg)); printf(" "); hex(uround_trip(above));
    printf("\nsum   %La %d %d %d\n", sum(big, above, five), compare(big, 0x1p100L), compare(one, 1.0L),
           compare(neg, -1.0L));
    printf("among %La ", among(3, 0.5, big, -7, 0.25)); hex(among_back(3, 2.5, minus, -7, 4.25));
    printf("\n");

    /* in place: no call boundary of the program's own between the operand and the conversion */
    long double direct = (long double)big + (long double)above;
    i128 back = (i128)huge;
    u128 uback = (u128)most;
    printf("local %La ", direct); hex(back); printf(" "); hex(uback); printf("\n");
    return 0;
}
