/* MB-44 direct bounded-memory contracts. Compile this separately from the
 * freestanding libc helper so its definitions do not withdraw library policy. */
typedef __SIZE_TYPE__ size_t;
extern void *memchr(const void *, int, size_t);
extern int memcmp(const void *, const void *, size_t);
extern int bcmp(const void *, const void *, size_t);
extern size_t strnlen(const char *, size_t);
#define NI __attribute__((noinline))
#define EQ(N) NI int bm_equal##N(const void *a,const void *b) { return memcmp(a,b,N)==0; }
EQ(2) EQ(3) EQ(4) EQ(5) EQ(7) EQ(8) EQ(9) EQ(15) EQ(16) EQ(17) EQ(23) EQ(31) EQ(32) EQ(33) EQ(47) EQ(48) EQ(49) EQ(63) EQ(64) EQ(65) EQ(128)
NI int bm_bcmp31(const void *a,const void *b) { return bcmp(a,b,31)!=0; }
NI int bm_bcmp64(const void *a,const void *b) { return bcmp(a,b,64)!=0; }
#if defined(__x86_64__)
NI __attribute__((target("sse2"))) int bm_equal64_sse2(const void *a,const void *b) {
    return memcmp(a,b,64)==0;
}
NI __attribute__((target("no-sse2"))) int bm_equal64_no_sse(const void *a,const void *b) {
    return memcmp(a,b,64)==0;
}
NI __attribute__((target("avx2"))) int bm_equal64_avx2(const void *a,const void *b) {
    return memcmp(a,b,64)==0;
}
NI __attribute__((target("no-avx2"))) int bm_equal64_no_avx2(const void *a,const void *b) {
    return memcmp(a,b,64)==0;
}
#endif
NI int bm_order8(const void *a,const void *b) { int r=memcmp(a,b,8); return (r>0)-(r<0); }
NI int bm_order64(const void *a,const void *b) { int r=memcmp(a,b,64); return (r>0)-(r<0); }
NI int bm_head(const void *a,int c) { return memchr(a,c,1024)==a; }
NI int bm_head_reverse(const void *a,int c) { return a!=memchr(a,c,1024); }
NI int bm_head_literal(int c) { const char *p="abac\200"; return memchr(p,c,5)==p; }
NI int bm_head_literal_reverse(int c) { const char *p="abac\200"; return p!=memchr(p,c,5); }
NI int bm_head_dynamic(const void *a,int c,size_t n) { return memchr(a,c,n)==a; }
NI void *bm_full(const void *a,int c) { return memchr(a,c,1024); }
NI int bm_multi(const void *a,int c) { void *p=memchr(a,c,1024); return (p==a)+2*(p!=0); }
NI int bm_other(const void *a,const void *b,int c) { return memchr(a,c,1024)==b; }
NI size_t bm_length(size_t n) { return strnlen(&"xxxabc\0def"[3],n); }
NI size_t bm_empty(size_t n) { return strnlen("",n); }
NI size_t bm_opaque(const char *p,size_t n) { return strnlen(p,n); }
NI const char *bm_bound(size_t n) { return memchr("ab\0cdefg\200",'e',n); }
NI const char *bm_needle(int c) { return memchr("aba\0\200",c,5); }
NI const char *bm_many(int c) { return memchr("abcde",c,5); }
NI size_t bm_effect(unsigned *calls,size_t *bound) {
    return strnlen(((*calls)++,"abc"),(*bound)++);
}
NI int bm_head_effect(const void *p,unsigned *calls,int *c) {
    return memchr(((*calls)++,p),(*c)++,1024)==p;
}

NI int bm_two_heads(const void *p,int c,int d) {
    return (memchr(p,c,1024)==p)+2*(memchr(p,d,1024)!=p);
}
NI int bm_head_branch(const void *p,int c,int which) {
    int result;
    if(which) result=memchr(p,c,1024)==p;
    else result=5;
    return result+which;
}
NI int bm_head_loop(const void *p,int c) {
    int sum=0;
    for(int i=0;i<3;++i) sum+=memchr(p,c+i,1024)==p;
    return sum;
}

#ifndef BM_NO_MAIN
static int equal_at(const unsigned char *a,const unsigned char *b,unsigned n) {
    for(unsigned i=0;i<n;++i) if(a[i]!=b[i]) return 0;
    return 1;
}
static int order_at(const unsigned char *a,const unsigned char *b,unsigned n) {
    for(unsigned i=0;i<n;++i) if(a[i]!=b[i]) return (a[i]>b[i])-(a[i]<b[i]);
    return 0;
}
static void *find_at(unsigned char *a,int c,unsigned n) {
    for(unsigned i=0;i<n;++i) if(a[i]==(unsigned char)c) return a+i;
    return (void *)0;
}
int main(void) {
    unsigned char storage_a[1088],storage_b[1088];
    for(unsigned i=0;i<1088;++i) storage_a[i]=storage_b[i]=(unsigned char)(i*73+19);
    for(unsigned alignment=0;alignment<16;++alignment) {
        unsigned char *a=storage_a+alignment,*b=storage_b+((alignment*7)%16);
        for(unsigned i=0;i<1024;++i) b[i]=a[i];
        for(unsigned position=0;position<=129;++position) {
            if(position<129) b[position]^=(unsigned char)(1u<<(position%8));
#define CHECK(N) if(bm_equal##N(a,b)!=equal_at(a,b,N)) return 1
            CHECK(2); CHECK(3); CHECK(4); CHECK(5); CHECK(7); CHECK(8); CHECK(9);
            CHECK(15); CHECK(16); CHECK(17); CHECK(23); CHECK(31); CHECK(32); CHECK(33); CHECK(47); CHECK(48); CHECK(49);
            CHECK(63); CHECK(64); CHECK(65); CHECK(128);
            if(bm_bcmp31(a,b)==equal_at(a,b,31)||bm_bcmp64(a,b)==equal_at(a,b,64)) return 2;
#if defined(__x86_64__)
            if(bm_equal64_sse2(a,b)!=equal_at(a,b,64)||bm_equal64_no_sse(a,b)!=equal_at(a,b,64)) return 20;
            if(bm_equal64_no_avx2(a,b)!=equal_at(a,b,64)) return 25;
#ifdef BM_RUN_AVX2
            if(bm_equal64_avx2(a,b)!=equal_at(a,b,64)) return 26;
#endif
#endif
            if(bm_order8(a,b)!=order_at(a,b,8)||bm_order64(a,b)!=order_at(a,b,64)) return 3;
            if(position<129) b[position]^=(unsigned char)(1u<<(position%8));
        }
        for(int c=-256;c<512;++c) {
            int first=a[0]==(unsigned char)c;
            if(bm_head_literal(c)!=((unsigned char)c=='a')||bm_head_literal_reverse(c)==((unsigned char)c=='a')) return 21;
            void *found=find_at(a,c,1024);
            if(bm_head(a,c)!=first||bm_head_reverse(a,c)==first) return 4;
            if(bm_two_heads(a,c,c+1)!=first+2*(a[0]!=(unsigned char)(c+1))) return 22;
            if(bm_head_branch(a,c,1)!=first+1||bm_head_branch(a,c,0)!=5) return 23;
            int sum=0;
            for(int i=0;i<3;++i) sum+=a[0]==(unsigned char)(c+i);
            if(bm_head_loop(a,c)!=sum) return 24;
            if(bm_full(a,c)!=found||bm_multi(a,c)!=(found==a)+2*(found!=0)) return 5;
            if(bm_other(a,a+1,c)!=(found==a+1)) return 6;
            if(bm_head_dynamic(a,c,0)!=0||bm_head_dynamic(a,c,1)!=first) return 7;
            const char *literal=bm_needle(c);
            const unsigned char bytes[5]={'a','b','a',0,128};
            int at=-1;
            for(int i=0;i<5;++i) if(at<0&&bytes[i]==(unsigned char)c) at=i;
            if((literal!=0)!=(at>=0)) return 8;
            if(literal && (unsigned char)*literal!=(unsigned char)c) return 9;
            /* Distinguish repeated 'a' at offset zero from offset two by the
             * following byte; pointer identity across separate literals is
             * deliberately not assumed. */
            if((unsigned char)c=='a' && literal[1]!='b') return 10;
            unsigned calls=0; int copy=c;
            if(bm_head_effect(a,&calls,&copy)!=first||calls!=1||copy!=c+1) return 11;
        }
    }
    for(unsigned i=0;i<256;++i) {
        unsigned char a[8]={0},b[8]={0};
        for(unsigned j=0;j<256;++j) {
            a[0]=(unsigned char)i;b[0]=(unsigned char)j;
            if(bm_order8(a,b)!=order_at(a,b,8)) return 12;
            a[0]=b[0]=0;a[7]=(unsigned char)i;b[7]=(unsigned char)j;
            if(bm_order8(a,b)!=order_at(a,b,8)) return 13;
            a[7]=b[7]=0;
        }
    }
    for(size_t n=0;n<24;++n) {
        if(bm_length(n)!=(n<3?n:3)||bm_empty(n)!=0) return 14;
        const char *found=bm_bound(n);
        if((found!=0)!=(n>5)|| (found && *found!='e')) return 15;
        unsigned calls=0; size_t copy=n;
        if(bm_effect(&calls,&copy)!=(n<3?n:3)||calls!=1||copy!=n+1) return 16;
    }
    if(bm_length((size_t)-1)!=3||bm_empty((size_t)-1)!=0) return 17;
    if(!bm_bound((size_t)-1)||*bm_bound((size_t)-1)!='e') return 18;
    if(!bm_head_dynamic((void *)0,7,0)) return 19;
    return 0;
}
#endif
