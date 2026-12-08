#include <inttypes.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>

/* Keep the reduced ICU #249185 shape in a separate function so the codegen
 * gate can inspect it without the exhaustive caller folding into the body. */
__attribute__((noinline)) int parse_wide(uint16_t ch, int prefix) {
    uint16_t d = (uint16_t)(ch - 48);
    int w = (int)ch;
    int v = w - 48;
    int ok = d < 10;
    int r = ok ? v : -1;
    return r > -1 ? prefix + r : -1;
}

/* The same modular-guard/sentinel shape at U32 width. CVP must prove the
 * direct U32 subtraction predicate and relate it to the I64 spelling without
 * assuming that subtraction cannot wrap. */
__attribute__((noinline)) int64_t parse_wide_u32(uint32_t ch, int64_t prefix) {
    uint32_t d = ch - UINT32_C(48);
    int64_t w = (int64_t)ch - INT64_C(48);
    int64_t r = d < UINT32_C(10) ? w : -1;
    return r > -1 ? prefix + r : -1;
}

/* Isolated witness for the same-condition select/add fold. The inner arm is
 * selected only when c is true, exactly when the outer select observes sum. */
__attribute__((noinline)) int same_condition_select_add(
    _Bool c, int x, int yes, int no, int other
) {
    int chosen = c ? yes : no;
    int sum = x + chosen;
    return c ? sum : other;
}

int main(void) {
    static const int prefixes[] = {
        INT_MIN, INT_MIN + 1, -49, -1, 0, 1, INT_MAX - 9, INT_MAX,
    };
    uint64_t checksum = UINT64_C(0x9e3779b185ebca87);
    for (uint32_t raw = 0; raw <= UINT16_MAX; ++raw) {
        for (unsigned i = 0; i < sizeof prefixes / sizeof prefixes[0]; ++i) {
            checksum = checksum * UINT64_C(0x100000001b3)
                + (uint32_t)parse_wide((uint16_t)raw, prefixes[i]);
        }
    }

    static const uint32_t u32_edges[] = {
        0, 1, 47, 48, 49, 56, 57, 58,
        UINT32_MAX - 9, UINT32_MAX - 1, UINT32_MAX,
    };
    static const int64_t wide_prefixes[] = {
        INT64_MIN, INT64_MIN + 1, -49, -1, 0, 1, INT64_MAX - 9, INT64_MAX,
    };
    for (unsigned ch = 0; ch < sizeof u32_edges / sizeof u32_edges[0]; ++ch) {
        for (unsigned i = 0; i < sizeof wide_prefixes / sizeof wide_prefixes[0]; ++i) {
            checksum = checksum * UINT64_C(0x100000001b3)
                + (uint64_t)parse_wide_u32(u32_edges[ch], wide_prefixes[i]);
        }
    }
    uint32_t state = UINT32_C(0x6d2b79f5);
    for (unsigned i = 0; i < 100000; ++i) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        int64_t prefix = (int64_t)(int32_t)(state ^ (state >> 16));
        checksum = checksum * UINT64_C(0x100000001b3)
            + (uint64_t)parse_wide_u32(state, prefix);
    }

    static const int values[] = {
        INT_MIN, INT_MIN + 1, -1, 0, 1, INT_MAX - 1, INT_MAX,
    };
    for (unsigned c = 0; c != 2; ++c) {
        for (unsigned xi = 0; xi < sizeof values / sizeof values[0]; ++xi) {
            for (unsigned yi = 0; yi < sizeof values / sizeof values[0]; ++yi) {
                for (unsigned ni = 0; ni < sizeof values / sizeof values[0]; ++ni) {
                    for (unsigned oi = 0; oi < sizeof values / sizeof values[0]; ++oi) {
                        int x = values[xi];
                        int yes = values[yi];
                        int no = values[ni];
                        int other = values[oi];
                        int actual = same_condition_select_add((_Bool)c, x, yes, no, other);
                        int expected = c ? x + yes : other;
                        if (actual != expected) {
                            fprintf(stderr, "same-condition select/add mismatch\n");
                            return 1;
                        }
                        checksum = checksum * UINT64_C(0x100000001b3)
                            + (uint32_t)actual;
                    }
                }
            }
        }
    }
    printf("%016" PRIx64 "\n", checksum);
    return 0;
}
