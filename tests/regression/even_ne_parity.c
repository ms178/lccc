/*
 * Reduced witness for LLVM #234717: an even-constant inequality guarded by
 * the same value's low-bit test. The positive functions expose each operand
 * ordering and the signed/unsigned widths; the controls differ by exactly one
 * premise and must not be rewritten as the XOR form.
 */
typedef unsigned char u8;
typedef unsigned int u32;
typedef signed int i32;
typedef unsigned long long u64;
typedef signed long long i64;

#define NOINLINE __attribute__((noinline))

NOINLINE int even_u8(u8 x) {
    return (x != 0xa4u) & ((x & 1u) == 0u);
}

NOINLINE int even_u32(u32 x) {
    return (x != 4u) & ((x & 1u) == 0u);
}

NOINLINE int even_u32_reversed(u32 x) {
    return ((0u == (x & 1u)) & (4u != x));
}

NOINLINE int even_i32(i32 x) {
    return (x != -4) & ((x & 1) == 0);
}

NOINLINE int even_u64(u64 x) {
    return (x != 0x123456789abcde00ULL) & ((x & 1ULL) == 0ULL);
}

NOINLINE int even_i64(i64 x) {
    return (x != (-9223372036854775807LL - 1LL)) & ((x & 1LL) == 0LL);
}

/* One-premise-away controls for the production matcher. */
NOINLINE int odd_constant(u32 x) {
    return (x != 5u) & ((x & 1u) == 0u);
}

NOINLINE int wider_mask(u32 x) {
    return (x != 4u) & ((x & 3u) == 0u);
}

NOINLINE int different_input(u32 x, u32 y) {
    return (x != 4u) & ((y & 1u) == 0u);
}

NOINLINE int odd_bit_test(u32 x) {
    return (x != 4u) & ((x & 1u) != 0u);
}

static u64 checksum = 1469598103934665603ULL;

static void mix(u64 value) {
    checksum ^= value;
    checksum *= 1099511628211ULL;
}

static void record(u64 tag, u64 input, int actual, int expected) {
    mix(tag);
    mix(input);
    mix((u64)(unsigned int)actual);
    mix((u64)(unsigned int)expected);
    mix((u64)(actual != expected));
}

static int expect_even_unsigned(u64 x, u64 excluded) {
    return x != excluded && (x & 1u) == 0;
}

static int expect_even_signed_i32(i32 x) {
    return x != -4 && x % 2 == 0;
}

static int expect_even_signed_i64(i64 x) {
    return x != (-9223372036854775807LL - 1LL) && x % 2LL == 0;
}

extern int printf(const char *, ...);

int main(void) {
    for (u32 x = 0; x < 256u; ++x) {
        const u8 value = (u8)x;
        record(1, x, even_u8(value), expect_even_unsigned(value, 0xa4u));
    }

    for (u32 x = 0; x < 65536u; ++x) {
        record(2, x, even_u32(x), expect_even_unsigned(x, 4u));
        record(3, x, even_u32_reversed(x), expect_even_unsigned(x, 4u));
        record(4, x, odd_constant(x), x != 5u && (x & 1u) == 0u);
        record(5, x, wider_mask(x), x != 4u && (x & 3u) == 0u);
        record(6, x, odd_bit_test(x), x != 4u && (x & 1u) != 0u);
        record(7, x, even_i32((i32)x), expect_even_signed_i32((i32)x));
        record(8, x, different_input(x, x ^ 0x5a5aU),
               x != 4u && ((x ^ 0x5a5aU) & 1u) == 0u);
    }

    {
        const u32 edge[] = {
            0u, 1u, 2u, 3u, 4u, 5u, 0x7fffffffu, 0x80000000u,
            0xfffffff0u, 0xfffffffeu, 0xffffffffu,
        };
        for (unsigned i = 0; i < sizeof(edge) / sizeof(edge[0]); ++i) {
            const u32 x = edge[i];
            record(9, x, even_u32(x), expect_even_unsigned(x, 4u));
            record(10, x, even_u32_reversed(x), expect_even_unsigned(x, 4u));
            record(11, x, odd_constant(x), x != 5u && (x & 1u) == 0u);
            record(12, x, wider_mask(x), x != 4u && (x & 3u) == 0u);
            record(13, x, odd_bit_test(x), x != 4u && (x & 1u) != 0u);
        }
    }

    {
        u32 x = 0x9e3779b9U;
        for (unsigned i = 0; i < 100000; ++i) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            record(14, x, even_u32(x), expect_even_unsigned(x, 4u));
            record(15, x, even_u32_reversed(x), expect_even_unsigned(x, 4u));
            record(16, x, odd_constant(x), x != 5u && (x & 1u) == 0u);
            record(17, x, wider_mask(x), x != 4u && (x & 3u) == 0u);
            record(18, x, odd_bit_test(x), x != 4u && (x & 1u) != 0u);
        }
    }

    {
        const u64 edge[] = {
            0ULL, 1ULL, 2ULL, 3ULL, 0x123456789abcde00ULL,
            0x123456789abcde01ULL, 0x7ffffffffffffffeULL,
            0x7fffffffffffffffULL, 0x8000000000000000ULL,
            0x8000000000000001ULL, 0xfffffffffffffffeULL,
            0xffffffffffffffffULL,
        };
        for (unsigned i = 0; i < sizeof(edge) / sizeof(edge[0]); ++i) {
            const u64 x = edge[i];
            record(19, x, even_u64(x), expect_even_unsigned(x, 0x123456789abcde00ULL));
            record(20, x, even_i64((i64)x), expect_even_signed_i64((i64)x));
        }
    }

    {
        u64 x = 0xd1b54a32d192ed03ULL;
        for (unsigned i = 0; i < 100000; ++i) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            record(21, x, even_u64(x), expect_even_unsigned(x, 0x123456789abcde00ULL));
            record(22, x, even_i64((i64)x), expect_even_signed_i64((i64)x));
        }
    }

    {
        const i32 edge[] = {
            (-2147483647 - 1), -2147483647, -5, -4, -3, -2, -1,
            0, 1, 2, 3, 4, 5, 2147483647,
        };
        for (unsigned i = 0; i < sizeof(edge) / sizeof(edge[0]); ++i) {
            record(23, (u32)edge[i], even_i32(edge[i]), expect_even_signed_i32(edge[i]));
        }
        const i64 wide_edge[] = {
            (-9223372036854775807LL - 1LL), -9223372036854775807LL,
            -5LL, -4LL, -3LL, -2LL, -1LL, 0LL, 1LL, 2LL, 3LL, 4LL, 5LL,
            9223372036854775807LL,
        };
        for (unsigned i = 0; i < sizeof(wide_edge) / sizeof(wide_edge[0]); ++i) {
            record(24, (u64)wide_edge[i], even_i64(wide_edge[i]), expect_even_signed_i64(wide_edge[i]));
        }
    }

    printf("%016llx\n", checksum);
    return 0;
}
