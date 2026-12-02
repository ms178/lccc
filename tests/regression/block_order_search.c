/* Block-order local search: the layouts the search must reach, and the ones it
 * must not disturb.
 *
 * The metric is *taken branches*: the emitter writes `jcc <true>; jmp <false>`
 * and inverts the condition to put either arm next, so a diamond costs exactly
 * one taken `jcc` (never two), while a block whose successors both lie forward
 * pays one taken `jmp` no matter which order is chosen.  The search may only
 * accept a move that strictly lowers that count, so the identities below are
 * the contract: `case_dispatch` and `guarded_chain` are already at their local
 * optimum and must come back unchanged in cost, while `late_arm` has an arm
 * body the incoming order placed after code that jumps past it.
 *
 * Verified against the compiled output by
 * tests/regression/check_block_order_search.sh, which reconstructs each
 * function's real CFG from the emitted assembly and requires the search arm's
 * taken-branch count never to exceed the chain-only arm's.
 */
/* Deliberately freestanding: a target whose libc headers are not installed (a
 * cross backend on a host without multilib) must still be able to compile this
 * so `check_block_order_search.py` can compare its layouts.  Nothing here needs
 * a library type, and `unsigned` is exactly the 32-bit lane the loop shapes
 * want. */
#define LCCC_BO_NULL ((void *)0)

volatile int bo_sink;

/* A dispatch chain: every arm body is a forward target of the previous
 * comparison, so both successors of most blocks are later blocks.  Correctness
 * here is value correctness; the layout claim is that the search does not
 * pessimise it. */
__attribute__((noinline)) int bo_dispatch(int k, int a, int b) {
    switch (k) {
    case 0:
        return a + b;
    case 1:
        return a - b;
    case 2:
        return a ^ b;
    case 3:
        return a | b;
    case 4:
        return a & b;
    case 5:
        return a * 3 + b;
    case 6:
        return a * 5 - b;
    case 7:
        return (a << 2) ^ b;
    default:
        return a;
    }
}

/* A guard chain with early exits: the exit blocks are shared, cold, and each
 * guard's taken edge points at one of them. */
__attribute__((noinline)) int bo_guarded(int *p, int n) {
    if (!p)
        return -1;
    if (n <= 0)
        return -2;
    if (n > 4096)
        return -3;
    int s = 0;
    for (int i = 0; i < n; i++) {
        if (p[i] < 0)
            break;
        if (p[i] > 100)
            continue;
        s += p[i];
    }
    return s;
}

/* A loop whose exit block is long: the exit is reached by the latch and by the
 * early `break`, and must not be pulled between them. */
__attribute__((noinline)) int bo_loop_exit(int *p, int n) {
    int s = 0;
    for (int i = 0; i < n; i++) {
        if (p[i] == 0)
            goto done;
        s += p[i] * 3;
    }
    s ^= 0x5a5a;
done:
    return s + 1;
}

/* Nested conditionals whose arms produce values rather than branching: the
 * search must keep the value-producing arms adjacent to their guard. */
__attribute__((noinline)) int bo_nested(int a, int b, int c) {
    int r;
    if (a > b) {
        r = (c > a) ? c - a : a - c;
    } else {
        r = (c > b) ? c - b : b - c;
    }
    return r;
}


/* The shape that caught the deepest bug in this pass: a counted loop whose
 * test is `CondBranch(true = exit, false = body)`, so the BODY is the block
 * that falls through.  A model that granted the fall-through only to the true
 * arm rejected this loop's real win and cost an instruction; a model that
 * granted it to a non-adjacent arm accepted a layout that emitted more.  Both
 * directions are exercised here, at two nesting depths so the depth weighting
 * (10^depth) is live. */
__attribute__((noinline)) int bo_counted_loop(const unsigned *p, int n) {
    int s = 0;
    for (int i = 0; i < n; i++) {
        unsigned v = p[i];
        while (v) {
            s += (int)(v & 1u);
            v >>= 1;
        }
    }
    return s;
}

/* Two sibling loops with a shared exit and a shared preheader header, which is
 * what makes a rotation profitable only as a whole move. */
__attribute__((noinline)) int bo_sibling_loops(const int *p, int n) {
    int a = 0, b = 0;
    for (int i = 0; i < n; i++)
        a += p[i];
    for (int i = 0; i < n; i++)
        b ^= p[i] + i;
    return a + b;
}

/* A single-predecessor cold exit reached from a hot loop: the epilogue-merge
 * contract.  Moving the exit between the loop blocks makes the peephole
 * duplicate the epilogue, which the taken-branch metric cannot see. */
__attribute__((noinline)) int bo_cold_exit(const int *p, int n) {
    int s = 0;
    for (int i = 0; i < n; i++) {
        if (p[i] == 0x7fffffff)
            return -99;
        s += p[i];
    }
    return s;
}

int main(void) {
    int buf[16];
    for (int i = 0; i < 16; i++)
        buf[i] = i * 7 - 20;
    int acc = 0;
    for (int k = -1; k < 10; k++)
        acc += bo_dispatch(k, k + 3, k * 2);
    acc += bo_guarded(buf, 16);
    acc += bo_guarded(LCCC_BO_NULL, 16);
    acc += bo_guarded(buf, 0);
    acc += bo_guarded(buf, 100000);
    acc += bo_loop_exit(buf, 16);
    unsigned int ubuf[16];
    for (int i = 0; i < 16; i++)
        ubuf[i] = (unsigned)(i * 2654435761u);
    acc += bo_counted_loop(ubuf, 16);
    acc += bo_sibling_loops(buf, 16);
    acc += bo_cold_exit(buf, 16);
    acc += bo_cold_exit(buf, 0);
    acc += bo_nested(3, 9, 12);
    acc += bo_nested(12, 3, 9);
    bo_sink = acc;
    /* The one value every arm of every function above must produce; checked
     * against GCC 12.2 when this fixture was extended (24917), and
     * `check_block_order_search.py` re-checks it for every target. */
    return acc == 24917 ? 0 : 1;
}
