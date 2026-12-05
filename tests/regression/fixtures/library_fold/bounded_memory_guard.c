#define _GNU_SOURCE
#include <stddef.h>
#include <sys/mman.h>
#include <unistd.h>
#define EQ(N) int bm_equal##N(const void *,const void *);
EQ(2) EQ(3) EQ(4) EQ(5) EQ(7) EQ(8) EQ(9) EQ(15) EQ(16) EQ(17) EQ(23) EQ(31) EQ(32) EQ(33) EQ(64)
int bm_order8(const void *,const void *);
int bm_head(const void *,int);
int bm_head_reverse(const void *,int);
static unsigned char *map(size_t page) {
    void *p=mmap(0,2*page,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
    if(p==MAP_FAILED) return 0;
    if(mprotect((char *)p+page,page,PROT_NONE)) { munmap(p,2*page); return 0; }
    return p;
}
int main(void) {
    long queried=sysconf(_SC_PAGESIZE);
    if(queried<2048) return 90;
    size_t page=(size_t)queried;
    unsigned char *left=map(page),*right=map(page);
    if(!left||!right) return 91;
    const struct { unsigned n; int (*equal)(const void *,const void *); } cases[]={
#define ROW(N) {N,bm_equal##N}
        ROW(2),ROW(3),ROW(4),ROW(5),ROW(7),ROW(8),ROW(9),ROW(15),ROW(16),ROW(17),ROW(23),ROW(31),ROW(32),ROW(33),ROW(64)
    };
    for(unsigned k=0;k<sizeof(cases)/sizeof(cases[0]);++k) {
        unsigned n=cases[k].n;
        for(unsigned shift=0;shift<16;++shift) {
            unsigned char *a=left+page-n-shift,*b=right+page-n-shift;
            for(unsigned i=0;i<n;++i) a[i]=b[i]=(unsigned char)(i*17+128);
            if(!cases[k].equal(a,b)) return 1;
            for(unsigned i=0;i<n;++i) {
                b[i]^=128;
                if(cases[k].equal(a,b)) return 2;
                if(n==8) {
                    int want=(a[i]>b[i])-(a[i]<b[i]);
                    if(bm_order8(a,b)!=want||bm_order8(b,a)!=-want) return 3;
                }
                b[i]^=128;
            }
        }
    }
    unsigned char *tail=left+page-1024;
    for(unsigned i=0;i<1024;++i) tail[i]=0;
    tail[1023]=255;
    if(!bm_head(tail,0)||bm_head(tail,-1)||!bm_head_reverse(tail,-1)) return 4;
    if(munmap(left,2*page)||munmap(right,2*page)) return 92;
    return 0;
}
