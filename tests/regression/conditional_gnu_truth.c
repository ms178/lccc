/* GNU a ?: b evaluates a once, tests its own scalar type (not the common
 * arm type or machine-word width), and evaluates b only when a is zero.
 * Self-contained so the same witness executes under all four ISA drivers. */
#define NOINLINE __attribute__((noinline))
#define CHECK(expr) do { if (!(expr)) return __LINE__; } while (0)
static volatile unsigned int evaluations;
static volatile unsigned int alternatives;
static volatile unsigned long long wide64 = 1ULL << 40;

NOINLINE static unsigned long long integer_arg(unsigned long long value)
{
    ++evaluations;
    return value;
}
NOINLINE static unsigned long long integer_other(void)
{
    ++alternatives;
    return 7;
}
NOINLINE static unsigned long long integer_choice(unsigned long long value)
{
    return integer_arg(value) ?: integer_other();
}
NOINLINE static float float_choice(float value) { return value ?: 7.0f; }
NOINLINE static double double_choice(double value) { return value ?: 7.0; }
NOINLINE static double double_to_integer_choice(double value) { return value ?: 7; }
NOINLINE static double integer_to_double_choice(unsigned long long value) { return value ?: 7.0; }
NOINLINE static int *pointer_choice(int *value, int *other) { return value ?: other; }
NOINLINE static _Complex double scalar_to_complex(double value) { return value ?: 3.0 + 4.0i; }
NOINLINE static _Complex double complex_choice(_Complex double value) { return value ?: 7; }

#ifdef __SIZEOF_INT128__
typedef unsigned __int128 wide_type;
static volatile wide_type wide128 = (wide_type)1 << 100;
NOINLINE static wide_type wide_arg(wide_type value)
{
    ++evaluations;
    return value;
}
NOINLINE static wide_type wide_choice(wide_type value) { return wide_arg(value) ?: integer_other(); }
/* These use the compile-time evaluators as well as runtime expression lowering. */
_Static_assert((((wide_type)1 << 100) ?: 7) == ((wide_type)1 << 100), "GNU full-width fold");
_Static_assert((1 ? ((wide_type)1 << 100) : 0) == ((wide_type)1 << 100), "full-width fold");
_Static_assert((1 ? ~0ULL : (wide_type)0) == (wide_type)~0ULL, "zero extend unsigned arm");
_Static_assert((-1LL ?: (__int128)0) == (__int128)-1, "sign extend signed arm");
NOINLINE static wide_type widen_unsigned(void) { return ~0ULL ?: (wide_type)0; }
#endif

int main(void)
{
    evaluations = alternatives = 0;
    CHECK(integer_choice(wide64) == wide64);
    CHECK(evaluations == 1 && alternatives == 0);
    CHECK(integer_choice(0) == 7);
    CHECK(evaluations == 2 && alternatives == 1);
    CHECK(integer_choice(~0ULL) == ~0ULL);
    CHECK(evaluations == 3 && alternatives == 1);
#ifdef __SIZEOF_INT128__
    CHECK(wide_choice(wide128) == wide128);
    CHECK(evaluations == 4 && alternatives == 1);
    CHECK(wide_choice(0) == 7);
    CHECK(evaluations == 5 && alternatives == 2);
    CHECK(widen_unsigned() == (wide_type)~0ULL);
#endif
    CHECK(float_choice(-0.0f) == 7.0f && float_choice(0.0f) == 7.0f);
    CHECK(double_choice(-0.0) == 7.0 && double_choice(0.0) == 7.0);
    CHECK(double_to_integer_choice(-0.0) == 7.0);
    CHECK(float_choice(1.5f) == 1.5f && float_choice(-2.5f) == -2.5f);
    CHECK(double_choice(1.5) == 1.5 && double_choice(-2.5) == -2.5);
    CHECK(integer_to_double_choice(wide64) == (double)wide64);
    CHECK(integer_to_double_choice(0) == 7.0);
    /* Nonzero subnormals and unordered values must not become the else arm. */
    CHECK(float_choice(0x1p-149f) == 0x1p-149f);
    CHECK(double_choice(0x1p-1074) == 0x1p-1074);
    {
        union { unsigned long long bits; double value; } nan;
        nan.bits = 0x7ff8000000000001ULL;
        double result = double_choice(nan.value);
        CHECK(result != result);
    }
    {
        int object = 0, other = 0;
        CHECK(pointer_choice(&object, &other) == &object);
        CHECK(pointer_choice((int *)0, &other) == &other);
    }
    {
        _Complex double z = scalar_to_complex(-0.0);
        CHECK(__real__ z == 3.0 && __imag__ z == 4.0);
        z = scalar_to_complex(2.0);
        CHECK(__real__ z == 2.0 && __imag__ z == 0.0);
        z = complex_choice(0.0 + 2.0i);
        CHECK(__real__ z == 0.0 && __imag__ z == 2.0);
        z = complex_choice(-0.0);
        CHECK(__real__ z == 7.0 && __imag__ z == 0.0);
    }
    return 0;
}
