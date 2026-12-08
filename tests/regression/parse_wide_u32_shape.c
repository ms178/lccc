/* Backend-neutral witness for the U32 modular-range proof. Keep this file
 * freestanding so the same IR optimization can be inspected on x86-64, i686,
 * AArch64 and RISC-V without host libc headers or a target sysroot. */
typedef unsigned int u32;
typedef long long i64;

__attribute__((noinline, used)) i64 parse_wide_u32_shape(u32 ch, i64 prefix) {
    u32 delta = ch - 48u;
    i64 wide = (i64)ch - 48;
    i64 selected = delta < 10u ? wide : -1;
    return selected > -1 ? prefix + selected : -1;
}

int main(void) {
    const i64 min = (-9223372036854775807LL - 1LL);
    if (parse_wide_u32_shape(0u, min) != -1) return 1;
    if (parse_wide_u32_shape(47u, min) != -1) return 2;
    if (parse_wide_u32_shape(48u, min) != min) return 3;
    if (parse_wide_u32_shape(57u, 0) != 9) return 4;
    if (parse_wide_u32_shape(58u, 0) != -1) return 5;
    if (parse_wide_u32_shape(4294967295u, 0) != -1) return 6;
    return 0;
}
