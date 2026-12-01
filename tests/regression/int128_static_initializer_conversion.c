/* A static object of a 128-bit integer type initialized with a narrower
   integer, and a static floating object initialized with a 128-bit one.

   An initializer converts as if by assignment (C11 6.7.9p11), and an
   integer widens by the signedness of its own type (6.3.1.3). In a static
   object lccc widened by the target's:

       unsigned __int128 x = -1;                    was 2^64 - 1
       __int128 y = 0xffffffffffffffffULL;          was -1

   and converted a 128-bit integer to a floating type from its low half:

       double d = (unsigned __int128)1 << 127;      was 0.0
       float  f = -((__int128)1 << 100);            was 0.0f

   Objects with automatic storage were right, and are here as the control.
   GCC is the oracle for the output. */
#include <stdio.h>

typedef unsigned __int128 u128;
typedef __int128 i128;

static void hex(u128 v) {
    printf("%016llx%016llx ", (unsigned long long)(v >> 64), (unsigned long long)v);
}

#define ABOVE ((((u128)1) << 127) + (((u128)1) << 63) + 1)

/* scalars */
u128 su_m1 = -1;
u128 su_char = (signed char)-128;
u128 su_ll = -5LL;
u128 su_u = 4294967295u;
i128 si_ull = 0xffffffffffffffffULL;
i128 si_top = 0x8000000000000000ULL;
i128 si_m1 = -1;
static const u128 cu = -1;
static const i128 ci = 0xffffffffffffffffULL;
float sf = ~(u128)0 >> 1;
float sf_neg = -((i128)1 << 100);
double sd = ((u128)1 << 127) + 5;
static const double sd_neg = -((i128)1 << 100);
long double sl = ABOVE;
long double sl_neg = -(((i128)1 << 126) + ((i128)1 << 62) + 1);
__float128 sq = ((u128)1 << 127) + 5;

/* arrays */
u128 ua[3] = {-1, (signed char)-128, -5LL};
i128 ia[2] = {0xffffffffffffffffULL, 0x8000000000000000ULL};
float fa[4] = {(i128)1 << 100, 0xffffffffffffffffULL, -((i128)1 << 90), 16777217};
double da[3] = {(u128)1 << 127, 0xffffffffffffffffULL, 9007199254740993LL};
long double la[3] = {ABOVE, 0xffffffffffffffffULL, -1};
u128 nested[2][2] = {{-1, 2}, {[1] = -7}};

/* members */
struct S {
    char c;
    u128 u;
    i128 i;
    double d;
    float f;
    long double l;
    unsigned long long ul;
    long long sl;
    unsigned un;
};
struct S s = {1, -1, 0xffffffffffffffffULL, (u128)1 << 127, 16777217, 0xffffffffffffffffULL,
              18446744073709551615.0L, 9007199254740993.0L, 4294967295.0L};
struct S t = {.u = (short)-2,
              .i = 0x8000000000000001ULL,
              .d = -((i128)1 << 100),
              .f = (u128)1 << 120,
              .l = ((i128)1 << 126) + ((i128)1 << 62) + 1,
              .ul = 1e19,
              .sl = -9007199254740993.0L,
              .un = 3000000000.0f};
struct S arr[2] = {[1] = {.u = -1, .f = 0xffffffffffffffffULL, .d = 0xfffffffffffffc00ULL}};
union U {
    u128 u;
    float f;
} un = {-3};

static void members(const struct S *p) {
    hex(p->u);
    hex(p->i);
    printf("%a %a %La %llu %lld %u\n", p->d, (double)p->f, p->l, p->ul, p->sl, p->un);
}

int main(void) {
    hex(su_m1); hex(su_char); hex(su_ll); hex(su_u); printf("\n");
    hex(si_ull); hex(si_top); hex(si_m1); hex(cu); hex(ci); printf("\n");
    printf("%a %a %a %a %La %La %La\n", (double)sf, (double)sf_neg, sd, sd_neg, sl, sl_neg,
           (long double)sq);
    hex(ua[0]); hex(ua[1]); hex(ua[2]); hex(ia[0]); hex(ia[1]); printf("\n");
    printf("%a %a %a %a | %a %a %a | %La %La %La\n", (double)fa[0], (double)fa[1], (double)fa[2],
           (double)fa[3], da[0], da[1], da[2], la[0], la[1], la[2]);
    hex(nested[0][0]); hex(nested[0][1]); hex(nested[1][0]); hex(nested[1][1]); hex(un.u);
    printf("\n");
    members(&s);
    members(&t);
    members(&arr[1]);

    /* the control: the same initializers, automatic storage */
    u128 lu[3] = {-1, (signed char)-128, -5LL};
    i128 li = 0xffffffffffffffffULL;
    float lf = -((i128)1 << 100);
    double ld = ((u128)1 << 127) + 5;
    long double ll = ABOVE;
    struct S ls = {.u = -1, .i = 0x8000000000000001ULL, .f = 0xffffffffffffffffULL, .d = (u128)1 << 127};
    hex(lu[0]); hex(lu[1]); hex(lu[2]); hex(li); printf("%a %a %La\n", (double)lf, ld, ll);
    members(&ls);
    return 0;
}
