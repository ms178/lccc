#define _GNU_SOURCE
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#ifndef CASE
#define CASE 0
#endif
uint64_t query(const unsigned char *, const unsigned char *, size_t, int);
static unsigned char left[64][1088], right[64][1088];
static unsigned char *a[64], *b[64];
static size_t bound[64];
static int needle[64];

static uint64_t expected(const unsigned char *x, const unsigned char *y, size_t n, int c) {
    (void)x; (void)y; (void)n; (void)c;
#if CASE == 0
    return x[0] == (unsigned char)c;
#elif CASE == 1 || CASE == 2 || CASE == 3 || CASE == 7 || CASE == 8 || CASE == 9
    unsigned limit = CASE == 1 ? 8 : CASE == 2 ? 32 : CASE == 3 ? 15 : CASE == 7 ? 64 : CASE == 9 ? 128 : 31;
    for (unsigned i=0; i<limit; ++i) {
        if (x[i] != y[i]) return CASE == 1 ? (uint64_t)(int64_t)((x[i]>y[i])-(x[i]<y[i])) : 0;
    }
    return CASE == 1 ? 0 : 1;
#elif CASE == 4
    return n < 17 ? n : 17;
#elif CASE == 5
    return n > 5 ? 6 : 0;
#elif CASE == 10
    return (unsigned char)c == 'a';
#elif CASE == 6
    static const unsigned char text[5] = {'a','b','a','c',128};
    for (unsigned i=0; i<5; ++i) if (text[i] == (unsigned char)c) return i+1;
    return 0;
#endif
}

static uint64_t now(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC_RAW, &t)) exit(4);
    return (uint64_t)t.tv_sec*1000000000 + (unsigned long)t.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc != 3) return 1;
    unsigned distribution=(unsigned)strtoul(argv[1],0,10);
    unsigned passes=(unsigned)strtoul(argv[2],0,10);
    if (distribution>3 || !passes || passes>10000000) return 2;
    uint64_t answer=0;
    for (unsigned i=0; i<64; ++i) {
        a[i]=left[i]+i%16; b[i]=right[i]+(i*3)%16;
        for (unsigned j=0; j<1024; ++j) {
            unsigned char byte=(unsigned char)(j*37+i*19);
            a[i][j]=b[i][j]=CASE==0 ? (unsigned char)(byte&127) : byte;
        }
        /* The head case needs a REAL tail match and a REAL absent byte.
         * A full 256-byte cycle would find every byte before offset 256. */
        if (CASE==0) a[i][1023]=128;
        unsigned limit = CASE == 1 ? 8 : CASE == 2 ? 32 : CASE == 3 ? 15 : CASE == 7 ? 64 : CASE == 9 ? 128 : 31;
        unsigned at=distribution==0?0:distribution==1?limit-1:distribution==2?limit:(i*7)%(limit+1);
        if (at<limit) b[i][at] ^= (unsigned char)(1u << (i%8));
        needle[i]=distribution==0?a[i][0]:distribution==1?a[i][1023]:distribution==2?0x1ff:(int)((i*37)%512)-128;
        if (CASE==0 && distribution==3)
            needle[i]=i%4==0?a[i][0]+256:i%4==1?128:i%4==2?-1:a[i][37];
        if (CASE==0) {
            unsigned first=0;
            while (first<1024 && a[i][first]!=(unsigned char)needle[i]) ++first;
            unsigned wanted=distribution==0?0:distribution==1?1023:distribution==2?1024:
                i%4==0?0:i%4==1?1023:i%4==2?1024:37;
            if (first!=wanted) return 6;
        }
        bound[i]=distribution==0?0:distribution==1?17:distribution==2?(size_t)-1:(i*11)%24;
        if (CASE==6 || CASE==10) {
            static const int needles[8]={'a','b','c',128,'z',0,-128,0x161};
            needle[i]=distribution==0?'a':distribution==1?128:distribution==2?'z':needles[i%8];
        }
        uint64_t want=expected(a[i],b[i],bound[i],needle[i]);
        uint64_t actual=query(a[i],b[i],bound[i],needle[i]);
        if (want!=actual) { fprintf(stderr,"case %d row %u: %llu != %llu\n",CASE,i,
            (unsigned long long)actual,(unsigned long long)want);return 3; }
        answer += want+i;
    }
    uint64_t checksum=0;
    uint64_t start=now();
    for (unsigned p=0; p<passes; ++p)
        for (unsigned i=0; i<64; ++i)
            checksum += query(a[i],b[i],bound[i],needle[i])+i;
    uint64_t elapsed=now()-start;
    if (checksum != answer*passes || !elapsed) return 5;
    printf("%llu %llu %llu\n",(unsigned long long)elapsed,
        (unsigned long long)passes*64,(unsigned long long)checksum);
    return 0;
}
