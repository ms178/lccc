/* A register-resident true value should feed `cmovcc` directly, without a
 * redundant `movq %src, %rcx` staging copy. The runtime fixture checks the
 * result over a range; the assembly contract is pinned by
 * check_select_direct_cmov.sh. */
/* Keep the select out of main so the checker can inspect this operation alone. */
__attribute__((noinline)) static int pick(int x) {
    /* true value (x-100) computed before the select, cond uses x */
    int d = x - 100;
    return d > 0 ? d : 0;      /* max(x-100, 0) */
}

int main(void) {
    long acc = 0;
    for (int x = -50; x <= 150; x++) {
        int a = pick(x);
        int ref = x > 100 ? x - 100 : 0;
        if (a != ref) return 1;
        acc += a;
    }
    if (acc != 1275) return 2;   /* sum 1..50 */
    return 0;
}
