/* Explicit prototypes do not disable stack-allocation immediate constraints.
 * An object or nested function of the same spelling is a different callee;
 * its arguments may be entirely dynamic and are still evaluated once. */
typedef __SIZE_TYPE__ size_type;
typedef __UINTPTR_TYPE__ pointer_bits;
static volatile unsigned int wrong_body, calls, evaluations;
static unsigned char marker;

extern void *__builtin_alloca(size_type);
extern void *__builtin_alloca_with_align(size_type, size_type);
extern void *__builtin_alloca_with_align_and_max(size_type, size_type, size_type);

__attribute__((noinline)) static void *one(size_type n)
{ if (n != 17) ++wrong_body; ++calls; return &marker; }
__attribute__((noinline)) static void *two(size_type n, size_type a)
{ if (n != 17 || a != 3) ++wrong_body; ++calls; return &marker; }
__attribute__((noinline)) static void *three(size_type n, size_type a, size_type m)
{ if (n != 17 || a != 3 || m != 5) ++wrong_body; ++calls; return &marker; }
__attribute__((noinline)) static size_type request(void)
{ ++evaluations; return 17; }

int main(void)
{
    unsigned char *p = __builtin_alloca(request());
    unsigned char *q = __builtin_alloca_with_align(request(), 512);
    unsigned char *r = __builtin_alloca_with_align_and_max(request(), 4096, 1);
    unsigned int i;
    if (!p || !q || !r || ((pointer_bits)q & 63) || ((pointer_bits)r & 511)) return 1;
    for (i = 0; i < 17; ++i) { p[i] = (unsigned char)i; q[i] = (unsigned char)(i + 1); r[i] = (unsigned char)(i + 2); }
    for (i = 0; i < 17; ++i)
        if (p[i] != i || q[i] != i + 1 || r[i] != i + 2) return 2;
    {
        void *(*__builtin_alloca)(size_type) = one;
        void *(*__builtin_alloca_with_align)(size_type, size_type) = two;
        void *(*__builtin_alloca_with_align_and_max)(size_type, size_type, size_type) = three;
        volatile size_type alignment = 3, maximum = 5;
        if (__builtin_alloca(request()) != &marker) return 3;
        if (__builtin_alloca_with_align(request(), alignment) != &marker) return 4;
        if (__builtin_alloca_with_align_and_max(request(), alignment, maximum) != &marker) return 5;
    }
    {
        void *__builtin_alloca_with_align(size_type n, size_type a) { return two(n, a); }
        volatile size_type alignment = 3;
        if (__builtin_alloca_with_align(request(), alignment) != &marker) return 6;
    }
    return wrong_body || calls != 4 || evaluations != 7;
}
