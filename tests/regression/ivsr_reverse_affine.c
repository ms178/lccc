/*
 * Signed reverse-index recurrence regression for production x86-64 IVSR.
 * The first loop has the original array[k - 1 - i] shape. The typed helpers
 * cover direct byte offsets and the x86 SIB scales 2, 4, and 8, including
 * negative anchors into an interior pointer and empty/variable trip counts.
 */
#include <stdint.h>

#define N 64
#define MID (N / 2)

static int values[N];
static int8_t values8[N];
static int16_t values16[N];
static int32_t values32[N];
static int64_t values64[N];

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
    for (int i = 0; i < n; ++i)
      expected += (long long)values[i] * (n - i);
    if ((long long)reverse_prefix_sum(values, n) != expected)
      return n + 1;
  }

  /* Every anchor/trip pair stays within [values, values + N], including
     negative offsets from the interior base and the zero-trip boundary. */
  for (int anchor = -(MID - 1); anchor <= MID - 1; ++anchor) {
    int max_count = MID + anchor + 1;
    if (max_count > 16)
      max_count = 16;
    for (int count = 0; count <= max_count; ++count) {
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
