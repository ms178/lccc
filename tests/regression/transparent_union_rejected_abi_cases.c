/* Transparent-union shapes that GCC 16.2 REJECTS: its machine-mode rule drops
 * the attribute, GCC warns "union cannot be made transparent", and the union
 * is passed as an ordinary union by its merged eightbyte classes.
 *
 * `union { struct { double d; } s; long l; }`: the first member is DFmode and
 * the union is DImode, so the rule rejects it. A size test accepts it, passes
 * the double in SSE, and breaks against GCC, which passes INTEGER (%rdi).
 * `union { struct II s; void *p; char pad[16]; }`: the union is BLKmode and
 * GCC passes two INTEGER registers (%rdi, %rsi), not one.
 *
 * The diagnostic is the expected outcome, so the runner compiles this file with
 * -w. check_transparent_union_abi.sh builds it as the caller and the callee and
 * links them across the compiler pairs, like transparent_union_abi_cases.c.
 */
typedef struct {
    double d;
} D1;
typedef struct {
    int a, b;
} II;

typedef union __attribute__((transparent_union)) {
    D1 s;
    long l;
} TU_DBL_LONG;

typedef union __attribute__((transparent_union)) {
    II s;
    void *p;
    char pad[16];
} TU_PAD16;

#ifndef CALLER_ONLY
long rj_dbl(TU_DBL_LONG u) {
    return u.l;
}
long rj_pad(TU_PAD16 u) {
    /* pad[8] lives in the second INTEGER register (%rsi): reading it makes a
     * one-register callee fail the value check. */
    return u.s.a * 2 + u.s.b + u.pad[8] * 1000;
}
#endif

#ifdef CALLER_ONLY
long rj_dbl(TU_DBL_LONG u);
long rj_pad(TU_PAD16 u);
#endif

#ifndef CALLEE_ONLY
int main(void) {
    TU_DBL_LONG d;
    TU_PAD16 p;
    int bad = 0;

    d.l = 7;
    p.s.a = 7;
    p.s.b = -9;                       /* 7 * 2 - 9 = 5 */
    p.pad[8] = 3;                     /* 5 + 3 * 1000 */
    bad |= rj_dbl(d) != 7;
    bad |= rj_pad(p) != 3005;
    return bad != 0;
}
#endif
