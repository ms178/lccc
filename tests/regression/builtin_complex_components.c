/* GNU construction preserves the component type and does not implement
 * real + imag * I (which would contaminate real with an imaginary NaN).
 * No host complex ABI or libm oracle is needed by this freestanding witness. */
#define TYPE_IS(E, T) _Generic((E), T: 1, default: 0)
_Static_assert(TYPE_IS(__builtin_complex(1.0f, 2.0f), float _Complex), "float type");
_Static_assert(TYPE_IS(__builtin_complex(1.0, 2.0), double _Complex), "double type");
_Static_assert(TYPE_IS(__builtin_complex(1.0L, 2.0L), long double _Complex), "long double type");
_Static_assert(sizeof(__builtin_complex(1.0f, 2.0f)) == 2 * sizeof(float), "float layout");
_Static_assert(sizeof(__builtin_complex(1.0, 2.0)) == 2 * sizeof(double), "double layout");
_Static_assert(sizeof(__builtin_complex(1.0L, 2.0L)) == 2 * sizeof(long double), "long double layout");

static volatile unsigned int calls;
static volatile float real_f = 16777215.0f, imag_f = -123.5f;
static volatile double real_d = 9007199254740991.0, imag_d = -789.5;
static volatile long double real_l = 9007199254740993.0L;
static volatile long double imag_l = -9007199254740995.0L;

__attribute__((noinline)) static float read_f(int imag)
{
    ++calls;
    return imag ? imag_f : real_f;
}

__attribute__((noinline)) static double read_d(int imag)
{
    ++calls;
    return imag ? imag_d : real_d;
}

__attribute__((noinline)) static long double read_l(int imag)
{
    ++calls;
    return imag ? imag_l : real_l;
}

__attribute__((noinline)) static float _Complex make_f(void)
{
    return __builtin_complex(read_f(0), read_f(1));
}

__attribute__((noinline)) static double _Complex make_d(void)
{
    return __builtin_complex(read_d(0), read_d(1));
}

__attribute__((noinline)) static long double _Complex make_l(void)
{
    return __builtin_complex(read_l(0), read_l(1));
}

int main(void)
{
    calls = 0;
    float _Complex f = make_f();
    if (calls != 2 || __real__ f != real_f || __imag__ f != imag_f) return 1;
    double _Complex d = make_d();
    if (calls != 4 || __real__ d != real_d || __imag__ d != imag_d) return 2;
    long double _Complex l = make_l();
    if (calls != 6 || __real__ l != real_l || __imag__ l != imag_l) return 3;
    if (__real__ l - 9007199254740992.0L != 1.0L
        || __imag__ l + 9007199254740992.0L != -3.0L) return 4;
    /* Sign is part of construction, including when both components are zero. */
    real_d = -0.0;
    imag_d = 0.0;
    d = make_d();
    union { double value; unsigned long long bits; } r, i;
    r.value = __real__ d;
    i.value = __imag__ d;
    if (calls != 8 || r.bits != (1ULL << 63) || i.bits != 0) return 5;
    real_d = 17.0;
    imag_d = __builtin_nan("");
    d = make_d();
    if (calls != 10 || __real__ d != 17.0 || !__builtin_isnan(__imag__ d)) return 6;
    imag_d = __builtin_inf();
    d = make_d();
    if (calls != 12 || __real__ d != 17.0 || !__builtin_isinf(__imag__ d)) return 7;
    return 0;
}
