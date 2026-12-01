/* `__int128` to and from `long double` and `__float128`, as constants.

   An integer converts to a floating type with one rounding, to nearest
   (C11 6.3.1.4p2). lccc's folds of a 128-bit integer cut the low bits off
   on the way to binary128, which is rounding toward zero, and reached a
   long double through binary128: 113 bits first, the 64 of the x87 format
   when the constant was written. 2^127 + 2^63 + 1 is above the midpoint of
   two long doubles; after the first step it is the midpoint, and the tie
   went down.

   Static assertions, static objects, and expressions folded in a function.
   GCC is the oracle for the output. */
#include <stdio.h>

typedef __int128 i128;
typedef unsigned __int128 u128;

static void hex(u128 v) {
    printf("%016llx%016llx", (unsigned long long)(v >> 64), (unsigned long long)v);
}

#define ABOVE ((((u128)1) << 127) + (((u128)1) << 63) + 1)   /* above an x87 midpoint */
#define TIE ((((u128)1) << 127) + (((u128)1) << 63))         /* the midpoint: to even */
#define TIE_UP ((((u128)1) << 127) + (((u128)3) << 63))      /* a midpoint that goes up */
#define NEG (-((((i128)1) << 126) + (((i128)1) << 62) + 1))

_Static_assert((long double)ABOVE > (long double)TIE, "one above the midpoint rounds up");
_Static_assert((long double)ABOVE == 0x1.0000000000000002p127L, "to the next long double");
_Static_assert((long double)TIE == 0x1p127L, "the midpoint rounds to even");
_Static_assert((long double)TIE_UP == 0x1.0000000000000004p127L, "and up to even");
_Static_assert((long double)NEG == -0x1.0000000000000002p126L, "a negative one the same way");
_Static_assert((long double)(((i128)1 << 100) + 1) == 0x1p100L, "below the midpoint");
_Static_assert((long double)(u128)-1 == 0x1p128L, "all ones rounds to 2^128");
_Static_assert((i128)0x1p100L == (i128)1 << 100, "back");
_Static_assert((u128)0x1.8p127L == (u128)3 << 126, "an unsigned result above 2^127");
_Static_assert((i128)-5.9L == -5, "toward zero");
_Static_assert((__float128)(((u128)1 << 127) + (1 << 14)) == 0x1p127q, "binary128: a tie to even");
_Static_assert((__float128)(((u128)1 << 127) + (3 << 14)) == 0x1.0000000000000000000000000002p127q,
               "binary128: a tie up to even");
_Static_assert((__float128)(((u128)1 << 127) + (1 << 14) + 1) == 0x1.0000000000000000000000000001p127q,
               "binary128: one above a tie");
_Static_assert((__float128)(i128)(((u128)1 << 127) - 1) == 0x1p127q, "binary128: 2^127 - 1");
_Static_assert((__float128)(u128)-1 == 0x1p128q, "binary128: all ones");
_Static_assert((float)(((i128)1 << 100) + ((i128)1 << 76) + 1) == 0x1.000002p100f, "float: one rounding");
_Static_assert((double)(u128)-1 == 0x1p128, "double: all ones");
_Static_assert(ABOVE + 0.0L == 0x1.0000000000000002p127L, "an operand of a long double operation");
_Static_assert((u128)-1 * 1.0 == 0x1p128, "an unsigned operand of a double operation");

static long double g_above = ABOVE, g_tie = TIE, g_neg = NEG;
static const long double c_above = (long double)ABOVE;
static __float128 g_quad = (__float128)(((u128)1 << 127) + (3 << 14));
static float g_float = (float)(((i128)1 << 100) + ((i128)1 << 76) + 1);
static i128 g_back = (i128)0x1.fffffffffffffffep126L;
static u128 g_uback = (u128)0x1.fffffffffffffffep127L;

int main(void) {
    /* folded where they stand */
    printf("to    %La %La %La\n", (long double)(((i128)1 << 100) + 12345), (long double)NEG,
           (long double)(i128)0);
    printf("uto   %La %La %La %La\n", (long double)ABOVE, (long double)TIE, (long double)TIE_UP,
           (long double)~(u128)0);
    printf("quad  %La %La\n", (long double)(__float128)(i128)(((u128)1 << 127) - 1),
           (long double)((__float128)(((u128)1 << 127) + (3 << 14)) - 0x1p127q));
    printf("from  "); hex((i128)5.9L); printf(" "); hex((i128)-0x1p100L); printf(" ");
    hex((u128)0x1.8p120L); printf("\n");

    /* reaching the conversion through the optimizer: locals that hold constants */
    i128 big = ((i128)1 << 100) + ((i128)1 << 76) + 1;
    u128 above = ABOVE;
    long double most = 0x1.fffffffffffffffep127L;
    printf("local %La %a %a ", (long double)above, (double)(float)big, (double)above);
    hex((u128)most); printf("\n");

    /* static objects */
    printf("obj   %La %La %La %La %La %a ", g_above, g_tie, g_neg, c_above,
           (long double)(g_quad - 0x1p127q), (double)g_float);
    hex(g_back); printf(" "); hex(g_uback); printf("\n");
    return 0;
}
