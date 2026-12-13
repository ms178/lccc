#include <stdio.h>

__attribute__((noinline)) int i8_mul(signed char a,signed char b,signed char*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int i8_add(signed char a,signed char b,signed char*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int i8_sub(signed char a,signed char b,signed char*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int i16_mul(short a,short b,short*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int i16_add(short a,short b,short*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int i16_sub(short a,short b,short*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int i32_mul(int a,int b,int*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int i32_add(int a,int b,int*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int i32_sub(int a,int b,int*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int i64_mul(long long a,long long b,long long*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int i64_add(long long a,long long b,long long*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int i64_sub(long long a,long long b,long long*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int u8_mul(unsigned char a,unsigned char b,unsigned char*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int u8_add(unsigned char a,unsigned char b,unsigned char*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int u8_sub(unsigned char a,unsigned char b,unsigned char*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int u16_mul(unsigned short a,unsigned short b,unsigned short*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int u16_add(unsigned short a,unsigned short b,unsigned short*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int u16_sub(unsigned short a,unsigned short b,unsigned short*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int u32_mul(unsigned a,unsigned b,unsigned*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int u32_add(unsigned a,unsigned b,unsigned*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int u32_sub(unsigned a,unsigned b,unsigned*r){return __builtin_sub_overflow(a,b,r);}
__attribute__((noinline)) int u64_mul(unsigned long long a,unsigned long long b,unsigned long long*r){return __builtin_mul_overflow(a,b,r);}
__attribute__((noinline)) int u64_add(unsigned long long a,unsigned long long b,unsigned long long*r){return __builtin_add_overflow(a,b,r);}
__attribute__((noinline)) int u64_sub(unsigned long long a,unsigned long long b,unsigned long long*r){return __builtin_sub_overflow(a,b,r);}
/* Mixed signedness. This is the shape the i686 cross-term bug lived in and
   the same-signedness matrix below cannot reach: the wider compute type makes
   the LEFT operand zero-extended (high word 0) while the RIGHT operand is
   sign-extended (high word non-zero), so only the alo*bhi cross term is live.
   Reasoning from the left operand alone silently deletes it. */
__attribute__((noinline)) int mixed_mul(unsigned a, int b, int *r) {
    return __builtin_mul_overflow(a, b, r);
}
__attribute__((noinline)) int mixed2_mul(int a, unsigned b, int *r) {
    return __builtin_mul_overflow(a, b, r);
}
__attribute__((noinline)) int mixedu_mul(int a, unsigned b, unsigned *r) {
    return __builtin_mul_overflow(a, b, r);
}
__attribute__((noinline)) int mixedl_mul(unsigned long long a, long long b, long long *r) {
    return __builtin_mul_overflow(a, b, r);
}

int main(void){
  { signed char a=(signed char)(127),b=(signed char)(2),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul max*2 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(127),b=(signed char)(1),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul max+1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)(1),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul min-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(0),b=(signed char)(0),r=(signed char)99; int ov=i8_mul(a,b,&r);
    printf("i8_mul zero ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(127),b=(signed char)(2),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add max*2 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(127),b=(signed char)(1),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add max+1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)(1),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add min-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(0),b=(signed char)(0),r=(signed char)99; int ov=i8_add(a,b,&r);
    printf("i8_add zero ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(127),b=(signed char)(2),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub max*2 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(127),b=(signed char)(1),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub max+1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-127-1)),b=(signed char)(1),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub min-1 ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)((-1)),b=(signed char)((-1)),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { signed char a=(signed char)(0),b=(signed char)(0),r=(signed char)99; int ov=i8_sub(a,b,&r);
    printf("i8_sub zero ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(2),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul max*2 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)((-1)),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(1),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul max+1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)(1),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul min-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-1)),b=(short)((-1)),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(0),b=(short)(0),r=(short)99; int ov=i16_mul(a,b,&r);
    printf("i16_mul zero ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(2),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add max*2 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)((-1)),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(1),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add max+1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)(1),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add min-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-1)),b=(short)((-1)),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(0),b=(short)(0),r=(short)99; int ov=i16_add(a,b,&r);
    printf("i16_add zero ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(2),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub max*2 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)((-1)),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(32767),b=(short)(1),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub max+1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-32767-1)),b=(short)(1),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub min-1 ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)((-1)),b=(short)((-1)),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { short a=(short)(0),b=(short)(0),r=(short)99; int ov=i16_sub(a,b,&r);
    printf("i16_sub zero ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(2),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul max*2 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)((-1)),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(1),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul max+1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)(1),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul min-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-1)),b=(int)((-1)),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(1),b=(int)((-1)),r=(int)99; int ov=i32_mul(a,b,&r);
    printf("i32_mul one*-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(2),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add max*2 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)((-1)),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(1),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add max+1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)(1),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add min-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-1)),b=(int)((-1)),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(1),b=(int)((-1)),r=(int)99; int ov=i32_add(a,b,&r);
    printf("i32_add one*-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(2),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub max*2 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)((-1)),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub min*-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(2147483647),b=(int)(1),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub max+1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-2147483647-1)),b=(int)(1),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub min-1 ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)((-1)),b=(int)((-1)),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub neg*neg ov=%d r=" "%d" "\n",ov,r); }
  { int a=(int)(1),b=(int)((-1)),r=(int)99; int ov=i32_sub(a,b,&r);
    printf("i32_sub one*-1 ov=%d r=" "%d" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(2),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul max*2 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)((-1)),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul min*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(1),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul max+1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)(1),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul min-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-1LL)),b=(long long)((-1LL)),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul neg*neg ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(1LL),b=(long long)((-1LL)),r=(long long)99; int ov=i64_mul(a,b,&r);
    printf("i64_mul one*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(2),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add max*2 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)((-1)),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add min*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(1),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add max+1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)(1),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add min-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-1LL)),b=(long long)((-1LL)),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add neg*neg ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(1LL),b=(long long)((-1LL)),r=(long long)99; int ov=i64_add(a,b,&r);
    printf("i64_add one*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(2),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub max*2 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)((-1)),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub min*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(9223372036854775807LL),b=(long long)(1),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub max+1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-9223372036854775807LL-1)),b=(long long)(1),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub min-1 ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)((-1LL)),b=(long long)((-1LL)),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub neg*neg ov=%d r=" "%lld" "\n",ov,r); }
  { long long a=(long long)(1LL),b=(long long)((-1LL)),r=(long long)99; int ov=i64_sub(a,b,&r);
    printf("i64_sub one*-1 ov=%d r=" "%lld" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(2),r=(unsigned char)99; int ov=u8_mul(a,b,&r);
    printf("u8_mul max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_mul(a,b,&r);
    printf("u8_mul max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(0),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_mul(a,b,&r);
    printf("u8_mul 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(0),r=(unsigned char)99; int ov=u8_mul(a,b,&r);
    printf("u8_mul max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(1),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_mul(a,b,&r);
    printf("u8_mul 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(2),r=(unsigned char)99; int ov=u8_add(a,b,&r);
    printf("u8_add max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_add(a,b,&r);
    printf("u8_add max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(0),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_add(a,b,&r);
    printf("u8_add 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(0),r=(unsigned char)99; int ov=u8_add(a,b,&r);
    printf("u8_add max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(1),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_add(a,b,&r);
    printf("u8_add 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(2),r=(unsigned char)99; int ov=u8_sub(a,b,&r);
    printf("u8_sub max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_sub(a,b,&r);
    printf("u8_sub max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(0),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_sub(a,b,&r);
    printf("u8_sub 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(255),b=(unsigned char)(0),r=(unsigned char)99; int ov=u8_sub(a,b,&r);
    printf("u8_sub max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned char a=(unsigned char)(1),b=(unsigned char)(1),r=(unsigned char)99; int ov=u8_sub(a,b,&r);
    printf("u8_sub 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(2),r=(unsigned short)99; int ov=u16_mul(a,b,&r);
    printf("u16_mul max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_mul(a,b,&r);
    printf("u16_mul max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(0),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_mul(a,b,&r);
    printf("u16_mul 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(0),r=(unsigned short)99; int ov=u16_mul(a,b,&r);
    printf("u16_mul max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(1),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_mul(a,b,&r);
    printf("u16_mul 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(2),r=(unsigned short)99; int ov=u16_add(a,b,&r);
    printf("u16_add max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_add(a,b,&r);
    printf("u16_add max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(0),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_add(a,b,&r);
    printf("u16_add 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(0),r=(unsigned short)99; int ov=u16_add(a,b,&r);
    printf("u16_add max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(1),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_add(a,b,&r);
    printf("u16_add 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(2),r=(unsigned short)99; int ov=u16_sub(a,b,&r);
    printf("u16_sub max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_sub(a,b,&r);
    printf("u16_sub max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(0),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_sub(a,b,&r);
    printf("u16_sub 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(65535),b=(unsigned short)(0),r=(unsigned short)99; int ov=u16_sub(a,b,&r);
    printf("u16_sub max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned short a=(unsigned short)(1),b=(unsigned short)(1),r=(unsigned short)99; int ov=u16_sub(a,b,&r);
    printf("u16_sub 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(2),r=(unsigned)99; int ov=u32_mul(a,b,&r);
    printf("u32_mul max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_mul(a,b,&r);
    printf("u32_mul max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(0u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_mul(a,b,&r);
    printf("u32_mul 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(0),r=(unsigned)99; int ov=u32_mul(a,b,&r);
    printf("u32_mul max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(1u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_mul(a,b,&r);
    printf("u32_mul 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(2),r=(unsigned)99; int ov=u32_add(a,b,&r);
    printf("u32_add max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_add(a,b,&r);
    printf("u32_add max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(0u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_add(a,b,&r);
    printf("u32_add 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(0),r=(unsigned)99; int ov=u32_add(a,b,&r);
    printf("u32_add max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(1u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_add(a,b,&r);
    printf("u32_add 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(2),r=(unsigned)99; int ov=u32_sub(a,b,&r);
    printf("u32_sub max*2 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_sub(a,b,&r);
    printf("u32_sub max+1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(0u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_sub(a,b,&r);
    printf("u32_sub 0-1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(4294967295u),b=(unsigned)(0),r=(unsigned)99; int ov=u32_sub(a,b,&r);
    printf("u32_sub max*0 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned a=(unsigned)(1u),b=(unsigned)(1),r=(unsigned)99; int ov=u32_sub(a,b,&r);
    printf("u32_sub 1*1 ov=%d r=" "%u" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(2),r=(unsigned long long)99; int ov=u64_mul(a,b,&r);
    printf("u64_mul max*2 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_mul(a,b,&r);
    printf("u64_mul max+1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(0ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_mul(a,b,&r);
    printf("u64_mul 0-1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(0),r=(unsigned long long)99; int ov=u64_mul(a,b,&r);
    printf("u64_mul max*0 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(1ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_mul(a,b,&r);
    printf("u64_mul 1*1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(2),r=(unsigned long long)99; int ov=u64_add(a,b,&r);
    printf("u64_add max*2 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_add(a,b,&r);
    printf("u64_add max+1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(0ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_add(a,b,&r);
    printf("u64_add 0-1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(0),r=(unsigned long long)99; int ov=u64_add(a,b,&r);
    printf("u64_add max*0 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(1ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_add(a,b,&r);
    printf("u64_add 1*1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(2),r=(unsigned long long)99; int ov=u64_sub(a,b,&r);
    printf("u64_sub max*2 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_sub(a,b,&r);
    printf("u64_sub max+1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(0ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_sub(a,b,&r);
    printf("u64_sub 0-1 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(18446744073709551615ULL),b=(unsigned long long)(0),r=(unsigned long long)99; int ov=u64_sub(a,b,&r);
    printf("u64_sub max*0 ov=%d r=" "%llu" "\n",ov,r); }
  { unsigned long long a=(unsigned long long)(1ULL),b=(unsigned long long)(1),r=(unsigned long long)99; int ov=u64_sub(a,b,&r);
    printf("u64_sub 1*1 ov=%d r=" "%llu" "\n",ov,r); }
  {
    int r;
    int r2;
    { int ov=mixed_mul(1u,(int)-1,&r);      printf("mixed_mul 1,-1 ov=%d r=%d\n",ov,r); }
    { int ov=mixed_mul(2u,1073741824,&r);   printf("mixed_mul 2,min/2 ov=%d r=%d\n",ov,r); }
    { int ov=mixed_mul(0xFFFFFFFFu,(int)-1,&r); printf("mixed_mul umax,-1 ov=%d r=%d\n",ov,r); }
    { int ov=mixed_mul(3u,(int)-7,&r);      printf("mixed_mul 3,-7 ov=%d r=%d\n",ov,r); }
    { int ov=mixed2_mul((int)-1,1u,&r);     printf("mixed2_mul -1,1 ov=%d r=%d\n",ov,r); }
    { int ov=mixed2_mul((int)-7,3u,&r);     printf("mixed2_mul -7,3 ov=%d r=%d\n",ov,r); }
    { unsigned ur; int ov=mixedu_mul((int)-1,1u,&ur); printf("mixedu_mul -1,1 ov=%d r=%u\n",ov,ur); }
    { long long lr; int ov=mixedl_mul(1ULL,-1LL,&lr); printf("mixedl_mul 1,-1 ov=%d r=%lld\n",ov,lr); }
    { long long lr; int ov=mixedl_mul(2ULL,4611686018427387904LL,&lr); printf("mixedl_mul 2,2^62 ov=%d r=%lld\n",ov,lr); }
    (void)r2;
  }
  return 0; }