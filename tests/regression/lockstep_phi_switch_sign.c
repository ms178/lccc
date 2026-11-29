#include <stdint.h>
#include <stdio.h>

__attribute__((noinline))
unsigned sw_u32_highbit(int n) {
    uint32_t a = 0x80000000u;
    uint32_t b = 0x80000000u;
    for (int i = 0; i < n; i++) {
        switch (a) {
        case 0x80000000u: a += 5u; b += 7u; break;
        case 1u: a += 2u; b += 2u; break;
        case 2u: a += 4u; b += 4u; break;
        default: a += 3u; b += 3u; break;
        }
    }
    return b - a;
}

__attribute__((noinline))
unsigned sw_u8_highbit(int n) {
    uint8_t a = 255u;
    uint8_t b = 255u;
    for (int i = 0; i < n; i++) {
        switch (a) {
        case 255u: a += 1u; b += 3u; break;
        case 1u: a += 2u; b += 2u; break;
        case 2u: a += 4u; b += 4u; break;
        default: a += 5u; b += 5u; break;
        }
    }
    return (unsigned)(uint8_t)(b - a);
}

__attribute__((noinline))
unsigned sw_u16_highbit(int n) {
    uint16_t a = 0x8000u;
    uint16_t b = 0x8000u;
    for (int i = 0; i < n; i++) {
        switch (a) {
        case 0x8000u: a += 11u; b += 17u; break;
        case 1u: a += 2u; b += 2u; break;
        case 2u: a += 4u; b += 4u; break;
        default: a += 3u; b += 3u; break;
        }
    }
    return (unsigned)(uint16_t)(b - a);
}

__attribute__((noinline))
int sw_i32_min(int n) {
    int32_t a = (-2147483647 - 1);
    int32_t b = (-2147483647 - 1);
    for (int i = 0; i < n; i++) {
        switch (a) {
        case (-2147483647 - 1): a += 5; b += 9; break;
        case 1: a += 2; b += 2; break;
        case 2: a += 4; b += 4; break;
        default: a += 3; b += 3; break;
        }
    }
    return (int)(b - a);
}

int main(void) {
    unsigned r32 = sw_u32_highbit(3);
    unsigned r8 = sw_u8_highbit(3);
    unsigned r16 = sw_u16_highbit(3);
    int ri32 = sw_i32_min(3);
    printf("%u %u %u %d\n", r32, r8, r16, ri32);
    if (r32 != 2u || r8 != 2u || r16 != 6u || ri32 != 4)
        return 1;
    return 0;
}
