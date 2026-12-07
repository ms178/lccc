/*
 * LLVM #61223: a conditional arm ending in an empty `Unreachable` block has
 * no defined continuation.  On odd inputs, odd_halve must equal n / 2; even
 * inputs are intentionally never passed because they reach undefined behavior.
 *
 * The `defined_choice` control has two ordinary return paths.  It catches an
 * over-broad CFG rewrite that treats a real alternative as unreachable.
 */
#define NOINLINE __attribute__((noinline))

NOINLINE unsigned odd_halve(unsigned n) {
    if ((n & 1u) == 0) __builtin_unreachable();
    return (n - 1u) / 2u;
}

NOINLINE unsigned defined_choice(unsigned n) {
    if ((n & 1u) != 0) return 31u;
    return 17u;
}

int main(void) {
    static const unsigned odd_values[] = {
        1u, 3u, 5u, 7u, 0x7fffffffu, 0x80000001u, 0xfffffffdu, 0xffffffffu
    };
    for (unsigned i = 0; i < sizeof(odd_values) / sizeof(odd_values[0]); ++i) {
        unsigned n = odd_values[i];
        if (odd_halve(n) != n / 2u) return 1;
        if (defined_choice(n) != 31u) return 2;
        if (defined_choice(n + 1u) != 17u) return 3;
    }
    return 0;
}
