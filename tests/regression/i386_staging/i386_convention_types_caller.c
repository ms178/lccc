#include "i386_convention_types_shared.h"

#define NOINLINE __attribute__((noinline))
/* The caller half: `main` answers with the number of the first call that
 * did not return what its callee computes from the arguments it was meant
 * to receive, and 0 when all did. */
NOINLINE static int via_struct(struct ops *o)
{
    return o->r3(1, 2, 3) + o->r2(1, 2, 3) + o->r1(1, 2, 3) + o->r0(1, 2, 3) + o->fc(1, 2, 3) + o->spelled(4, 5, 6);
}
NOINLINE static long long via_ll(struct ops *o) { return o->ll(0x100000002LL, 3, 0x400000005LL); }
NOINLINE static int via_big(struct ops *o)
{
    struct big r = o->big(7, 3);
    return r.v[0] * 10000 + r.v[1] * 1000 + r.v[2] * 100 + r.v[3] * 10 + r.v[4];
}
NOINLINE static int via_var(struct ops *o) { return o->var(3, 4, 5, 6); }
NOINLINE static int via_st(struct ops *o)
{
    struct pair p = {3, 4};
    return o->st(p, 5);
}
NOINLINE static double via_fp(struct ops *o) { return o->fp(1.5, 2, 2.5f, 3); }
NOINLINE static int via_local(void)
{
    rp3_t f = c_r3;
    rp0_t g = c_r0;
    fc_t h = c_fc;
    return f(7, 8, 9) + g(7, 8, 9) + h(7, 8, 9);
}
NOINLINE static int via_param(rp2_t f, rp1_t g) { return f(1, 2, 3) * 2 + g(4, 5, 6); }
NOINLINE static int via_cond(int k) { return (k ? the_ops.r3 : c_r3)(k, 2, 3); }
NOINLINE static int via_get(void) { return get3(1, 0)(9, 8, 7); }
NOINLINE static int via_holder(void) { return make_holder(3, 4)->f(1, 1, 1); }
NOINLINE static int via_cast(void *p) { return ((rp3_t)p)(2, 2, 2) + ((int RP(3) (*)(int, int, int))p)(3, 3, 3); }
NOINLINE static int via_array(void)
{
    rp3_t t[2] = {c_r3, c_r3};
    return t[1](5, 5, 5);
}
NOINLINE static int via_deref(void)
{
    rp3_t f = c_r3;
    return (*f)(6, 6, 6) + (**f)(1, 0, 0);
}

int main(void)
{
    if (via_struct(&the_ops) != 123 + 1123 + 2123 + 3123 + 4123 + 456) return 1;
    if (via_ll(&the_ops) != 0x100000002LL * 3 + 3 * 5 + 0x400000005LL * 7) return 2;
    if (via_big(&the_ops) != 7 * 10000 + 3 * 1000 + 10 * 100 + 4 * 10 + 21) return 3;
    if (via_var(&the_ops) != 456) return 4;
    if (via_st(&the_ops) != 345) return 5;
    if (via_fp(&the_ops) != 1.5 * 2 + 2 + 2.5 * 4 + 3 * 8) return 6;
    if (via_local() != 789 + 3789 + 4789) return 7;
    if (via_param(c_r2, c_r1) != 1123 * 2 + 2456) return 8;
    if (via_cond(0) != 23 || via_cond(1) != 123) return 9;
    if (via_get() != 987) return 10;
    if (via_holder() != 111) return 11;
    if (via_cast((void *)c_r3) != 222 + 333) return 12;
    if (via_array() != 555) return 13;
    if (via_deref() != 666 + 100) return 14;
    if (apply3(c_r3, 1, 2, 3) != 124) return 15;
    if (apply3_spelled(c_r3, 4, 5, 6) != 458) return 16;
    if (applyfc_spelled(c_fc, 7, 8, 9) != 4789 + 3) return 17;
    return 0;
}
