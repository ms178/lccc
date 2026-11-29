/* A public intrinsic name the program declares for itself, with a type the
   intrinsic cannot have, is the program's own function: GCC has no builtin
   of that name, `<xmmintrin.h>` is what makes it one.

   gcc.c-torture/compile/pr39928-2.c declares `_mm_sub_ps` and `_mm_mul_ps`
   over `typedef _Complex float __m128;` and calls them.  lccc lowered the
   names as the intrinsics whatever their declaration: over operands that
   were no vectors at first, and then, once the type of an intrinsic call was
   checked, with "no declaration of '_mm_sub_ps' is in scope".

   The functions below are defined here and do not compute what the
   intrinsics of their names compute, so a call that reached the intrinsic
   prints different numbers.  */
#include <stdio.h>

typedef _Complex float __m128;
extern __m128 _mm_sub_ps(__m128 __A, __m128 __B);
extern __m128 _mm_mul_ps(__m128 __A, __m128 __B);

/* A 256-bit name over scalars, and one whose declaration is a prototype in
   block scope. */
double _mm256_add_pd(double a, double b);

__attribute__((noinline)) __m128 vq_nbest(const __m128 *codebook, __m128 d, __m128 in)
{
    return _mm_sub_ps(d, _mm_mul_ps(in, *codebook++));
}

__attribute__((noinline)) double wide(double a, double b)
{
    return _mm256_add_pd(a, b) + _mm256_add_pd(b, a);
}

__attribute__((noinline)) long through_a_pointer(long (*f)(long, long), long a, long b)
{
    return f(a, b);
}

long _mm_add_epi32(long a, long b);

__m128 _mm_sub_ps(__m128 a, __m128 b) { return a - b + 100.0f; }
__m128 _mm_mul_ps(__m128 a, __m128 b) { return a * b + 1000.0f * 1.0iF; }
double _mm256_add_pd(double a, double b) { return a * 10.0 + b; }
long _mm_add_epi32(long a, long b) { return a * 1000 + b; }

int main(void)
{
    __m128 book[2] = { 2.0f + 3.0f * 1.0iF, 5.0f - 1.0f * 1.0iF };
    __m128 r = vq_nbest(book, 1.5f + 0.5f * 1.0iF, 4.0f - 2.0f * 1.0iF);
    printf("%g %g\n", (double)__real__ r, (double)__imag__ r);
    printf("%g\n", wide(3.0, 4.0));
    printf("%ld %ld\n", _mm_add_epi32(7, 9), through_a_pointer(_mm_add_epi32, 7, 9));
    return 0;
}
