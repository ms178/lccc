/*
 * Signed reverse-index recurrence regression for production x86-64 IVSR.
 * The inner-loop address is a[k - 1 - i]: the IV starts at zero, increments
 * by one, and its signed I32 difference is widened for the GEP.
 */
#define N 64

static int values[N];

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
  for (int i = 0; i < N; ++i)
    values[i] = ((i * 17 + 9) & 31) - 16;

  for (int n = 0; n <= N; ++n) {
    long long expected = 0;
    for (int i = 0; i < n; ++i)
      expected += (long long)values[i] * (n - i);
    if ((long long)reverse_prefix_sum(values, n) != expected)
      return n + 1;
  }
  return 0;
}
