#define _GNU_SOURCE
#include <stddef.h>
#include <sys/mman.h>
#include <unistd.h>
#define EQ(N) int bm_equal##N(const void *,const void *);
EQ(2) EQ(3) EQ(4) EQ(5) EQ(7) EQ(8) EQ(9) EQ(15) EQ(16) EQ(17) EQ(23) EQ(31) EQ(32) EQ(33) EQ(47) EQ(48) EQ(49) EQ(63) EQ(64) EQ(65) EQ(128)
int bm_order8(const void *,const void *);
int bm_head(const void *,int);
int bm_head_reverse(const void *,int);
static unsigned char *map(size_t page) {
    void *p=mmap(0,3*page,PROT_NONE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    if(p==MAP_FAILED) return 0;
    if(mprotect((char *)p+page,page,PROT_READ|PROT_WRITE)) { munmap(p,3*page); return 0; }
    return (unsigned char *)p+page;
}
int main(void) {
    long queried=sysconf(_SC_PAGESIZE);
    if(queried<2048) return 90;
    size_t page=(size_t)queried;
    unsigned char *left=map(page),*right=map(page);
    if(!left||!right) return 91;
    const struct { unsigned n; int (*equal)(const void *,const void *); } cases[]={
#define ROW(N) {N,bm_equal##N}
        ROW(2),ROW(3),ROW(4),ROW(5),ROW(7),ROW(8),ROW(9),ROW(15),ROW(16),ROW(17),ROW(23),ROW(31),ROW(32),ROW(33),ROW(47),ROW(48),ROW(49),ROW(63),ROW(64),ROW(65),ROW(128)
    };
    for(unsigned k=0;k<sizeof(cases)/sizeof(cases[0]);++k) {
        unsigned n=cases[k].n;
        /* Independently vary both page ends and every cache-line offset.
         * Matching offsets alone miss address-swap and one-sided tail bugs. */
        for(unsigned left_edge=0;left_edge<2;++left_edge) {
          for(unsigned right_edge=0;right_edge<2;++right_edge) {
            for(unsigned left_shift=0;left_shift<64;++left_shift) {
              for(unsigned right_shift=0;right_shift<64;++right_shift) {
                unsigned char *a=left+(left_edge?left_shift:page-n-left_shift);
                unsigned char *b=right+(right_edge?right_shift:page-n-right_shift);
                for(unsigned i=0;i<n;++i) a[i]=b[i]=(unsigned char)(i*17+128);
                if(!cases[k].equal(a,b)||!cases[k].equal(a,a)||!cases[k].equal(b,b)) return 1;
                for(unsigned i=0;i<n;++i) {
                    unsigned char bit=(unsigned char)(1u<<(i%8));
                    b[i]^=bit;
                    if(cases[k].equal(a,b)||cases[k].equal(b,a)) return 2;
                    if(n==8) {
                        int want=(a[i]>b[i])-(a[i]<b[i]);
                        if(bm_order8(a,b)!=want||bm_order8(b,a)!=-want) return 3;
                    }
                    b[i]^=bit;
                }
              }
            }
          }
        }
        /* Real, partially overlapping ranges (neither an alias UB nor a
         * restrict promise). The final byte of the shifted range is legal. */
        unsigned char *overlap=left+page-n-1;
        for(unsigned i=0;i<=n;++i) overlap[i]=(unsigned char)(i*31);
        if(cases[k].equal(overlap,overlap+1)||cases[k].equal(overlap+1,overlap)) return 5;
    }
    unsigned char *tail=left+page-1024;
    for(unsigned i=0;i<1024;++i) tail[i]=0;
    tail[1023]=255;
    if(!bm_head(tail,0)||bm_head(tail,-1)||!bm_head_reverse(tail,-1)) return 4;
    if(munmap(left-page,3*page)||munmap(right-page,3*page)) return 92;
    return 0;
}
