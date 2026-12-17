/*
 * Synthetic IVSR workload: reverse-prefix sums exercise a signed affine
 * array index, array[k - 1 - i]. The repeated calls keep the inner loop hot
 * while varying the prefix length to avoid a constant-work benchmark.
 */
#include <stdio.h>

#define ARRAY_N 256
#ifndef PASSES
#define PASSES 2048U
#endif

static int samples[ARRAY_N];

#if defined(__GNUC__)
__attribute__((noinline))
#endif
static int
reverse_prefix_sum(const int *array, int n)
{
  int sum = 0;
  for (int k = 1; k <= n; ++k) {
    int anchor = k - 1;
    for (int i = 0; i < k; ++i)
      sum += array[anchor - i];
  }
  return sum;
}

int
main(void)
{
  long long actual = 0;
  long long expected = 0;

  for (int i = 0; i < ARRAY_N; ++i)
    samples[i] = ((i * 17 + 9) & 31) - 16;

  for (unsigned int pass = 0; pass < PASSES; ++pass) {
    int n = ARRAY_N - (int)(pass & 63U);
    actual += (long long)reverse_prefix_sum(samples, n) * (pass + 1U);

    long long one_prefix = 0;
    for (int i = 0; i < n; ++i)
      one_prefix += (long long)samples[i] * (n - i);
    expected += one_prefix * (pass + 1U);
  }

  if (actual != expected)
    return 1;
  printf("%lld\n", actual);
  return 0;
}
