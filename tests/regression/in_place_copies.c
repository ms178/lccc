/* Fixture of tests/regression/check_in_place_copies.py: functions whose only
 * copy is one made to be written over, and a program that runs them.
 *
 * Each `NOINLINE` function below is pinned by the gate at its length; the
 * program prints one line, which is held against GCC 16.2's. */
#include <stdio.h>

typedef unsigned long long u64;
typedef unsigned int u32;
typedef unsigned __int128 u128;

#define NOINLINE __attribute__((noinline))

static u64 checksum = 1469598103934665603ull;

/* A one-operand consumer, and an address formed of its result: the index is
 * negated, or complemented, where it arrived, and scaled by the address. */
NOINLINE u64 at_negated(const u64 *p, int a) { return p[-a]; }
NOINLINE u64 at_inverted(const u64 *p, int a) { return p[~a]; }

/* A multiply as the consumer: FNV's step on an object in memory. */
NOINLINE void fnv_mix(u64 v) { checksum = (checksum ^ v) * 0x100000001b3ull; }

/* A constant multiple that reads a copy: the high half of a 128-bit product
 * by a constant. */
NOINLINE u128 times7(u128 x) { return x * 7; }
NOINLINE u128 times1000(u128 x) { return x * 1000; }

/* A choice on a 128-bit test for zero. */
NOINLINE int unless(__int128 c, int a, int b) { return !c ? a : b; }

/* Where the copy has to stay: its source is read again behind the
 * instruction that writes over the copy. */
NOINLINE u64 negated_and_itself(u64 a, u64 b) { return -a * b + a; }
NOINLINE u64 inverted_and_itself(u64 a, u64 b) { return (~a & b) ^ a; }
NOINLINE u64 scaled_and_itself(u64 a, u64 b) { return a * 1000003 + (a ^ b); }
NOINLINE u64 twice_indexed(const u64 *p, int a) { return p[-a] + (u64)(u32)-a; }

int main(void)
{
    static u64 table[64];
    u64 seed = 0x9e3779b97f4a7c15ull;
    for (int i = 0; i < 64; i++) {
        seed = seed * 6364136223846793005ull + 1442695040888963407ull;
        table[i] = seed;
    }
    const u64 *middle = table + 32;
    for (int i = -31; i <= 31; i++) {
        u128 wide = ((u128)table[(i + 32) & 63] << 64) | table[(i + 40) & 63];
        fnv_mix(at_negated(middle, i));
        fnv_mix(at_inverted(middle, i));
        fnv_mix((u64)times7(wide) ^ (u64)(times7(wide) >> 64));
        fnv_mix((u64)times1000(wide) ^ (u64)(times1000(wide) >> 64));
        fnv_mix((u64)unless((__int128)(i & 3 ? wide : 0), i, -i));
        fnv_mix((u64)unless((__int128)((u128)(i == 5) << 64), i, -i));
        fnv_mix(negated_and_itself(table[i & 63], seed));
        fnv_mix(inverted_and_itself(table[i & 63], seed));
        fnv_mix(scaled_and_itself(table[i & 63], seed));
        fnv_mix(twice_indexed(middle, i));
    }
    printf("in place %016llx\n", checksum);
    return 0;
}
