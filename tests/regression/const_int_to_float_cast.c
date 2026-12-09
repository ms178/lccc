/* A constant integer converted to a floating type keeps its value: every
   bit of it, and its sign.

   The analyzer's constant evaluator cut the integer to the width of the
   target before converting it, so a `float` saw 32 bits and no sign:
   `(float)-1` was 4294967296.0f, `(float)-1 > 0` was 1, a `case
   (int)(float)-7:` was `case 2147483647:` and `(float)0x100000001LL` was 1.
   It also walked a chain of casts as if every cast on the way were an
   integer of the cast's size, so `(long)(int)(long double)5.9L` was 0 and
   `(long)(int)(float)16777217` kept the bit a `float` rounds away.

   Static assertions, enumerators, bit-field widths, `case` labels and
   static initializers take the evaluator's answer directly; the expressions in `main` are folded by it and compared against the same
   conversion of a `volatile` operand done at run time. GCC is the oracle
   for the printed values. */
#include <stdio.h>

#define SA(e) _Static_assert(e, #e)

/* The sign survives. */
SA((float)-1 < 0);
SA((float)-1 == -1);
SA(!((float)-1 > 0));
SA((float)(signed char)-128 == -128);
SA((float)(short)-32768 == -32768);
SA((float)(-2147483647 - 1) == -2147483648.0f);
SA((float)-9223372036854775807LL < -9.2e18f);
SA((double)-1 < 0);
SA((long double)-1 < 0);

/* The bits above the target's width survive. */
SA((float)0x100000001LL == 4294967296.0f);
SA((float)0x7fffffffffffffffLL == 9223372036854775808.0f);
SA((float)0x100000000LL > 4.0e9f);
SA((float)(1LL << 40) == 1099511627776.0f);

/* An unsigned source is positive, whatever its top bit. */
SA((float)0xffffffffu == 4294967296.0f);
SA((float)0x80000000u == 2147483648.0f);
SA((float)0xffffffffffffffffULL == 18446744073709551616.0f);
SA((float)0x8000000000000000ULL == 9223372036854775808.0f);
SA((float)(unsigned char)200 == 200);
SA((float)(unsigned short)65535 == 65535);
SA((double)0xffffffffffffffffULL == 18446744073709551616.0);
SA((long double)0xffffffffffffffffULL > 18446744073709551614.0L);

/* One rounding, to nearest even, from the integer itself. */
SA((float)16777217 == 16777216);
SA((float)16777219 == 16777220);
SA((float)-16777217 == -16777216);
/* 2^60 + 2^36 + 1 is above the midpoint of two floats; a detour through
   double drops the 1 and then rounds the tie the other way. */
SA((float)0x1000001000000001LL == 0x1.000002p+60f);
SA((float)0x1000001000000000LL == 0x1p+60f);
SA((float)0x1000003000000000LL == 0x1.000004p+60f);
SA((double)9007199254740993LL == 9007199254740992.0);
SA((double)9007199254740995LL == 9007199254740996.0);

/* A chain: each cast converts the value the one inside it gave. */
SA((int)(float)-7 == -7);
SA((long long)(float)0x100000001LL == 0x100000000LL);
SA((int)(float)16777217 == 16777216);
SA((long)(int)(float)16777217 == 16777216);
SA((long)(int)(float)3.7 == 3);
SA((long)(int)(double)-2.5 == -2);
SA((long)(int)(long double)5.9L == 5);
SA((long)(short)(float)-7 == -7);
SA((long long)(float)3000000000u == 3000000000LL);
SA((unsigned)(long long)(float)0x100000001LL == 0);
SA((long)(int)(unsigned)(float)7 == 7);
SA((int)(double)(float)16777217 == 16777216);
SA((int)(float)(double)(float)-3 == -3);

enum {
    E_NEG = (int)(float)-7,
    E_RND = (int)(float)16777217,
    E_CHAIN = (long)(int)(float)3.7,
    E_LD = (long)(int)(long double)5.9L,
    E_GT = (float)-1 > 0,
    E_LT = (float)-1 < 0,
    E_U = (float)0x80000000u > 0,
    E_WIDE = (float)0x100000001LL > 2
};

static float s_neg = (float)-1;
static float s_wide = (float)0x100000001LL;
static float s_uns = (float)0xffffffffu;
static double s_dneg = (double)-1;
static double s_dround = (double)(float)16777217;
static int s_cmp = (int)((float)-1 > 0);
static int s_chain = (int)(float)-7;
static long s_ld = (long)(int)(long double)5.9L;
static long long s_ll = (long long)(float)0x100000001LL;

static struct { unsigned width : (int)(float)5; unsigned rest : 27; } field = {31, 0};

static int label(int x) {
    switch (x) {
    case (int)(float)-7:
        return 1;
    case (int)(float)16777217:
        return 2;
    case 2147483647:
        return 3;
    case (int)((float)-1 > 0):
        return 4;
    case (int)(long long)(float)0x100000001LL == 0 ? 11 : 12:
        return 5;
    default:
        return 0;
    }
}

/* The folded conversion and the same one of a volatile operand. Both
   results go through memory: on i686 a value left on the x87 stack keeps
   more precision than its type has. */
#define BOTH(T, IT, v)                                                     \
    do {                                                                   \
        volatile IT run_ = (v);                                            \
        volatile T folded_ = (T)(v);                                       \
        volatile T ran_ = (T)run_;                                         \
        T f_ = folded_, r_ = ran_;                                         \
        printf("%-40s %-22a %s\n", "(" #T ")" #v, (double)f_,             \
               f_ == r_ ? "same" : "DIFFERS");                             \
        bad += !(f_ == r_);                                                \
    } while (0)

int main(void) {
    int bad = 0;

    BOTH(float, int, -1);
    BOTH(float, int, -2147483647 - 1);
    BOTH(float, int, 16777217);
    BOTH(float, int, -16777219);
    BOTH(float, unsigned, 0xffffffffu);
    BOTH(float, unsigned, 0x80000001u);
    BOTH(float, long long, 0x100000001LL);
    BOTH(float, long long, -0x100000001LL);
    BOTH(float, long long, 0x7fffffffffffffffLL);
    BOTH(float, long long, -0x7fffffffffffffffLL - 1);
    BOTH(float, unsigned long long, 0xffffffffffffffffULL);
    BOTH(float, unsigned long long, 0x8000008000000001ULL);
    BOTH(float, signed char, -128);
    BOTH(float, unsigned char, 255);
    BOTH(float, short, -32768);
    BOTH(float, unsigned short, 65535);
    BOTH(float, long, -5L);
    BOTH(float, unsigned long, 3000000000UL);
    BOTH(double, int, -1);
    BOTH(double, long long, 9007199254740993LL);
    BOTH(double, long long, -9007199254740995LL);
    BOTH(double, unsigned long long, 0xffffffffffffffffULL);
    BOTH(double, unsigned long long, 0x8000000000000401ULL);
    BOTH(long double, int, -1);
    BOTH(long double, unsigned long long, 0xffffffffffffffffULL);
    BOTH(long double, long long, -0x7fffffffffffffffLL - 1);

    printf("enum %d %d %d %d %d %d %d %d\n", E_NEG, E_RND, E_CHAIN, E_LD, E_GT, E_LT, E_U, E_WIDE);
    printf("static %a %a %a %a %a %d %d %ld %lld\n", (double)s_neg, (double)s_wide,
           (double)s_uns, s_dneg, s_dround, s_cmp, s_chain, s_ld, s_ll);
    printf("field %u\n", (unsigned)field.width);
    printf("labels %d %d %d %d %d %d\n", label(-7), label(16777216), label(2147483647), label(0),
           label(12), label(11));
    printf("compare %d %d %d %d\n", (float)-1 > 0, (float)-1 == -1, (float)0xffffffffu > 0,
           (float)0x100000001LL == 1);
    printf("%s\n", bad ? "FAIL" : "ok");
    return bad != 0;
}
