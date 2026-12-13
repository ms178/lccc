#include <stdio.h>
typedef unsigned u32; typedef unsigned long long u64; typedef long long i64; typedef int i32;
u32 g(u32 x);
u32 g(u32 x){ return x+1; }
__attribute__((noinline)) u64 twice(u32 a,u32 b){ u64 t=(u64)a*b; return t*(u64)b; }
__attribute__((noinline)) u64 m01(u32 a,u32 b){ return (u64)a*b; }
__attribute__((noinline)) u64 m02(u32 a,u32 b){ return (u64)a*b+7; }
__attribute__((noinline)) u64 m03(u32 a){ return (u64)a*9u; }
__attribute__((noinline)) u64 m04(u32 a,u32 b){ u64 t=(u64)a*b; u32 r=g(b); return t+r; }
__attribute__((noinline)) u64 m05(u32 a,u32 b){ u64 t=(u64)a*b; g(a); g(b); return t+t; }
__attribute__((noinline)) u64 m06(u32 a,u32 b){ u64 t=(u64)a*b; return t*(u64)b; }
__attribute__((noinline)) int  m07(u32 a,u32 b){ u64 t=(u64)a*b; return t>0x80000000ull; }
__attribute__((noinline)) u64 m08(u32 a,u32 b){ return twice(a,b)+1; }
__attribute__((noinline)) u64 m09(u32 a,u32 b,u32 c){ u64 t=(u64)a*b; return twice((u32)t,b)+c; }
__attribute__((noinline)) u64 m10(u32 a,u32 b){ u64 t=(u64)a*b; return twice((u32)t,b); }
__attribute__((noinline)) u64 m11(u32 a,u32 b){ u64 t=(u64)a*b; return t/3u; }
__attribute__((noinline)) u64 m12(u32 a,u32 b){ u64 t=(u64)a*b; return t%7u; }
__attribute__((noinline)) u64 m13(u32 a,u32 b){ u64 t=(u64)a*b; return t>>3; }
__attribute__((noinline)) i64 m14(i32 a,i32 b){ return (i64)a*(i64)b; }
__attribute__((noinline)) u64 m15(u32 a,u32 b){ u64 t=(u64)a*b; return t+b; }
__attribute__((noinline)) u64 m16(u32 a,u32 b){ u64 t=(u64)a*b; return t-b; }
int main(void){
  u32 xs[]={0,1,2,3,7,0x7FFFFFFF,0x80000000,0xFFFFFFFE,0xFFFFFFFF,0x12345678,0xDEADBEEF};
  for(unsigned i=0;i<sizeof xs/sizeof*xs;i++) for(unsigned j=0;j<sizeof xs/sizeof*xs;j++){
    u32 a=xs[i],b=xs[j];
    printf("%llu %llu %llu %llu %llu %llu %d %llu %llu %llu %llu %llu %llu %lld %llu %llu\n",
      (unsigned long long)m01(a,b),(unsigned long long)m02(a,b),(unsigned long long)m03(a),
      (unsigned long long)m04(a,b),(unsigned long long)m05(a,b),(unsigned long long)m06(a,b),
      m07(a,b),(unsigned long long)m08(a,b),(unsigned long long)m09(a,b,9),
      (unsigned long long)m10(a,b),(unsigned long long)m11(a,b),(unsigned long long)m12(a,b),
      (unsigned long long)m13(a,b),(long long)m14((i32)a,(i32)b),
      (unsigned long long)m15(a,b),(unsigned long long)m16(a,b));
  }
  return 0; }
