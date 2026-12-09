/* Literal and runtime binary16 widening, target-neutral (no x86 headers).
 *
 * check_f16c_mxcsr_rounding.sh compiles this with the AArch64 and RISC-V
 * sibling binaries at -O2. The literal widen must fold to the exact binary32
 * image 0x3f800000 (1.0f): AArch64 `movz x0, #16256, lsl #16`, RISC-V
 * `li t0, 1065353216`, with no conversion instruction. On AArch64 the runtime
 * widen keeps its single `fcvt s0, h0`. The functions are external so each is
 * always emitted. */
__attribute__((noinline)) float lit_one(void) {
    _Float16 h = __builtin_bit_cast(_Float16, (unsigned short)0x3c00);
    return (float)h;
}

__attribute__((noinline)) float rt_widen(unsigned short s) {
    _Float16 h = __builtin_bit_cast(_Float16, s);
    return (float)h;
}

int main(void) {
    volatile unsigned short v = 0x3c00;
    return lit_one() == 1.0f && rt_widen(v) == 1.0f ? 0 : 1;
}
