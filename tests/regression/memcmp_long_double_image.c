/* IrConst::LongDouble stores binary128 internally, even when a target
 * object uses x87. Bounded memcmp expansion exposes integer loads of the
 * object: the constant-image pass must not substitute the internal encoding.
 * Exclude x87 padding, which is unspecified, but compare every value byte. */
#include <float.h>
#include <stdarg.h>
#ifdef LF_FREESTANDING
/* Same value contract, linked to the cross gate's separate O0 byte helpers. */
extern void *memcpy(void *, const void *, __SIZE_TYPE__);
extern int memcmp(const void *, const void *, __SIZE_TYPE__);
#else
#include <stdio.h>
#include <string.h>
#endif

/* Exactly 2^63 + 1, without an incidental soft-float arithmetic helper
 * at -O0 in the freestanding gate. The object/value-byte contract is unchanged. */
#define PRECISE_LDBL 0x1.0000000000000002p63L

#define VALUE_BYTES (LDBL_MANT_DIG == 64 ? 10 : sizeof(long double))
#define CASE(name, value)                                                     \
    __attribute__((noinline)) static int name(int tag, ...) {                 \
        long double expected = (value);                                      \
        (void)tag;                                                           \
        va_list ap;                                                          \
        va_start(ap, tag);                                                    \
        long double got = va_arg(ap, long double);                            \
        va_end(ap);                                                          \
        unsigned char a[VALUE_BYTES], b[VALUE_BYTES];                         \
        memcpy(a, &expected, VALUE_BYTES);                                    \
        memcpy(b, &got, VALUE_BYTES);                                         \
        return memcmp(a, b, VALUE_BYTES) != 0;                                \
    }

CASE(precise, PRECISE_LDBL)
CASE(negative, -(PRECISE_LDBL))
CASE(fraction, 0x1.0123456789abcdep-4L)
CASE(tiny, 0x1p-16382L)
CASE(large, 0x1p16383L)
CASE(positive_zero, 0.0L)
CASE(negative_zero, -0.0L)
CASE(one, 1.0L)

int main(void) {
    int bad = precise(0, PRECISE_LDBL)
        | negative(0, -(PRECISE_LDBL))
        | fraction(0, 0x1.0123456789abcdep-4L)
        | tiny(0, 0x1p-16382L) | large(0, 0x1p16383L)
        | positive_zero(0, 0.0L) | negative_zero(0, -0.0L) | one(0, 1.0L);
#ifndef LF_FREESTANDING
    puts(bad ? "FAIL long double image" : "OK long double image");
#endif
    return bad != 0;
}
