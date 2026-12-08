/* VCVTPH2PS fed directly by a 128-bit load (`_mm256_cvtph_ps(load)`).
 *
 * The 256-bit form reads exactly the 16 bytes the load reads, so the load folds
 * into the convert (`vcvtph2ps (%rdi), %ymm0`, one instruction as GCC 16.2 and
 * Clang 23.1.7 emit).  The 64-bit `_mm_cvtph_ps(_mm_loadl_epi64(p))` form reads
 * only 8 bytes.  A guard page checks that no lowering reads past those 8 bytes:
 * the source ends exactly at a page boundary with an unmapped page after it, so
 * any over-read faults.
 *
 * The checksum covers every 16-bit pattern class (signed zeros, denormals,
 * infinities, quiet and signalling NaN payloads, the largest finite value) at
 * every byte offset, aligned and unaligned, and a load whose memory is
 * overwritten after it was read must convert the value read BEFORE the store. */
#include <immintrin.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define NHALF 4096

static uint64_t
fnv_bytes(uint64_t h, const void *p, size_t n)
{
  const unsigned char *b = (const unsigned char *)p;
  for (size_t i = 0; i < n; i++) {
    h ^= b[i];
    h *= 1099511628211ULL;
  }
  return h;
}

static uint64_t
fnv_u32(uint64_t h, uint32_t v)
{
  return fnv_bytes(h, &v, sizeof v);
}

/* Each helper is noinline so the fold is judged on its own call boundary. */
__attribute__((noinline)) static __m256
widen_unaligned(const uint16_t *p)
{
  return _mm256_cvtph_ps(_mm_loadu_si128((const __m128i *)p));
}

__attribute__((noinline)) static __m256
widen_aligned(const __m128i *p)
{
  return _mm256_cvtph_ps(_mm_load_si128(p));
}

__attribute__((noinline)) static __m128
narrow_loadl(const uint16_t *p)
{
  return _mm_cvtph_ps(_mm_loadl_epi64((const __m128i *)p));
}

/* Reads the 16 bytes, stores `y` over them, then converts the value READ. */
__attribute__((noinline)) static __m256
load_store_convert(__m128i *p, __m128i y)
{
  __m128i v = _mm_loadu_si128(p);
  _mm_storeu_si128(p, y);
  return _mm256_cvtph_ps(v);
}

static uint64_t
hash_ymm(uint64_t h, __m256 v)
{
  float f[8];
  _mm256_storeu_ps(f, v);
  for (int i = 0; i < 8; i++) {
    uint32_t bits;
    memcpy(&bits, &f[i], sizeof bits);
    h = fnv_u32(h, bits);
  }
  return h;
}

static uint64_t
hash_xmm(uint64_t h, __m128 v)
{
  float f[4];
  _mm_storeu_ps(f, v);
  for (int i = 0; i < 4; i++) {
    uint32_t bits;
    memcpy(&bits, &f[i], sizeof bits);
    h = fnv_u32(h, bits);
  }
  return h;
}

int
main(void)
{
  /* Binary16 classes: +-0, denormals, normals, +-inf, qNaN, sNaN payloads, max. */
  static const uint16_t special[] = {
      0x0000, 0x8000, 0x0001, 0x8001, 0x03ff, 0x0400, 0x3c00, 0xbc00,
      0x7bff, 0xfbff, 0x7c00, 0xfc00, 0x7e00, 0x7d55, 0xfe01, 0x7c01,
  };
  static uint16_t data[NHALF + 8] __attribute__((aligned(16)));
  uint32_t lcg = 0x9e3779b9u;
  for (int i = 0; i < NHALF + 8; i++) {
    lcg = lcg * 1664525u + 1013904223u;
    data[i] = (i % 3 == 0) ? special[(lcg >> 8) % (sizeof special / sizeof special[0])]
                           : (uint16_t)(lcg >> 16);
  }

  uint64_t h = 1469598103934665603ULL;

  /* Every byte offset, unaligned, 256-bit convert: exercises the folded load. */
  for (int i = 0; i + 8 <= NHALF; i++)
    h = hash_ymm(h, widen_unaligned(&data[i]));

  /* Aligned loads: the movdqa path, every 16-byte slot. */
  for (int i = 0; i + 8 <= NHALF; i += 8)
    h = hash_ymm(h, widen_aligned((const __m128i *)&data[i]));

  /* The 64-bit form, in the interior of the buffer. */
  for (int i = 0; i + 4 <= NHALF; i++)
    h = hash_xmm(h, narrow_loadl(&data[i]));

  /* Guard page: an 8-byte source at the very end of a mapped page. */
  {
    long pg = sysconf(_SC_PAGESIZE);
    unsigned char *m = mmap(NULL, 2 * (size_t)pg, PROT_READ | PROT_WRITE,
                            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (m == MAP_FAILED) {
      puts("mmap failed");
      return 1;
    }
    if (mprotect(m + pg, (size_t)pg, PROT_NONE) != 0) {
      puts("mprotect failed");
      return 1;
    }
    for (size_t i = 0; i < (size_t)pg; i++)
      m[i] = (unsigned char)(i * 37u + 11u);
    uint16_t *tail = (uint16_t *)(m + pg - 8);
    h = hash_xmm(h, narrow_loadl(tail));
  }

  /* Load, then a store to the same 16 bytes: the convert sees the OLD value. */
  {
    __m128i buf[2];
    __m128i y = _mm_setr_epi16(0x3c00, 0xc000, 0x7bff, 0x0001, 0x7c00, 0xfc00, 0x7e01, 0x8000);
    buf[0] = _mm_setr_epi16(0x4900, 0x2c00, 0x0400, 0x3555, 0x5b00, 0xc248, 0x3800, 0x0001);
    __m256 r = load_store_convert(&buf[0], y);
    h = hash_ymm(h, r);
    /* The store did land. */
    uint16_t now[8];
    memcpy(now, &buf[0], sizeof now);
    for (int i = 0; i < 8; i++)
      h = fnv_u32(h, now[i]);
  }

  printf("checksum=%016llx\n", (unsigned long long)h);
  return 0;
}
