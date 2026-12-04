/* An i686 narrow frame-slot load into a register is NOT a 32-bit kill.
 *
 * The i686 text peephole proves "this scratch register is dead" by scanning
 * forward from a seed `movl $IMM, %C` to the first line it believes has
 * overwritten `%C`. It used to classify `LineKind::LoadEbp` structurally,
 * without reading the `MoveSize` the classifier stores with it, so a byte or
 * word frame-slot load (`movb -off(%ebp), %al`) counted as a full dword write.
 * That stopped the scan early and let the fold delete a seed constant whose
 * upper three bytes were still live.
 *
 * The narrow loads come from the small-struct copy path, which stages each
 * trailing 1- or 2-byte chunk through a scratch register; that is the only
 * place the i686 emitter produces a narrowed frame-slot load at all, and it
 * only appears at -O0 (from -O1 up the chunk is widened). The i686 text
 * peephole runs at every optimization level, so this is a live path, and the
 * `-O0 -m32` sidecar is deliberate.
 *
 * Every copied value is written through a `volatile` sink and read back, so a
 * wrongly deleted constant changes the observable result instead of only
 * shrinking the assembly.
 */
#include <stdio.h>

typedef struct { char a[3]; } S3;
typedef struct { char a[5]; } S5;
typedef struct { short a[3]; } S6;
typedef struct { char a[7]; } S7;

__attribute__((noinline)) static S3 cp3(S3 v) { S3 w = v; return w; }
__attribute__((noinline)) static S5 cp5(S5 v) { S5 w = v; return w; }
__attribute__((noinline)) static S6 cp6(S6 v) { S6 w = v; return w; }
__attribute__((noinline)) static S7 cp7(S7 v) { S7 w = v; return w; }

static volatile unsigned sink;

int main(void) {
  int failed = 0;

  {
    S3 v = {{ (char)0x11, (char)0x22, (char)0x33 }};
    S3 w = cp3(v);
    sink = (unsigned char)w.a[0] * 65536u + (unsigned char)w.a[1] * 256u +
           (unsigned char)w.a[2];
    if (sink != 0x112233u) {
      printf("S3 got %06x expected 112233\n", (unsigned)sink);
      failed = 1;
    }
  }
  {
    S5 v = {{ 1, 2, 3, 4, 5 }};
    S5 w = cp5(v);
    sink = (unsigned char)w.a[0] + (unsigned char)w.a[1] * 2u +
           (unsigned char)w.a[2] * 3u + (unsigned char)w.a[3] * 4u +
           (unsigned char)w.a[4] * 5u;
    if (sink != 1u + 4u + 9u + 16u + 25u) {
      printf("S5 got %u expected 55\n", (unsigned)sink);
      failed = 1;
    }
  }
  {
    S6 v = {{ 0x1234, -7, 300 }};
    S6 w = cp6(v);
    sink = (unsigned)w.a[0] + (unsigned)(unsigned short)w.a[1] * 1000u +
           (unsigned)w.a[2] * 100000u;
    if (sink != 0x1234u + (unsigned)(unsigned short)-7 * 1000u + 300u * 100000u) {
      printf("S6 got %u\n", (unsigned)sink);
      failed = 1;
    }
  }
  {
    S7 v = {{ 9, 8, 7, 6, 5, 4, 3 }};
    S7 w = cp7(v);
    sink = 0;
    for (int i = 0; i < 7; i++) {
      sink = sink * 10u + (unsigned char)w.a[i];
    }
    if (sink != 9876543u) {
      printf("S7 got %u expected 9876543\n", (unsigned)sink);
      failed = 1;
    }
  }
  return failed;
}
