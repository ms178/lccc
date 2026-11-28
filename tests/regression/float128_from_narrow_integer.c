/* `_Float128` from an integer narrower than the routine that converts it.

   libgcc's `__floatsitf` and `__floatunsitf` take an `int`, `__floatditf`
   and `__floatunditf` a `long long`. lccc handed them the operand as it
   was: a `signed char` or an `unsigned short` in a register whose upper
   bits were whatever the last instruction left there, and, on i686, a
   32-bit `long` where the routine reads 64 bits.

       signed char c = -128;
       (_Float128)(unsigned short)c       was 4294967168, not 65408
       (_Float128)(signed char)(unsigned char)200    was 200, not -56

   The operands are `volatile`, so every conversion is the emitted one.
   GCC is the oracle for the output. */
#include <stdio.h>

static void show(const char *what, __float128 v) {
    /* A long double holds every value here exactly. */
    printf("%-28s %La\n", what, (long double)v);
}

#define NOINLINE __attribute__((noinline))

NOINLINE static __float128 from_sc(signed char x) { return x; }
NOINLINE static __float128 from_uc(unsigned char x) { return x; }
NOINLINE static __float128 from_ss(short x) { return x; }
NOINLINE static __float128 from_us(unsigned short x) { return x; }
NOINLINE static __float128 from_bool(_Bool x) { return x; }
NOINLINE static __float128 from_l(long x) { return x; }
NOINLINE static __float128 from_ul(unsigned long x) { return x; }
NOINLINE static __float128 from_ll(long long x) { return x; }
NOINLINE static __float128 from_ull(unsigned long long x) { return x; }
/* a conversion inside a wider computation: the upper bits are not zero */
NOINLINE static __float128 narrowed(long long wide) { return (__float128)(unsigned short)wide; }
NOINLINE static __float128 narrowed_signed(long long wide) { return (__float128)(signed char)wide; }

int main(void) {
    volatile signed char sc = -128;
    volatile unsigned char uc = 200;
    volatile short ss = -32768;
    volatile unsigned short us = 65535;
    volatile int si = -2147483647 - 1;
    volatile unsigned ui = 4294967295u;
    volatile long sl = -2147483647L - 1;
    volatile unsigned long ul = 4294967295UL;
    volatile long long sll = -9007199254740993LL;
    volatile unsigned long long ull = 18446744073709551615ULL;
    volatile _Bool b = 1;

    show("(unsigned short)sc", (__float128)(unsigned short)sc);
    show("(signed char)uc", (__float128)(signed char)uc);
    show("(short)us", (__float128)(short)us);
    show("(unsigned char)sc", (__float128)(unsigned char)sc);
    show("(unsigned short)si", (__float128)(unsigned short)si);
    show("(signed char)ui", (__float128)(signed char)ui);
    show("(unsigned char)sll", (__float128)(unsigned char)sll);
    show("(short)ull", (__float128)(short)ull);
    show("sc", (__float128)sc);
    show("uc", (__float128)uc);
    show("ss", (__float128)ss);
    show("us", (__float128)us);
    show("b", (__float128)b);
    show("si", (__float128)si);
    show("ui", (__float128)ui);
    show("sl", (__float128)sl);
    show("ul", (__float128)ul);
    show("(long)ui", (__float128)(long)ui);
    show("(unsigned long)si", (__float128)(unsigned long)si);
    show("sll", (__float128)sll);
    show("ull", (__float128)ull);
    show("from_sc", from_sc(sc));
    show("from_uc", from_uc(uc));
    show("from_ss", from_ss(ss));
    show("from_us", from_us(us));
    show("from_bool", from_bool(b));
    show("from_l", from_l(sl));
    show("from_ul", from_ul(ul));
    show("from_ll", from_ll(sll));
    show("from_ull", from_ull(ull));
    show("narrowed", narrowed(0x123456789abcdef0LL));
    show("narrowed_signed", narrowed_signed(0x123456789abcdef0LL));
    return 0;
}
