/*
 * A negative %esp displacement is signed. Treating -100(%esp) as +100(%esp)
 * while deleting the unused callee-save push can shift the address by eight
 * bytes: the push moves ESP by four, and the buggy rewrite changes the
 * displacement from -100 to -96 instead of keeping it or rewriting it to
 * -104. Capture ESP immediately before the call so the -O2 runtime check
 * validates the exact address without dereferencing the scratch area below
 * ESP. The pinned -O2 shape has one callee-save push, so the expected
 * caller-to-address distance is 4 bytes for CALL + 4 for EBX + 100 for the
 * displacement. At -O0 (and GCC -Os), an additional EBP frame push changes
 * that distance; the .flags file intentionally fixes the tested shape at -O2.
 *
 * Keep the physical EBX clobber in a separate function. The address witness
 * declares an EBX clobber but does not mention EBX in its asm template, which
 * makes its save/push a candidate for the peephole under test. A physical EBX
 * write in that same function would make the save live to the text-level
 * peephole and mask the negative-displacement regression. The second helper
 * independently checks that a real EBX clobber is preserved across the ABI.
 */
#include <stdint.h>

static volatile uintptr_t stack_anchor;
static volatile uintptr_t observed;

__attribute__((noinline, noipa)) static void negative_esp_write(void)
{
    __asm__ volatile("leal -100(%%esp), %%eax\n\t"
                     "movl %%eax, observed"
                     :
                     :
                     : "eax", "ebx", "memory");
}

__attribute__((noinline, noipa)) static void physical_ebx_clobber(void)
{
    __asm__ volatile("movl $0x2468ace0, %%ebx" : : : "ebx");
}

int main(void)
{
    uintptr_t before;
    uintptr_t ebx_after;
    __asm__ volatile("movl %%esp, %0" : "=r"(before));
    stack_anchor = before;
    __asm__ volatile("movl $0x13579bdf, %%ebx" : : : "ebx");
    negative_esp_write();
    physical_ebx_clobber();
    __asm__ volatile("movl %%ebx, %0" : "=r"(ebx_after));
    return stack_anchor - observed == 108 && ebx_after == UINT32_C(0x13579bdf) ? 0 : 1;
}
