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
#include <stddef.h>
#include <stdint.h>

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

int main(void) {
    int buf[16];
    for (int i = 0; i < 16; i++)
        buf[i] = i * 7 - 20;
    int acc = 0;
    for (int k = -1; k < 10; k++)
        acc += bo_dispatch(k, k + 3, k * 2);
    acc += bo_guarded(buf, 16);
    acc += bo_guarded(NULL, 16);
    acc += bo_guarded(buf, 0);
    acc += bo_guarded(buf, 100000);
    acc += bo_loop_exit(buf, 16);
    acc += bo_nested(3, 9, 12);
    acc += bo_nested(12, 3, 9);
    bo_sink = acc;
    /* The one value every arm of every function above must produce; checked
     * against GCC and Clang when this fixture was written (23761). */
    return acc == 23761 ? 0 : 1;
}
