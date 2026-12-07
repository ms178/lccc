/* KNOWN BUG (lccc backend, -O2): miscompile in a large function.
 *
 * One switch with 128 cases, each returning _mm512_alignr_epi64(a, b, i),
 * returns wrong values for a contiguous run of immediates. Measured on the
 * tree that adds the align/blend header change: imm 51..69 return the same
 * stale word (4683770281062760458) in lane 0, and the program prints bad=19.
 * With the previous header, imm=81 returned zeros and the program printed
 * bad=1. GCC 16.2 prints bad=0. lccc -O0 and -O1 print bad=0.
 * Splitting the switch into 32-case or per-immediate functions removes the
 * failure, so the trigger is function size and the shape of the generated
 * code, not one immediate. The case-81 block (previous header) stored a zmm
 * register that nothing on that path defined, then jumped to a tail shared
 * with other cases, which points at register or spill handling across merged
 * control flow.
 *
 * Not part of the gate: this file lives in known-bugs/, outside the
 * non-recursive tests/regression/*.c glob. Reproduce with:
 *   lccc -mavx512f -O2 align_switch_128.c && ./a.out
 * A correct build prints "bad=0". Remove this note only after a fixed compiler
 * prints bad=0 at -O2.
 */
#include <immintrin.h>
#include <stdio.h>
#include <string.h>
static long long a[8], b[8];
static int pick(int imm, long long *got) {
    __m512i va = _mm512_loadu_si512(a), vb = _mm512_loadu_si512(b), r;
    switch (imm) {
        case 0: r = _mm512_alignr_epi64(va, vb, 0); break;
        case 1: r = _mm512_alignr_epi64(va, vb, 1); break;
        case 2: r = _mm512_alignr_epi64(va, vb, 2); break;
        case 3: r = _mm512_alignr_epi64(va, vb, 3); break;
        case 4: r = _mm512_alignr_epi64(va, vb, 4); break;
        case 5: r = _mm512_alignr_epi64(va, vb, 5); break;
        case 6: r = _mm512_alignr_epi64(va, vb, 6); break;
        case 7: r = _mm512_alignr_epi64(va, vb, 7); break;
        case 8: r = _mm512_alignr_epi64(va, vb, 8); break;
        case 9: r = _mm512_alignr_epi64(va, vb, 9); break;
        case 10: r = _mm512_alignr_epi64(va, vb, 10); break;
        case 11: r = _mm512_alignr_epi64(va, vb, 11); break;
        case 12: r = _mm512_alignr_epi64(va, vb, 12); break;
        case 13: r = _mm512_alignr_epi64(va, vb, 13); break;
        case 14: r = _mm512_alignr_epi64(va, vb, 14); break;
        case 15: r = _mm512_alignr_epi64(va, vb, 15); break;
        case 16: r = _mm512_alignr_epi64(va, vb, 16); break;
        case 17: r = _mm512_alignr_epi64(va, vb, 17); break;
        case 18: r = _mm512_alignr_epi64(va, vb, 18); break;
        case 19: r = _mm512_alignr_epi64(va, vb, 19); break;
        case 20: r = _mm512_alignr_epi64(va, vb, 20); break;
        case 21: r = _mm512_alignr_epi64(va, vb, 21); break;
        case 22: r = _mm512_alignr_epi64(va, vb, 22); break;
        case 23: r = _mm512_alignr_epi64(va, vb, 23); break;
        case 24: r = _mm512_alignr_epi64(va, vb, 24); break;
        case 25: r = _mm512_alignr_epi64(va, vb, 25); break;
        case 26: r = _mm512_alignr_epi64(va, vb, 26); break;
        case 27: r = _mm512_alignr_epi64(va, vb, 27); break;
        case 28: r = _mm512_alignr_epi64(va, vb, 28); break;
        case 29: r = _mm512_alignr_epi64(va, vb, 29); break;
        case 30: r = _mm512_alignr_epi64(va, vb, 30); break;
        case 31: r = _mm512_alignr_epi64(va, vb, 31); break;
        case 32: r = _mm512_alignr_epi64(va, vb, 32); break;
        case 33: r = _mm512_alignr_epi64(va, vb, 33); break;
        case 34: r = _mm512_alignr_epi64(va, vb, 34); break;
        case 35: r = _mm512_alignr_epi64(va, vb, 35); break;
        case 36: r = _mm512_alignr_epi64(va, vb, 36); break;
        case 37: r = _mm512_alignr_epi64(va, vb, 37); break;
        case 38: r = _mm512_alignr_epi64(va, vb, 38); break;
        case 39: r = _mm512_alignr_epi64(va, vb, 39); break;
        case 40: r = _mm512_alignr_epi64(va, vb, 40); break;
        case 41: r = _mm512_alignr_epi64(va, vb, 41); break;
        case 42: r = _mm512_alignr_epi64(va, vb, 42); break;
        case 43: r = _mm512_alignr_epi64(va, vb, 43); break;
        case 44: r = _mm512_alignr_epi64(va, vb, 44); break;
        case 45: r = _mm512_alignr_epi64(va, vb, 45); break;
        case 46: r = _mm512_alignr_epi64(va, vb, 46); break;
        case 47: r = _mm512_alignr_epi64(va, vb, 47); break;
        case 48: r = _mm512_alignr_epi64(va, vb, 48); break;
        case 49: r = _mm512_alignr_epi64(va, vb, 49); break;
        case 50: r = _mm512_alignr_epi64(va, vb, 50); break;
        case 51: r = _mm512_alignr_epi64(va, vb, 51); break;
        case 52: r = _mm512_alignr_epi64(va, vb, 52); break;
        case 53: r = _mm512_alignr_epi64(va, vb, 53); break;
        case 54: r = _mm512_alignr_epi64(va, vb, 54); break;
        case 55: r = _mm512_alignr_epi64(va, vb, 55); break;
        case 56: r = _mm512_alignr_epi64(va, vb, 56); break;
        case 57: r = _mm512_alignr_epi64(va, vb, 57); break;
        case 58: r = _mm512_alignr_epi64(va, vb, 58); break;
        case 59: r = _mm512_alignr_epi64(va, vb, 59); break;
        case 60: r = _mm512_alignr_epi64(va, vb, 60); break;
        case 61: r = _mm512_alignr_epi64(va, vb, 61); break;
        case 62: r = _mm512_alignr_epi64(va, vb, 62); break;
        case 63: r = _mm512_alignr_epi64(va, vb, 63); break;
        case 64: r = _mm512_alignr_epi64(va, vb, 64); break;
        case 65: r = _mm512_alignr_epi64(va, vb, 65); break;
        case 66: r = _mm512_alignr_epi64(va, vb, 66); break;
        case 67: r = _mm512_alignr_epi64(va, vb, 67); break;
        case 68: r = _mm512_alignr_epi64(va, vb, 68); break;
        case 69: r = _mm512_alignr_epi64(va, vb, 69); break;
        case 70: r = _mm512_alignr_epi64(va, vb, 70); break;
        case 71: r = _mm512_alignr_epi64(va, vb, 71); break;
        case 72: r = _mm512_alignr_epi64(va, vb, 72); break;
        case 73: r = _mm512_alignr_epi64(va, vb, 73); break;
        case 74: r = _mm512_alignr_epi64(va, vb, 74); break;
        case 75: r = _mm512_alignr_epi64(va, vb, 75); break;
        case 76: r = _mm512_alignr_epi64(va, vb, 76); break;
        case 77: r = _mm512_alignr_epi64(va, vb, 77); break;
        case 78: r = _mm512_alignr_epi64(va, vb, 78); break;
        case 79: r = _mm512_alignr_epi64(va, vb, 79); break;
        case 80: r = _mm512_alignr_epi64(va, vb, 80); break;
        case 81: r = _mm512_alignr_epi64(va, vb, 81); break;
        case 82: r = _mm512_alignr_epi64(va, vb, 82); break;
        case 83: r = _mm512_alignr_epi64(va, vb, 83); break;
        case 84: r = _mm512_alignr_epi64(va, vb, 84); break;
        case 85: r = _mm512_alignr_epi64(va, vb, 85); break;
        case 86: r = _mm512_alignr_epi64(va, vb, 86); break;
        case 87: r = _mm512_alignr_epi64(va, vb, 87); break;
        case 88: r = _mm512_alignr_epi64(va, vb, 88); break;
        case 89: r = _mm512_alignr_epi64(va, vb, 89); break;
        case 90: r = _mm512_alignr_epi64(va, vb, 90); break;
        case 91: r = _mm512_alignr_epi64(va, vb, 91); break;
        case 92: r = _mm512_alignr_epi64(va, vb, 92); break;
        case 93: r = _mm512_alignr_epi64(va, vb, 93); break;
        case 94: r = _mm512_alignr_epi64(va, vb, 94); break;
        case 95: r = _mm512_alignr_epi64(va, vb, 95); break;
        case 96: r = _mm512_alignr_epi64(va, vb, 96); break;
        case 97: r = _mm512_alignr_epi64(va, vb, 97); break;
        case 98: r = _mm512_alignr_epi64(va, vb, 98); break;
        case 99: r = _mm512_alignr_epi64(va, vb, 99); break;
        case 100: r = _mm512_alignr_epi64(va, vb, 100); break;
        case 101: r = _mm512_alignr_epi64(va, vb, 101); break;
        case 102: r = _mm512_alignr_epi64(va, vb, 102); break;
        case 103: r = _mm512_alignr_epi64(va, vb, 103); break;
        case 104: r = _mm512_alignr_epi64(va, vb, 104); break;
        case 105: r = _mm512_alignr_epi64(va, vb, 105); break;
        case 106: r = _mm512_alignr_epi64(va, vb, 106); break;
        case 107: r = _mm512_alignr_epi64(va, vb, 107); break;
        case 108: r = _mm512_alignr_epi64(va, vb, 108); break;
        case 109: r = _mm512_alignr_epi64(va, vb, 109); break;
        case 110: r = _mm512_alignr_epi64(va, vb, 110); break;
        case 111: r = _mm512_alignr_epi64(va, vb, 111); break;
        case 112: r = _mm512_alignr_epi64(va, vb, 112); break;
        case 113: r = _mm512_alignr_epi64(va, vb, 113); break;
        case 114: r = _mm512_alignr_epi64(va, vb, 114); break;
        case 115: r = _mm512_alignr_epi64(va, vb, 115); break;
        case 116: r = _mm512_alignr_epi64(va, vb, 116); break;
        case 117: r = _mm512_alignr_epi64(va, vb, 117); break;
        case 118: r = _mm512_alignr_epi64(va, vb, 118); break;
        case 119: r = _mm512_alignr_epi64(va, vb, 119); break;
        case 120: r = _mm512_alignr_epi64(va, vb, 120); break;
        case 121: r = _mm512_alignr_epi64(va, vb, 121); break;
        case 122: r = _mm512_alignr_epi64(va, vb, 122); break;
        case 123: r = _mm512_alignr_epi64(va, vb, 123); break;
        case 124: r = _mm512_alignr_epi64(va, vb, 124); break;
        case 125: r = _mm512_alignr_epi64(va, vb, 125); break;
        case 126: r = _mm512_alignr_epi64(va, vb, 126); break;
        case 127: r = _mm512_alignr_epi64(va, vb, 127); break;
        default: return 1;
    }
    _mm512_storeu_si512(got, r);
    return 0;
}
int main(void) {
    for (int i = 0; i < 8; i++) { a[i] = 1000000LL + i; b[i] = -2000000LL - i; }
    int bad = 0;
    for (int imm = 0; imm < 128; imm++) {
        long long got[8];
        int rc = pick(imm, got);
        int n = imm & 7;
        long long want[8];
        for (int i = 0; i < 8; i++) { int s = i + n; want[i] = (s < 8) ? b[s] : a[s - 8]; }
        if (rc || memcmp(got, want, sizeof want)) { bad++; printf("bad imm=%d got0=%lld want0=%lld\n", imm, got[0], want[0]); }
    }
    printf("bad=%d\n", bad);
    return bad != 0;
}
