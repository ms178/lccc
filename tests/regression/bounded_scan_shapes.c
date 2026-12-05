/* Held-out MB-44 shapes: byte/word payloads, both induction directions,
 * nondivisible bounds, dynamic bounds, and observable reads/writes. Expected
 * results come from the planted mismatch position, not an optimized scanner. */
#define NI __attribute__((noinline))
static volatile unsigned int observed;

#define SCAN(NAME, TYPE, BOUND) \
NI static unsigned int NAME(const TYPE *a, const TYPE *b, unsigned int bias) \
{ \
    unsigned int i = 0; \
    do { \
        unsigned int x = a[i], y = b[i]; \
        if (x != y) return i + (x ^ y) + bias; \
        ++i; \
    } while (i < BOUND); \
    return BOUND + bias; \
}
SCAN(bytes32, unsigned char, 32)
SCAN(words32, unsigned int, 32)
SCAN(bytes33, unsigned char, 33)
SCAN(observable32, volatile unsigned char, 32)

NI static unsigned int reverse32(const unsigned char *a, const unsigned char *b)
{
    int i = 31;
    do {
        unsigned int x = a[i], y = b[i];
        if (x != y) return (unsigned int)i + (x ^ y);
        --i;
    } while (i >= 0);
    return 32;
}

NI static unsigned int dynamic(const unsigned char *a, const unsigned char *b, unsigned int n)
{
    unsigned int i = 0;
    do {
        unsigned int x = a[i], y = b[i];
        if (x != y) return i + (x ^ y);
        ++i;
    } while (i < n);
    return n;
}

NI static unsigned int counted32(const unsigned char *a, const unsigned char *b)
{
    unsigned int i = 0;
    do {
        unsigned int x = a[i], y = b[i];
        ++observed;
        if (x != y) return i + (x ^ y);
        ++i;
    } while (i < 32);
    return 32;
}

int main(void)
{
    unsigned char a[33], b[33];
    unsigned int x[32], y[32];
    unsigned int pos, bit, i, bias, want32, want33;
    for (pos = 0; pos <= 33; ++pos) {
        for (bit = 0; bit < 8; ++bit) {
            for (i = 0; i < 33; ++i) a[i] = b[i] = (unsigned char)(i * 29 + 13);
            for (i = 0; i < 32; ++i) x[i] = y[i] = 0xf0123456U + i * 17013U;
            if (pos < 33) b[pos] ^= (unsigned char)(1U << bit);
            if (pos < 32) y[pos] ^= 1U << (bit + 24);
            want32 = pos < 32 ? pos + (1U << bit) : 32;
            want33 = pos < 33 ? pos + (1U << bit) : 33;
            for (bias = 0; bias < 7; ++bias) {
                if (bytes32(a, b, bias) != want32 + bias) return 1;
                if (bytes33(a, b, bias) != want33 + bias) return 2;
                if (observable32(a, b, bias) != want32 + bias) return 3;
                if (words32(x, y, bias) != (pos < 32 ? pos + (1U << (bit + 24)) : 32) + bias) return 4;
            }
            if (reverse32(a, b) != want32) return 5;
            for (i = 1; i <= 33; ++i)
                if (dynamic(a, b, i) != (pos < i ? pos + (1U << bit) : i)) return 6;
            observed = 0;
            if (counted32(a, b) != want32 || observed != (pos < 32 ? pos + 1 : 32)) return 7;
        }
    }
    return 0;
}
