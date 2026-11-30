/* Regression test for sub-word (8/16-bit) logical and arithmetic right shifts
 * after narrow arithmetic/left shifts that may leave dirty upper bits in the
 * backing GPR (x86 emit/alu subword right-shift extension).
 */
#include <stdint.h>

extern void abort(void);

__attribute__((noinline)) uint8_t lshr8_const(uint8_t x) {
    uint8_t y = (uint8_t)(x << 5);
    return (uint8_t)(y >> 5);
}

__attribute__((noinline)) int8_t ashr8_const(int8_t x) {
    int8_t y = (int8_t)(x << 4);
    return (int8_t)(y >> 4);
}

__attribute__((noinline)) uint8_t lshr8_var(uint8_t x, int s) {
    uint8_t y = (uint8_t)(x * 37u + 0x80u);
    return (uint8_t)(y >> s);
}

__attribute__((noinline)) int8_t ashr8_var(int8_t x, int s) {
    int8_t y = (int8_t)((x << 3) | 0x80);
    return (int8_t)(y >> s);
}

__attribute__((noinline)) uint16_t lshr16_const(uint16_t x) {
    uint16_t y = (uint16_t)(x << 9);
    return (uint16_t)(y >> 9);
}

__attribute__((noinline)) int16_t ashr16_const(int16_t x) {
    int16_t y = (int16_t)(x << 6);
    return (int16_t)(y >> 6);
}

__attribute__((noinline)) uint16_t lshr16_var(uint16_t x, int s) {
    uint16_t y = (uint16_t)(x * 257u);
    return (uint16_t)(y >> s);
}

__attribute__((noinline)) int16_t ashr16_var(int16_t x, int s) {
    int16_t y = (int16_t)((x << 5) | 0x8000);
    return (int16_t)(y >> s);
}

int main(void) {
    for (int v = -128; v < 128; v++) {
        uint8_t uv = (uint8_t)v;
        int8_t sv = (int8_t)v;
        uint8_t exp_u8c = (uint8_t)((uint8_t)(uv << 5)) >> 5;
        int8_t exp_s8c = (int8_t)((int8_t)(sv << 4)) >> 4;
        if (lshr8_const(uv) != exp_u8c) abort();
        if (ashr8_const(sv) != exp_s8c) abort();
        for (int s = 0; s < 8; s++) {
            uint8_t y8 = (uint8_t)(uv * 37u + 0x80u);
            int8_t sy8 = (int8_t)((sv << 3) | 0x80);
            if (lshr8_var(uv, s) != (uint8_t)(y8 >> s)) abort();
            if (ashr8_var(sv, s) != (int8_t)(sy8 >> s)) abort();
        }
    }
    for (int i = 0; i < 65536; i += 251) {
        uint16_t uw = (uint16_t)i;
        int16_t sw = (int16_t)i;
        uint16_t exp_u16c = (uint16_t)((uint16_t)(uw << 9)) >> 9;
        int16_t exp_s16c = (int16_t)((int16_t)(sw << 6)) >> 6;
        if (lshr16_const(uw) != exp_u16c) abort();
        if (ashr16_const(sw) != exp_s16c) abort();
        for (int s = 0; s < 16; s += 3) {
            uint16_t y16 = (uint16_t)(uw * 257u);
            int16_t sy16 = (int16_t)((sw << 5) | 0x8000);
            if (lshr16_var(uw, s) != (uint16_t)(y16 >> s)) abort();
            if (ashr16_var(sw, s) != (int16_t)(sy16 >> s)) abort();
        }
    }
    return 0;
}
