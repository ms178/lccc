/*
 * Signed reverse-index recurrence regression for production x86-64 IVSR.
 * The first loop has the original array[k - 1 - i] shape. Direct-count cases
 * cover empty and negative bounds; the typed helpers cover byte offsets and
 * x86 SIB scales 2, 4, and 8, including negative interior-pointer anchors.
 */
#include <limits.h>
#include <stdint.h>

#define N 64
#define MID (N / 2)

static int values[N];
static int8_t values8[N];
static int16_t values16[N];
static int32_t values32[N];
static int64_t values64[N];
static volatile int triangular_latch_ticks;

#if defined(__GNUC__)
#define NOINLINE __attribute__((noinline))
#else
#define NOINLINE
#endif

NOINLINE static int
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

/* A volatile side effect in the outer latch must prevent nest deletion. */
NOINLINE static int
reverse_prefix_sum_with_latch_effect(const int *array, int n)
{
  int sum = 0;
  for (int k = 1; k <= n; ++k, ++triangular_latch_ticks) {
    int anchor = k - 1;
    for (int i = 0; i < k; ++i)
      sum += array[anchor - i];
  }
  return sum;
}

/* Exercise the fused sign test with empty, negative, and positive bounds. */
NOINLINE static int
reverse_count_sum(const int *array, int count)
{
  int sum = 0;
  int anchor = count - 1;
  for (int i = 0; i < count; ++i)
    sum += array[anchor - i];
  return sum;
}

/* The counter remains observable after the loop, so exit fusion must decline. */
NOINLINE static int
reverse_sum_and_count(const int *array, int count)
{
  int i = 0;
  int sum = 0;
  int anchor = count - 1;
  for (; i < count; ++i)
    sum += array[anchor - i];
  return sum + i;
}

#define DEFINE_REVERSE_SUM(name, element_type)                               \
  NOINLINE static long long name(const element_type *array, int anchor,       \
                                 int count)                                    \
  {                                                                           \
    long long sum = 0;                                                        \
    for (int i = 0; i < count; ++i)                                           \
      sum += (long long)array[anchor - i];                                    \
    return sum;                                                               \
  }

DEFINE_REVERSE_SUM(reverse_i8, int8_t)
DEFINE_REVERSE_SUM(reverse_i16, int16_t)
DEFINE_REVERSE_SUM(reverse_i32, int32_t)
DEFINE_REVERSE_SUM(reverse_i64, int64_t)

#undef DEFINE_REVERSE_SUM

int
main(void)
{
  for (int i = 0; i < N; ++i) {
    values[i] = ((i * 17 + 9) & 31) - 16;
    values8[i] = (int8_t)(((i * 17 + 9) & 31) - 16);
    values16[i] = (int16_t)((i * 101 + 17) % 2001 - 1000);
    values32[i] = (int32_t)((i * 7919 + 31) % 20001 - 10000);
    values64[i] = (int64_t)((i * 104729 + 43) % 9973 - 4986);
  }

  for (int n = 0; n <= N; ++n) {
    long long expected = 0;
    int plain_sum = 0;
    for (int i = 0; i < n; ++i) {
      expected += (long long)values[i] * (n - i);
      plain_sum += values[i];
    }
    if ((long long)reverse_prefix_sum(values, n) != expected)
      return n + 1;
    triangular_latch_ticks = 0;
    if ((long long)reverse_prefix_sum_with_latch_effect(values, n) != expected
        || triangular_latch_ticks != n)
      return 2 * N + n + 1;
    if (reverse_sum_and_count(values, n) != plain_sum + n)
      return N + n + 1;
  }
  if (reverse_sum_and_count(values, -1) != 0)
    return 99;
  if (reverse_prefix_sum(values, -1) != 0
      || reverse_prefix_sum(values, INT_MIN) != 0)
    return 100;
  triangular_latch_ticks = 0;
  if (reverse_prefix_sum_with_latch_effect(values, -1) != 0
      || triangular_latch_ticks != 0)
    return 105;
  for (int count = -N; count <= N; ++count) {
    int expected = 0;
    for (int i = 0; i < count; ++i)
      expected += values[i];
    if (reverse_count_sum(values, count) != expected)
      return 101;
  }

  /* Every anchor/trip pair stays within [values, values + N], including
     negative offsets from the interior base and the zero-trip boundary. */
  for (int anchor = -(MID - 1); anchor <= MID - 1; ++anchor) {
    int max_count = MID + anchor + 1;
    if (max_count > 16)
      max_count = 16;
    for (int count = -2; count <= max_count; ++count) {
      long long expected8 = 0;
      long long expected16 = 0;
      long long expected32 = 0;
      long long expected64 = 0;
      for (int i = 0; i < count; ++i) {
        int index = MID + anchor - i;
        expected8 += values8[index];
        expected16 += values16[index];
        expected32 += values32[index];
        expected64 += values64[index];
      }
      if (reverse_i8(values8 + MID, anchor, count) != expected8)
        return 101;
      if (reverse_i16(values16 + MID, anchor, count) != expected16)
        return 102;
      if (reverse_i32(values32 + MID, anchor, count) != expected32)
        return 103;
      if (reverse_i64(values64 + MID, anchor, count) != expected64)
        return 104;
    }
  }
  return 0;
}
