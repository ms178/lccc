/* A memset over a prefix of a local aggregate. When the prefix covers whole
 * fields, SROA expands it into one constant store per covered field and
 * leaves the rest of the object to its own stores. When the prefix ends inside
 * a field, the object must stay in memory and the call must run. Both paths
 * are checked against GCC 16.2, including a copy-out that forces the gap
 * carriers to tile the object.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    uint64_t a;
    uint64_t b;
    uint32_t c;
    uint32_t d;
} Obj;                       /* 24 bytes: fields at 0, 8, 16, 20 */

__attribute__((noinline)) static uint64_t whole_fields(uint64_t seed) {
    Obj s;
    s.a = seed;
    s.b = seed * 3 + 1;
    s.c = (uint32_t)seed ^ 0x55u;
    s.d = (uint32_t)(seed >> 7);
    memset(&s, 0, 8);            /* covers field a exactly */
    return s.a + s.b * 7 + s.c * 13 + s.d * 17;
}

__attribute__((noinline)) static uint64_t straddle(uint64_t seed) {
    Obj s;
    s.a = seed;
    s.b = seed * 5;
    s.c = 9;
    s.d = 10;
    memset(&s, 0x5A, 12);        /* ends inside field b: must not expand */
    return s.a + s.b * 3 + s.c * 5 + s.d * 11;
}

__attribute__((noinline)) static void copy_out(Obj *out, uint64_t seed) {
    Obj s;
    s.a = seed;
    s.b = ~seed;
    s.c = (uint32_t)seed;
    s.d = 0xDEADu;
    memset(&s, 0xA7, 4);         /* covers the low half of field a only */
    memcpy(out, &s, sizeof s);   /* copy-out makes every byte observable */
}

__attribute__((noinline)) static uint64_t zero_then_read(uint64_t seed) {
    Obj s;
    s.a = seed;
    s.b = seed + 2;
    s.c = 4;
    s.d = 6;
    memset(&s.b, 0, 8);          /* a field, not the object's first byte */
    return s.a * 3 + s.b * 5 + s.c * 7 + s.d * 11;
}

int main(void) {
    uint64_t total = 0;
    for (uint64_t seed = 1; seed <= 64; seed++) {
        total = total * 131 + whole_fields(seed * 0x9E3779B97F4A7C15ull);
        total = total * 131 + straddle(seed);
        total = total * 131 + zero_then_read(seed * 1000003u);
        Obj out;
        memset(&out, 0xCC, sizeof out);
        copy_out(&out, seed);
        for (size_t i = 0; i < sizeof out; i++)
            total = total * 131 + ((const unsigned char *)&out)[i];
    }
    printf("%016llx\n", (unsigned long long)total);
    return 0;
}
