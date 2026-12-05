/* GCC's constant-query contexts are not ordinary initializer-value folding.
   File scope never propagates const objects into a query. Function scope does
   so only with optimization, including local-static initialization and eager
   __builtin_choose_expr selectors. Query arguments remain unevaluated. */
#define NOINLINE __attribute__((noinline))
/* The dedicated gate supplies an independent expectation. The automatic
   standalone corpus also compiles this file, using its normal mode macro. */
#ifndef EXPECT_OBJECT_QUERY
#ifdef __OPTIMIZE__
#define EXPECT_OBJECT_QUERY 1
#else
#define EXPECT_OBJECT_QUERY 0
#endif
#endif

static const int file_constant = 3;
static const volatile int observable_constant = 3;
static int file_query = __builtin_constant_p(file_constant);
static int file_nested_query = __builtin_constant_p(file_constant) ? 13 : 17;
static int effects;

NOINLINE static int local_query(void) {
    const int value = 3;
    return __builtin_constant_p(value);
}
NOINLINE static int local_static_query(void) {
    static const int value = 3;
    static int answer = __builtin_constant_p(value);
    return answer;
}
NOINLINE static int global_in_local_initializer(void) {
    static int answer = __builtin_constant_p(file_constant);
    return answer;
}
NOINLINE static int local_automatic_initializer(void) {
    const int value = 3;
    int answer = __builtin_constant_p(value) ? 13 : 17;
    return answer;
}
NOINLINE static int required_selector(void) {
    const int value = 3;
    return __builtin_choose_expr(__builtin_constant_p(value), 13, 17);
}
NOINLINE static int effectful(void) {
    ++effects;
    return 3;
}
NOINLINE static int queries_of_effects(void) {
    int local = 0;
    int value = __builtin_constant_p(local++)
        + __builtin_constant_p(effectful())
        + __builtin_constant_p(observable_constant);
    return value + local + effects;
}
NOINLINE static int value_identities(int value) {
    /* A value identity is still a valid query proof at O0. */
    return __builtin_constant_p(value * 0)
        + __builtin_constant_p(value ? 3 : 3);
}

/* A same-named file-scope declaration is not the parameter's binding. Its
   existence must not prematurely answer a query that inlining can prove. */
static inline int shadowed_parameter(int file_constant) {
    return __builtin_constant_p(file_constant);
}
static inline int unshadowed_parameter(int other) {
    return __builtin_constant_p(other);
}

int main(void) {
    if (file_query != 0 || file_nested_query != 17) return 1;
    if (local_query() != EXPECT_OBJECT_QUERY) return 2;
    if (local_static_query() != EXPECT_OBJECT_QUERY) return 3;
    if (global_in_local_initializer() != EXPECT_OBJECT_QUERY) return 4;
    if (local_automatic_initializer() != (EXPECT_OBJECT_QUERY ? 13 : 17)) return 5;
    if (required_selector() != (EXPECT_OBJECT_QUERY ? 13 : 17)) return 6;
    if (queries_of_effects() != 0 || effects != 0) return 7;
    if (value_identities(7) != 2) return 8;
    if (shadowed_parameter(7) != EXPECT_OBJECT_QUERY) return 9;
    if (unshadowed_parameter(7) != EXPECT_OBJECT_QUERY) return 10;
    return 0;
}
