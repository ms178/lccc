/* Partial copy-ins into a local aggregate, which the scalar memcpy lowering
 * rewrites to typed loads/stores so that aggregate SROA can split the object.
 *
 * Covered shapes:
 *  - a partial copy from a parameter, before and inside a loop, with the
 *    loop reading unaligned source bytes;
 *  - a partially initialised object whose address escapes to a noinline
 *    callee (must stay in memory, and the escape must observe every write);
 *  - a copy from a pointer loaded from memory (no provable root);
 *  - a whole-object copy-in (form 5's shape) and a copy-out;
 *  - a volatile aggregate assignment, which must keep volatile semantics.
 * The oracle is GCC 16.2; the output is a checksum over every value.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    uint64_t a;
    uint32_t b;
    uint32_t c;
    uint64_t d;
} Obj;

typedef struct {
    uint32_t x;
    uint32_t y;
} Pair;

static uint64_t sink_state;

__attribute__((noinline)) static void observe(const Obj *o) {
    sink_state = sink_state * 1000003u + o->a + o->b + o->c + o->d;
}

__attribute__((noinline)) static uint64_t partial_copy_loop(const unsigned char *buf, unsigned n) {
    Obj o;
    o.b = 7;
    o.c = n;
    o.d = 0;
    memcpy(&o.a, buf, 8);
    uint64_t acc = 0;
    for (unsigned i = 0; i < n; i++) {
        memcpy(&o.a, buf + i, 8); /* unaligned source, partial copy-in */
        acc = acc * 31u + o.a + o.b + o.c;
        o.d ^= o.a;
    }
    return acc ^ o.d;
}

__attribute__((noinline)) static uint64_t escaping_partial(const unsigned char *buf) {
    Obj o;
    o.b = 0x11223344u;
    o.c = 0x55667788u;
    o.d = 0x0102030405060708ull;
    memcpy(&o.a, buf + 3, 4);      /* partial copy-in, 4 of 8 bytes */
    observe(&o);                   /* the address escapes: every write must land */
    memcpy(&o.a, buf + 9, 8);      /* second partial copy after the escape */
    observe(&o);
    return o.a ^ o.b ^ o.c ^ o.d;
}

__attribute__((noinline)) static uint64_t copy_from_loaded_pointer(const unsigned char *const *slot) {
    Obj o;
    memset(&o, 0, sizeof o);
    const unsigned char *p = *slot;
    memcpy(&o.b, p, 4);            /* source root comes from a Load */
    memcpy(&o.c, p + 4, 4);
    return (uint64_t)o.b * 3u + o.c;
}

__attribute__((noinline)) static uint64_t whole_object_copy(const Obj *src) {
    Obj local;
    memcpy(&local, src, sizeof local); /* whole-object copy-in: form 5's shape */
    local.b += 1;
    Obj out;
    memcpy(&out, &local, sizeof out);  /* whole-object copy between locals */
    return out.a + out.b + out.c + out.d;
}

__attribute__((noinline)) static uint64_t volatile_assign(const Pair *src) {
    Pair local = *src;
    volatile Pair v;
    v = local;                     /* volatile aggregate store */
    return (uint64_t)v.x * 1000u + v.y;
}

int main(void) {
    unsigned char buf[64];
    for (unsigned i = 0; i < sizeof buf; i++) {
        buf[i] = (unsigned char)(i * 37u + 11u);
    }
    for (unsigned n = 0; n < 40; n++) {
        printf("loop n=%u -> %llu\n", n, (unsigned long long)partial_copy_loop(buf, n));
    }
    printf("escaping -> %llu\n", (unsigned long long)escaping_partial(buf));
    const unsigned char *p = buf + 5;
    printf("loaded-ptr -> %llu\n", (unsigned long long)copy_from_loaded_pointer(&p));
    Obj src = {0x0102030405060708ull, 1, 2, 3};
    printf("whole -> %llu\n", (unsigned long long)whole_object_copy(&src));
    Pair pr = {12, 34};
    printf("volatile -> %llu\n", (unsigned long long)volatile_assign(&pr));
    printf("observed -> %llu\n", (unsigned long long)sink_state);
    return 0;
}
