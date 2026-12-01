#include <stdarg.h>
#include "i386_convention_types_shared.h"

int RP(3) c_r3(int a, int b, int c) { return a * 100 + b * 10 + c; }
int RP(2) c_r2(int a, int b, int c) { return a * 100 + b * 10 + c + 1000; }
int RP(1) c_r1(int a, int b, int c) { return a * 100 + b * 10 + c + 2000; }
int RP(0) c_r0(int a, int b, int c) { return a * 100 + b * 10 + c + 3000; }
int FC c_fc(int a, int b, int c) { return a * 100 + b * 10 + c + 4000; }
long long RP(3) c_ll(long long a, int b, long long c) { return a * 3 + b * 5 + c * 7; }
struct big RP(3) c_big(int a, int b)
{
    struct big r = {{a, b, a + b, a - b, a * b}};
    return r;
}
int RP(3) c_var(int n, ...)
{
    va_list ap;
    int s = 0;
    va_start(ap, n);
    for (int i = 0; i < n; i++)
        s = s * 10 + va_arg(ap, int);
    va_end(ap);
    return s;
}
int RP(3) c_st(struct pair p, int k) { return p.a * 100 + p.b * 10 + k; }
double RP(3) c_fp(double x, int i, float y, int j) { return x * 2 + i + y * 4 + j * 8; }
struct ops the_ops = {c_r3, c_r2, c_r1, c_r0, c_fc, c_ll, c_big, c_var, c_st, c_fp, c_r3};
int RP(0) apply3(rp3_t f, int a, int b, int c) { return f(a, b, c) + 1; }
int RP(0) apply3_spelled(int RP(3) (*f)(int, int, int), int a, int b, int c) { return f(a, b, c) + 2; }
int RP(1) applyfc_spelled(int FC (*f)(int, int, int), int a, int b, int c) { return f(a, b, c) + 3; }
RP(2) rp3_t get3(int which, int unused)
{
    (void)unused;
    return which ? c_r3 : 0;
}
static struct holder the_holder = {c_r3};
RP(0) struct holder *make_holder(int a, int b) { return a + b == 7 ? &the_holder : 0; }
