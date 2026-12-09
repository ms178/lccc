/* A signed compare of a zero-extended 16-bit value, `(int)u < K`, with K in
 * the source's range. The zero-extension is non-negative, so the signed
 * compare is the unsigned compare at 16 bits, and the compiler may compare the
 * 16-bit value directly. An out-of-range K must keep the signed compare. The
 * results must match the unsigned references below for every 16-bit value, at
 * every optimization level.
 *
 * The first function is the parse_wide shape: a digit test followed by a
 * select whose sentinel is then tested again.
 *
 * Exit status is 0 on success and 1 when any check fails (a raw count would wrap at 256).
 */
#include <stdint.h>
#include <stdio.h>

__attribute__((noinline)) int parse_wide(uint16_t ch, int prefix) {
    uint16_t d = (uint16_t)(ch - 48);
    int w = (int)ch;
    int v = w - 48;
    int ok = d < 10;
    int r = ok ? v : -1;
    return r > -1 ? prefix + r : -1;
}

__attribute__((noinline)) int lt10(uint16_t x) {
    return (int)x < 10;
}

__attribute__((noinline)) int ge300(uint16_t x) {
    return (int)x >= 300;
}

__attribute__((noinline)) int gt65000(uint16_t x) {
    return (int)x > 65000;
}

__attribute__((noinline)) int le0(uint16_t x) {
    return (int)x <= 0;
}

__attribute__((noinline)) int lt70000(uint16_t x) {
    return (int)x < 70000;
}

int main(void) {
    static const int prefixes[] = {0, 7, -100, 1 << 30};
    int bad = 0;
    for (unsigned n = 0; n <= 0xffffu; n++) {
        uint16_t ch = (uint16_t)n;
        int digit = ch >= 48u && ch <= 57u;
        for (unsigned p = 0; p < sizeof prefixes / sizeof prefixes[0]; p++) {
            int want = digit ? prefixes[p] + ((int)ch - 48) : -1;
            if (parse_wide(ch, prefixes[p]) != want) {
                bad++;
            }
        }
        if (lt10(ch) != (ch < 10u)) {
            bad++;
        }
        if (ge300(ch) != (ch >= 300u)) {
            bad++;
        }
        if (gt65000(ch) != (ch > 65000u)) {
            bad++;
        }
        if (le0(ch) != (ch == 0u)) {
            bad++;
        }
        if (lt70000(ch) != 1) {
            bad++;
        }
    }
    printf("zext_u16_signed_compare: %d mismatch(es)\n", bad);
    return bad != 0;
}
