/* A signed compare of an unsigned byte, (signed char)c < 0 and friends.
 *
 * `(int8_t)b < K` is a same-width reinterpretation of `b` followed by a compare
 * at the signed byte type. The compiler may read the byte's bits directly at
 * that width; the result must match the arithmetic reference below for every
 * byte value, at every optimization level, and the byte must still be usable
 * after the compare. The references use plain unsigned range tests, so they do
 * not share the idiom under test.
 *
 * Exit status is 0 on success and 1 when any check fails (a raw count would wrap at 256).
 */
#include <stdint.h>
#include <stdio.h>

__attribute__((noinline)) int utf8_tgt(uint8_t byte) {
    if ((int8_t)byte < -64) {
        return byte & 63;
    }
    return 0;
}

__attribute__((noinline)) int classify(unsigned char c) {
    return (signed char)c < 0 ? (c & 0x3f) | 0x80 : c;
}

__attribute__((noinline)) int in_c2_df(unsigned char c) {
    return (signed char)c >= -62 && (signed char)c <= -33 ? c : 0;
}

__attribute__((noinline)) int live_after(uint8_t b, int x) {
    if ((int8_t)b < -64) {
        return x + b;
    }
    return x - b;
}

__attribute__((noinline)) int select_signed(uint8_t b) {
    int8_t v = (int8_t)b;
    return v < 0 ? v * 2 : b;
}

__attribute__((noinline)) int sum_signed(const unsigned char *s, int n) {
    int acc = 0;
    for (int i = 0; i < n; i++) {
        unsigned char c = s[i];
        if ((signed char)c < 0) {
            acc += c;
        } else {
            acc -= c;
        }
    }
    return acc;
}

static int ref_utf8_tgt(int b) { return (b >= 0x80 && b <= 0xbf) ? (b & 63) : 0; }
static int ref_classify(int c) { return c >= 0x80 ? ((c & 0x3f) | 0x80) : c; }
static int ref_c2_df(int c) { return (c >= 0xc2 && c <= 0xdf) ? c : 0; }
static int ref_live_after(int b, int x) { return (b >= 0x80 && b <= 0xbf) ? x + b : x - b; }
static int ref_select(int b) { return b >= 0x80 ? 2 * (b - 256) : b; }

int main(void) {
    int bad = 0;
    unsigned char all[256];
    for (int b = 0; b < 256; b++) {
        all[b] = (unsigned char)b;
        if (utf8_tgt((uint8_t)b) != ref_utf8_tgt(b)) {
            bad++;
        }
        if (classify((unsigned char)b) != ref_classify(b)) {
            bad++;
        }
        if (in_c2_df((unsigned char)b) != ref_c2_df(b)) {
            bad++;
        }
        for (int x = -3; x <= 3; x++) {
            if (live_after((uint8_t)b, x) != ref_live_after(b, x)) {
                bad++;
            }
        }
        if (select_signed((uint8_t)b) != ref_select(b)) {
            bad++;
        }
    }
    int want_sum = 0;
    for (int b = 0; b < 256; b++) {
        want_sum += b >= 0x80 ? b : -b;
    }
    if (sum_signed(all, 256) != want_sum) {
        bad++;
    }
    printf("same_width_sign_compare: %d mismatch(es), sum=%d\n", bad, sum_signed(all, 256));
    return bad != 0;
}
