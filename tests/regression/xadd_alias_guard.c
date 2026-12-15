/* Regression test for the propagate_reg_copies xadd guard.
 *
 * The peephole's constant-alias propagation must NOT substitute a register
 * alias through `lock xaddl %reg,(%mem)`: the xadd's register operand is a
 * read-modify-write (it receives the old memory value), so rewriting
 * `movl %esi,%edx; lock xaddl %edx,(%eax)` to `lock xaddl %esi,(%eax)`
 * clobbers the live addend in %esi. The addend is then destroyed and the
 * result is wrong (old+old instead of old+addend).
 *
 * This reproducer makes the addend a volatile global so it is loaded into a
 * caller-saved register that must survive the atomic RMW. If the guard is
 * missing, `ai += three` returns old+old instead of old+three.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdatomic.h>

static atomic_int ai;
static volatile int three = 3;
static volatile int seven = 7;

int main(void) {
    ai = 10;
    /* Each I() captures the value of the full expression. */
    long long r1 = (long long)(ai++);       /* 10, ai -> 11 */
    long long r2 = (long long)(++ai);       /* 12, ai -> 12 */
    long long r3 = (long long)(ai--);       /* 12, ai -> 11 */
    long long r4 = (long long)(--ai);       /* 10, ai -> 10 */
    long long r5 = (long long)(ai += three); /* 13, ai -> 13  <-- the bug */
    long long r6 = (long long)(ai -= seven); /* 6,  ai -> 6   */

    printf("%lld %lld %lld %lld %lld %lld\n", r1, r2, r3, r4, r5, r6);
    /* Expected: 10 12 12 10 13 6 */
    if (r1 != 10 || r2 != 12 || r3 != 12 || r4 != 10 || r5 != 13 || r6 != 6) {
        printf("FAIL: got %lld %lld %lld %lld %lld %lld, want 10 12 12 10 13 6\n",
               r1, r2, r3, r4, r5, r6);
        return 1;
    }
    printf("PASS\n");
    return 0;
}
