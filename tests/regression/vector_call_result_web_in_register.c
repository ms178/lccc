/* A vector call result that is joined with another one (`v = c ? f() : g();`)
   and then read by a vector operation lives in an XMM register: the join is a
   copy web of the two results, and the allocator homes the web where its
   vector reader wants it.  Every OTHER reader of that web has to read the
   register too, and all 128 bits of it.

   Three of them did not:

     * a copy into a second variable read both halves as `movq %xmm15, %rax;
       xorl %edx, %edx` -- the upper half of the vector became zero
       (`reg_to_reg`, `reg_to_slot`: lccc printed `21 -20` where GCC prints
       `21 42`);
     * `return v;` asked for the value's stack slot, which a register-homed
       value does not have, and the compiler stopped with "internal error:
       16-byte SSE scalar v34 has no stack slot" (`reg_returned`);
     * the same pair read serves a value reinterpreted as two integers or as
       an `__int128` (`reg_halves`, `reg_as_int128`).

   The functions are noinline and the selector is a run-time value, so the
   webs survive to code generation at every optimisation level.  */
#include <stdio.h>

typedef double d2 __attribute__((vector_size(16)));
typedef float f4 __attribute__((vector_size(16)));
typedef unsigned long long q2 __attribute__((vector_size(16)));

d2 K1 = {1.0, 2.0}, K2 = {10.0, 20.0};
f4 F1 = {1.0f, 2.0f, 3.0f, 4.0f}, F2 = {10.0f, 20.0f, 30.0f, 40.0f};

__attribute__((noinline)) d2 c1(d2 a, d2 b) { return a * 3.0 + b; }
__attribute__((noinline)) f4 cf(f4 a, f4 b) { return a * 3.0f + b; }
__attribute__((noinline)) q2 cq(q2 a, q2 b) { return a * 3 + b; }
__attribute__((noinline)) void ext(void) { }

/* The web is copied into another web that also has a register. */
__attribute__((noinline)) d2 reg_to_reg(int a, d2 *out)
{
    d2 v;
    if (a & 1) v = c1(K1, K2); else v = c1(K2, K1);
    d2 t;
    if (a & 2) t = v; else t = K1;
    *out = v + K2;
    return t - K2;
}

/* The web is copied into one that lives in memory: it is live across a call. */
__attribute__((noinline)) d2 reg_to_slot(int a, d2 *out)
{
    d2 v;
    if (a & 1) v = c1(K1, K2); else v = c1(K2, K1);
    d2 t;
    if (a & 2) t = v; else t = K1;
    *out = v + K2;
    ext();
    return t - K2;
}

__attribute__((noinline)) f4 reg_to_slot_f4(int a, f4 *out)
{
    f4 v;
    if (a & 1) v = cf(F1, F2); else v = cf(F2, F1);
    f4 t;
    if (a & 2) t = v; else t = F1;
    *out = v * F2;
    ext();
    return t - F2;
}

/* The web is returned as it is. */
__attribute__((noinline)) d2 reg_returned(int a, d2 *out)
{
    d2 v;
    if (a & 1) v = c1(K1, K2); else v = c1(K2, K1);
    *out = v + K2;
    return v;
}

/* The web is read as two 64-bit halves. */
__attribute__((noinline)) unsigned long long reg_halves(int a, q2 *out)
{
    q2 v;
    q2 x = {7, 9}, y = {1000, 2000};
    if (a & 1) v = cq(x, y); else v = cq(y, x);
    *out = v + y;
    union { q2 v; unsigned long long h[2]; } u = { v };
    return u.h[0] * 31 + u.h[1];
}

__attribute__((noinline)) unsigned __int128 reg_as_int128(int a, q2 *out)
{
    q2 v;
    q2 x = {7, 9}, y = {1000, 2000};
    if (a & 1) v = cq(x, y); else v = cq(y, x);
    *out = v + y;
    return (unsigned __int128)v;
}

/* The web is an argument of the next call and of a vector operation. */
__attribute__((noinline)) d2 reg_to_call(int a)
{
    d2 v;
    if (a & 1) v = c1(K1, K2); else v = c1(K2, K1);
    d2 t = (a & 2) ? v : K2;
    return c1(t, K1 - v);
}

int main(void)
{
    for (int a = 0; a < 4; a++) {
        d2 o, r;
        f4 fo, fr;
        q2 qo;
        r = reg_to_reg(a, &o);
        printf("reg_to_reg %d: %g %g %g %g\n", a, r[0], r[1], o[0], o[1]);
        r = reg_to_slot(a, &o);
        printf("reg_to_slot %d: %g %g %g %g\n", a, r[0], r[1], o[0], o[1]);
        fr = reg_to_slot_f4(a, &fo);
        printf("reg_to_slot_f4 %d: %g %g %g %g %g %g %g %g\n", a, fr[0], fr[1], fr[2], fr[3],
               fo[0], fo[1], fo[2], fo[3]);
        r = reg_returned(a, &o);
        printf("reg_returned %d: %g %g %g %g\n", a, r[0], r[1], o[0], o[1]);
        unsigned long long h = reg_halves(a, &qo);
        printf("reg_halves %d: %llu %llu %llu\n", a, h, qo[0], qo[1]);
        unsigned __int128 w = reg_as_int128(a, &qo);
        printf("reg_as_int128 %d: %llu %llu\n", a, (unsigned long long)w,
               (unsigned long long)(w >> 64));
        r = reg_to_call(a);
        printf("reg_to_call %d: %g %g\n", a, r[0], r[1]);
    }
    return 0;
}
