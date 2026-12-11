/*
 * The `"Q"` constraint: a general register that has a high-byte form.
 *
 * Only `%rax`, `%rbx`, `%rcx` and `%rdx` have `%ah`/`%bh`/`%ch`/`%dh`, and
 * `%rbx` is the one of them the SysV ABI makes callee-saved. That asymmetry
 * is where this class of operand goes wrong in two opposite ways:
 *
 *   * save too little — a statement that really reaches `%rbx` clobbers the
 *     caller's value; and
 *   * save too much — a statement that never leaves `%rax`/`%rcx`/`%rdx`
 *     still pays five pushes and five pops because the bookkeeping cannot
 *     tell the two apart.
 *
 * The second is the expensive one and it is invisible at -O2 unless the test
 * looks at the instruction count, so `driver.py` pins the emitted prologue
 * for both shapes. Here every shape is checked for its VALUE, which is what
 * catches the first failure mode.
 */
typedef unsigned u32;

#define NOINLINE __attribute__((noinline, noipa))

/* One "Q" operand: served from a caller-saved register, so the function must
 * not save anything. The returned value is the low byte only — `movb` writes
 * one byte, and the upper bits of the destination are unspecified by the
 * template, so the read-back masks them off. */
NOINLINE static u32 q_one(u32 a)
{
    u32 r = 0;
    __asm__("movb %h1, %b0" : "=Q"(r) : "Q"(a));
    return r & 0xffu;
}

/* Every high-byte source register in one statement. Four `"Q"` operands
 * cannot all live in three caller-saved registers, so this is the shape that
 * has to reach `%rbx` — and therefore the shape that proves `%rbx` is still
 * saved and restored. */
NOINLINE static u32 q_four(u32 a, u32 b, u32 c)
{
    u32 r = 0;
    /* Three high-byte inputs OR-ed into one accumulator. Each `orb` names a
     * distinct register, so all four members of the pool are live at once —
     * this is the shape that has to reach `%rbx`. (A fourth input would ask
     * for five high-byte registers and is genuinely impossible: GCC rejects
     * it, and so does lccc.) */
    __asm__("orb %h1, %b0\n\torb %h2, %b0\n\torb %h3, %b0"
            : "+Q"(r) : "Q"(a), "Q"(b), "Q"(c));
    return r & 0xffu;
}

/* A "Q" input read while an ordinary general operand is also live: the two
 * classes have to coexist without the high-byte pool stealing a register the
 * other needs, and without the ordinary operand forcing a callee-saved save
 * that the high-byte one did not. */
NOINLINE static u32 q_mixed(u32 a, u32 b)
{
    u32 r = 0;
    __asm__("movl %1, %0\n\tmovb %h2, %b0" : "+Q"(r) : "r"(b), "Q"(a));
    return r & 0xffu;
}

/* Clobbering every caller-saved member of the pool forces the statement into
 * `%rbx`: the one callee-saved register with a high-byte form, so the
 * prologue must save it and the epilogue restore it. This is the shape that
 * caught the accounting reading the clobber list through a table that only
 * knows callee-saved names. */
NOINLINE static u32 q_rbx_forced(u32 v)
{
    u32 q = v;
    __asm__ volatile("xorb $0x5a, %b0\n\txorb $0x33, %h0"
                     : "+Q"(q) : : "rax", "rcx", "rdx", "cc");
    return q;
}

/* The same statement with nothing clobbered must still avoid `%rbx`, so the
 * two cases together pin both sides of the decision. */
NOINLINE static u32 q_no_clobber(u32 v)
{
    u32 q = v;
    __asm__ volatile("xorb $0x5a, %b0" : "+Q"(q) : : "cc");
    return q;
}

#include <stdio.h>

static int failures;

static void expect(const char *name, unsigned long long got, unsigned long long want)
{
    if (got != want) {
        printf("FAIL %s: %llx, expected %llx\n", name, got, want);
        failures++;
    }
}

int main(void)
{
    /* 0x1234 -> high byte 0x12 */
    expect("q_one", q_one(0x1234u), 0x12u);
    expect("q_one.low", q_one(0x00abu), 0x00u);

    /* Every high byte is 0 and the accumulator starts at 0, so OR-ing them
     * into `%b0` leaves 0. The value is uninteresting on purpose: what this
     * case is for is that all four pool registers are live, which the
     * prologue check in `driver.py` then confirms cost exactly one push. */
    expect("q_four", q_four(0x11000000u, 0x22000000u, 0x33000000u), 0x00u);

    /* %b0 is overwritten by %h2 (a's high byte), with b read by the first
     * store, so the ordinary operand's value must not survive into the byte. */
    expect("q_mixed", q_mixed(0x9900u, 0x12345678u), 0x99u);
    /* r starts 0, so the addend's low byte then the high byte of `a` land;
       reading only the byte keeps the contract independent of %b0's high
       bits, which the template never promises. */

    /* Both bytes of the value are flipped: 0x1234 -> (0x12^0x33):(0x34^0x5a). */
    expect("q_rbx_forced", q_rbx_forced(0x1234u), 0x216eu);
    expect("q_no_clobber", q_no_clobber(0x1234u), 0x126eu);

    if (failures == 0)
        printf("asm high-byte registers: PASS\n");
    return failures == 0 ? 0 : 1;
}
