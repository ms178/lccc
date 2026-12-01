/* A constant operation with a floating operand converts its operands to the
   common type first (C11 6.3.1.8), and a long double is compared as a long
   double.

   The constant evaluator took every integer operand for a signed `double`
   and compared long doubles through `double`:

     0xffffffffffffffffULL * 1.0     was -1.0
     16777217 + 0.0f                 kept the bit a float does not have
     1 / 3.0f == 1.0f / 3.0f         was 0
     9007199254740993LL + 0.0L       lost its last bit
     1.0L + 0x1p-63L != 1.0L         was 0
     1e-4950L && 1                   was 0

   Static assertions and enumerators take the evaluator's answer; the
   expressions printed in `main` are folded by it and by the code generator's
   own folders, next to the same operation on `volatile` operands. GCC is the
   oracle for the output. */
#include <stdio.h>

#define SA(e) _Static_assert(e, #e)

/* An unsigned integer beside a floating operand is not read as signed. */
SA(0xffffffffffffffffULL * 1.0 > 0);
SA(0xffffffffffffffffULL * 1.0 == 18446744073709551616.0);
SA(0x8000000000000000ULL + 0.0f > 0);
SA(0xffffffffffffffffULL + 0.0f == 18446744073709551616.0f);
SA(4294967295u + 0.0 == 4294967295.0);
SA(4294967295u + 0.0f == 4294967296.0f);
SA(0.0 + 0x8000000000000000ULL == 9223372036854775808.0);
SA(-1 + 0.0f < 0);
SA(-1LL * 1.0 == -1.0);

/* Beside a float the operation is a float operation. */
SA(16777217 + 0.0f == 16777216.0f);
SA(16777217 + 0.0f != 16777217.0);
SA(16777217u * 1.0f == 16777216.0f);
SA(0x100000001LL * 1.0f == 4294967296.0f);
SA(0x1000001000000001LL + 0.0f == 0x1.000002p+60f);
SA(1 / 3.0f == 1.0f / 3.0f);
SA(0.1f * 3 == 0.1f * 3.0f);
SA(16777216.0f + 1 == 16777216.0f);
SA((16777217 + 0.0f) / 3 == 16777216.0f / 3);
SA(16777217 == 16777216.0f);
SA(sizeof(16777217 + 0.0f) == sizeof(float));

/* Beside a double it is a double operation. */
SA(16777217 + 0.0 == 16777217.0);
SA(16777216.0f + 1.0 == 16777217.0);
SA(9007199254740993LL + 0.0 == 9007199254740992.0);
SA(1 / 3.0 != 1 / 3.0f);

/* A long double is compared, and tested for zero, in its own format. */
SA(18446744073709551615.0L > 18446744073709551614.0L);
SA(18446744073709551615.0L != 18446744073709551616.0L);
SA(1.0L + 0x1p-63L != 1.0L);
SA(1.0L + 0x1p-63L > 1.0L);
SA(0x1.0000000000000002p0L > 1.0L);
SA(1e-4950L > 0);
SA(1e-4950L != 0);
SA(1e-4950L && 1);
SA(1e-4950L || 0);
SA(!!1e-4950L);
SA((1e-4950L ? 3 : 4) == 3);
SA(!(0.0L && 1e-4950L));

/* An integer beside a long double converts exactly. */
SA(0xfffffffffffffffeULL + 1.0L == 18446744073709551615.0L);
SA(0xffffffffffffffffULL * 1.0L > 18446744073709551614.0L);
SA(9007199254740993LL + 0.0L == 9007199254740993.0L);
SA(-9223372036854775807LL - 1 + 0.0L == -9223372036854775808.0L);
SA(9223372036854775807LL + 0.0L != 9223372036854775808.0L);

/* Unsigned results keep their value when they are widened or converted. */
SA((long long)(0u - 1) == 4294967295LL);
SA((long long)~0u == 4294967295LL);
SA((long long)(1u << 31) == 2147483648LL);
SA((long long)-1u == 4294967295LL);
SA((long long)(2000000000u * 2u) == 4000000000LL);
SA((long long)(1 ? 0u - 1 : 0u) == 4294967295LL);
SA((long long)(0x80000000u + 0x7fffffffu) == 4294967295LL);
SA((double)(0u - 1) == 4294967295.0);
SA((double)~0u == 4294967295.0);
SA((float)(0u - 1) == 4294967296.0f);
SA((long double)(0u - 1) == 4294967295.0L);
SA((double)(0ull - 1) == 18446744073709551616.0);
SA((double)(unsigned char)-1 == 255.0);
SA((double)(unsigned short)-1 == 65535.0);
SA((long long)(unsigned)2147483648.0 == 2147483648LL);
SA((double)(unsigned)3000000000.0 == 3000000000.0);
SA((unsigned long long)(unsigned)2147483648.5 == 2147483648ULL);
SA((long long)(unsigned)3000000000.0f == 3000000000LL);

enum {
    E_UMUL = 0xffffffffffffffffULL * 1.0 > 0,
    E_FADD = 16777217 + 0.0f == 16777216.0f,
    E_FDIV = 1 / 3.0f == 1.0f / 3.0f,
    E_LCMP = 18446744073709551615.0L > 18446744073709551614.0L,
    E_TINY = 1e-4950L && 1,
    E_NOT = !1e-4950L,
    E_LINT = 9007199254740993LL + 0.0L == 9007199254740993.0L,
    E_WIDE = (long long)(unsigned)2147483648.0 == 2147483648LL
};

static double s_umul = 0xffffffffffffffffULL * 1.0;
static double s_fadd = 16777217 + 0.0f;
static float s_fmul = 0.1f * 3;
static float s_fdiv = 1 / 3.0f;
static long double s_lint = 9007199254740993LL + 0.0L;
static long double s_lmax = 0xfffffffffffffffeULL + 1.0L;
static int s_lcmp = 1.0L + 0x1p-63L != 1.0L;
static int s_tiny = 1e-4950L && 1;
static long long s_wide = (long long)(unsigned)2147483648.0f;

int main(void) {
    volatile unsigned long long um = 0xffffffffffffffffULL;
    volatile int vi = 16777217, one = 1, three = 3;
    volatile long long odd = 9007199254740993LL;
    volatile float fz = 0.0f, f3 = 3.0f, tenth = 0.1f;
    volatile long double lz = 0.0L, l1 = 1.0L, ltiny = 1e-4950L, leps = 0x1p-63L;

    printf("enum %d %d %d %d %d %d %d %d\n", E_UMUL, E_FADD, E_FDIV, E_LCMP, E_TINY, E_NOT, E_LINT,
           E_WIDE);
    printf("static %a %a %a %a %La %La %d %d %lld\n", s_umul, s_fadd, (double)s_fmul,
           (double)s_fdiv, s_lint, s_lmax, s_lcmp, s_tiny, s_wide);
    printf("folded %a %a %a %a %La %d %d\n", 0xffffffffffffffffULL * 1.0, (double)(16777217 + 0.0f),
           (double)(0.1f * 3), (double)(1 / 3.0f), 9007199254740993LL + 0.0L, 1.0L + 0x1p-63L != 1.0L,
           1e-4950L && 1);
    printf("run    %a %a %a %a %La %d %d\n", um * 1.0, (double)(vi + fz), (double)(tenth * three),
           (double)(one / f3), odd + lz, l1 + leps != l1, ltiny && one);
    return 0;
}
