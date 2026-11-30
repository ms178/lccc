/* Function types that carry a calling convention, on both sides of a link.
 *
 * `regparm(N)` and `fastcall` are part of a function's type: a call through
 * a pointer passes its arguments by the pointer's type, whichever compiler
 * compiled the function it reaches.  The callee half defines one function
 * per convention and a table of pointers to them; the caller half calls
 * each through every kind of pointer type it can write.  With both halves
 * from one compiler a convention that is ignored on both sides still runs.
 *
 * Every function names its convention, so the pair means the same under
 * `-mregparm=3`, where `regparm(0)` is the one that differs from the
 * unit's own, and no C library function is called (a C library is not
 * compiled with `-mregparm=3`).
 */
#define RP(n) __attribute__((regparm(n)))
#define FC __attribute__((fastcall))
struct pair { int a, b; };
struct big { int v[5]; };
typedef int RP(3) (*rp3_t)(int, int, int);
typedef int RP(2) (*rp2_t)(int, int, int);
typedef int RP(1) (*rp1_t)(int, int, int);
typedef int RP(0) (*rp0_t)(int, int, int);
typedef int FC (*fc_t)(int, int, int);
typedef long long RP(3) (*rpll_t)(long long, int, long long);
typedef struct big RP(3) (*rpbig_t)(int, int);
typedef int RP(3) (*rpvar_t)(int, ...);
typedef int RP(3) (*rpstruct_t)(struct pair, int);
typedef double RP(3) (*rpfp_t)(double, int, float, int);
struct ops {
    rp3_t r3;
    rp2_t r2;
    rp1_t r1;
    rp0_t r0;
    fc_t fc;
    rpll_t ll;
    rpbig_t big;
    rpvar_t var;
    rpstruct_t st;
    rpfp_t fp;
    int RP(3) (*spelled)(int, int, int);
};
extern struct ops the_ops;
int RP(3) c_r3(int, int, int);
int RP(2) c_r2(int, int, int);
int RP(1) c_r1(int, int, int);
int RP(0) c_r0(int, int, int);
int FC c_fc(int, int, int);
long long RP(3) c_ll(long long, int, long long);
struct big RP(3) c_big(int, int);
int RP(3) c_var(int, ...);
int RP(3) c_st(struct pair, int);
double RP(3) c_fp(double, int, float, int);
/* Functions that take or return such a pointer have the convention they
 * are declared with, not the pointer's. */
int RP(0) apply3(rp3_t f, int a, int b, int c);
int RP(0) apply3_spelled(int RP(3) (*f)(int, int, int), int a, int b, int c);
int RP(1) applyfc_spelled(int FC (*f)(int, int, int), int a, int b, int c);
RP(2) rp3_t get3(int which, int unused);
RP(0) struct holder { int RP(3) (*f)(int, int, int); } *make_holder(int a, int b);
