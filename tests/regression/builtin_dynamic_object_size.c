/* GP-18: direct dynamic extents, not arbitrary pointer-flow inference.
 * TEST_PRECISE_EXTENTS makes every new candidate path mandatory, including O0.
 * Vendor precision differs at O0 and for Clang's minimum subobject mode.
 */
typedef __SIZE_TYPE__ size_t;
#define Q(p, k) __builtin_dynamic_object_size((p), (k))
#define S(p, k) __builtin_object_size((p), (k))
#define UNKNOWN ((size_t)-1)
#ifndef TEST_PRECISE_EXTENTS
#define TEST_PRECISE_EXTENTS 0
#endif
#define REQUIRE(c, n) do { if (!(c)) return (n); } while (0)
static volatile size_t length = 23;
static volatile int choose;
static volatile unsigned volatile_index;
static unsigned effects;
static _Atomic unsigned atomic_index;

static size_t remaining(size_t size, long offset) {
    return offset < 0 || (size_t)offset > size ? 0 : size - (size_t)offset;
}

__attribute__((noinline)) int fixed_offset(long index, size_t unsigned_index) {
    char a[24] = {0};
    int words[7] = {0};
    char matrix[3][5] = {{0}};
    REQUIRE(Q(a + index, 0) == remaining(24, index), 1);
    REQUIRE(Q(a + 8 - index, 0) == remaining(24, 8-index), 2);
    REQUIRE(Q(a + 8 + index, 0) == remaining(24, 8+index), 3);
    REQUIRE(Q(&a[index], 1) == remaining(24, index), 4);
    REQUIRE(Q(&index[a], 1) == remaining(24, index), 5);
    REQUIRE(Q(words + index, 0) == remaining(sizeof(words), index * (long)sizeof(int)), 6);
    REQUIRE(Q(a + unsigned_index, 0) == (unsigned_index > 24 ? 0 : 24-unsigned_index), 7);
    REQUIRE(Q(a + 1ULL, 0) == 23, 16);
    REQUIRE(Q(a + 0xffffffffffffffffULL, 0) == 0, 17);
    REQUIRE(Q(&matrix[1][index], 0) == remaining(15, 5+index), 8);
#if defined(__clang__) && !TEST_PRECISE_EXTENTS
    /* Clang 23.1.7 retains the enclosing array here even in subobject mode;
     * GCC and the candidate retain the selected five-byte row. */
    REQUIRE(Q(&matrix[1][index], 1) == remaining(sizeof(matrix), 5+index), 9);
#else
    REQUIRE(Q(&matrix[1][index], 1) == remaining(5, index), 9);
#endif
    return 0;
}

__attribute__((noinline)) int cached_vla(size_t n, size_t offset) {
    unsigned count = 0;
    char a[(++count, n)];
    for (size_t i=0; i<n; ++i) a[i]=0;
    n += 9;
    REQUIRE(Q(a, 0) == n-9, 10);
    REQUIRE(Q(&a, 1) == n-9, 11);
    REQUIRE(Q(a + offset, 0) == (offset > n-9 ? 0 : n-9-offset), 12);
    REQUIRE(count == 1, 13);
    return 0;
}

__attribute__((noinline)) int conditional_extent(int condition, size_t offset) {
    char a[24] = {0}, b[9] = {0};
    REQUIRE(S(condition ? a : b, 0) == 24, 20);
    REQUIRE(S(condition ? a : b, 2) == 9, 21);
    REQUIRE(Q(condition ? a : b, 0) == (condition ? 24 : 9), 22);
    REQUIRE(Q(condition ? a+offset : b+offset, 0) ==
            remaining(condition ? 24 : 9, (long)offset), 23);
#if TEST_PRECISE_EXTENTS || !defined(__clang__)
    REQUIRE(S(condition ? a : b, 3) == 9, 24);
    REQUIRE(Q(condition ? a : b, 3) == (condition ? 24 : 9), 25);
#endif
    return 0;
}

__attribute__((noinline)) int mixed_extent(int condition, double fractional,
                                         char *unknown, const size_t *forbidden) {
    char a[24] = {0}, b[9] = {0};
    REQUIRE(S(condition ? a : unknown, 0) == UNKNOWN, 50);
    REQUIRE(S(condition ? a : unknown, 2) == 0, 51);
    size_t mixed = Q(condition ? a : unknown, 0);
    REQUIRE(mixed == (condition ? 24 : UNKNOWN)
            || (!TEST_PRECISE_EXTENTS && mixed == UNKNOWN), 52);
    REQUIRE(Q(condition ? a : b+*forbidden, 0) == 24, 53);
    REQUIRE(Q(fractional ? a : b, 0) == (fractional ? 24 : 9), 55);
    return 0;
}

int main(void) {
    int result = 0;
    char a[24] = {0};
    /* Execution bytes, not the UTF-8 byte length of the parser's carrier. */
    REQUIRE(S("A\200\377\0Z", 0) == 6, 30);
    REQUIRE(S("\377", 1) == 2, 31);
    REQUIRE(S(L"\U0001f642", 0) == sizeof(L"\U0001f642"), 32);
    REQUIRE(S(u"\U0001f642", 0) == sizeof(u"\U0001f642"), 33);
    REQUIRE(S(__builtin_choose_expr(1, a, (effects++, a)), 0) == 24, 34);
    REQUIRE(Q(__builtin_choose_expr(0, (effects++, a), a), 0) == 24, 35);
#if !defined(__clang__)
    /* Clang warns on these intentional constant truth conversions under
     * -Wall/-Wextra; fractional runtime truth is tested for every compiler. */
    REQUIRE(S(0.25 ? a : (effects++, a), 0) == 24, 47);
    REQUIRE(Q((1ULL << 63) ? a : (effects++, a), 0) == 24, 48);
#endif
#if !defined(__clang__)
    REQUIRE(Q(a + volatile_index, 0) == UNKNOWN, 36);
    REQUIRE(Q(a + effects++, 0) == UNKNOWN, 37);
    REQUIRE(Q((effects++ ? a : a+1), 0) == UNKNOWN, 38);
    REQUIRE(Q(choose ? a : a+1, 0) == UNKNOWN, 39);
    REQUIRE(Q(a + -volatile_index, 0) == UNKNOWN, 41);
    REQUIRE(Q(a + !volatile_index, 0) == UNKNOWN, 42);
    REQUIRE(Q(a + ~volatile_index, 0) == UNKNOWN, 43);
    REQUIRE(Q(a + -atomic_index, 0) == UNKNOWN, 44);
    REQUIRE(Q(a + sizeof(char[++effects]), 0) == UNKNOWN, 45);
    REQUIRE(Q(a + (effects ? 0 : volatile_index), 0) == UNKNOWN, 46);
    /* A known right-hand comma value must not erase the query's refusal
     * of evaluated condition effects, nor execute the volatile/atomic read. */
    REQUIRE(S((effects++, 1) ? a : a+1, 0) == UNKNOWN, 56);
    REQUIRE(Q((effects++, 0) ? a : a+1, 0) == UNKNOWN, 57);
    REQUIRE(S((volatile_index, 1) ? a : a+1, 0) == UNKNOWN, 58);
    REQUIRE(Q((volatile_index, 0) ? a : a+1, 0) == UNKNOWN, 59);
    REQUIRE(S((atomic_index, 1) ? a : a+1, 0) == UNKNOWN, 60);
    REQUIRE(Q((atomic_index, 0) ? a : a+1, 0) == UNKNOWN, 61);
#endif
    REQUIRE(effects == 0, 40);
#if TEST_PRECISE_EXTENTS || defined(__OPTIMIZE__)
    for (long i=-28; i<=32; ++i) {
        result = fixed_offset(i, (size_t)i);
        if (result) return result;
    }
    result = mixed_extent(!choose, 0.25, (char *)0, (const size_t *)0);
    if (result) return result;
    result = mixed_extent(!choose, 0.0, (char *)0, (const size_t *)0);
    if (result) return result;
    for (size_t i=0; i<32; ++i) {
        result = cached_vla(length, i);
        if (result) return result;
        result = conditional_extent(choose, i);
        if (result) return result;
        result = conditional_extent(!choose, i);
        if (result) return result;
    }
#endif
    (void)result;
    (void)length;
    (void)choose;
    (void)volatile_index;
    (void)&atomic_index;
    return 0;
}
