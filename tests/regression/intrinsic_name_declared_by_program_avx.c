/* The 256-bit half of intrinsic_name_declared_by_program.c: a name of an AVX
   intrinsic the program declares for itself, over scalars, is the program's
   function with the ISA enabled as well.  (A file of its own because a test
   that spells a `_mm256_` name must enable AVX: check_isa_fixture_flags.py.)  */
#include <stdio.h>

double _mm256_add_pd(double a, double b);
long _mm256_extract_epi64(long a, int index);

__attribute__((noinline)) double wide(double a, double b)
{
    return _mm256_add_pd(a, b) + _mm256_add_pd(b, a);
}

__attribute__((noinline)) long lane(long a, int index)
{
    return _mm256_extract_epi64(a, index);
}

double _mm256_add_pd(double a, double b) { return a * 10.0 + b; }
long _mm256_extract_epi64(long a, int index) { return a * 100 + index; }

int main(void)
{
    volatile int index = 7;
    printf("%g %ld\n", wide(3.0, 4.0), lane(5, index));
    return 0;
}
