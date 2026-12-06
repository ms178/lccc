/* Regression tests for newly added AVX-512F intrinsics */
#include <avx512fintrin.h>
#include <stdio.h>
#include <string.h>

#define TEST_PASS 0
#define TEST_FAIL 1

static int failures = 0;

#define CHECK_EQ(name, expected, actual) do { \
    if ((expected) != (actual)) { \
        printf("FAIL: %s: expected %d, got %d\n", name, (int)(expected), (int)(actual)); \
        failures++; \
    } else { \
        printf("PASS: %s\n", name); \
    } \
} while(0)

#define CHECK_FEQ(name, expected, actual, tol) do { \
    if (__builtin_fabs((expected) - (actual)) > (tol)) { \
        printf("FAIL: %s: expected %f, got %f\n", name, (expected), (actual)); \
        failures++; \
    } else { \
        printf("PASS: %s\n", name); \
    } \
} while(0)

int main(void) {
    /* === Integer bitwise aliases === */
    __m512i a = _mm512_set_epi32(0xFF,0xEE,0xDD,0xCC,0xBB,0xAA,0x99,0x88,
                                  0x77,0x66,0x55,0x44,0x33,0x22,0x11,0x00);
    __m512i b = _mm512_set_epi32(0x01,0x23,0x45,0x67,0x89,0xAB,0xCD,0xEF,
                                  0xFE,0xDC,0xBA,0x98,0x76,0x54,0x32,0x10);
    
    __m512i and32 = _mm512_and_epi32(a, b);
    __m512i or32 = _mm512_or_epi32(a, b);
    __m512i xor32 = _mm512_xor_epi32(a, b);
    __m512i andnot32 = _mm512_andnot_epi32(a, b);
    __m512i and64 = _mm512_and_epi64(a, b);
    __m512i or64 = _mm512_or_epi64(a, b);
    __m512i xor64 = _mm512_xor_epi64(a, b);
    __m512i andnot64 = _mm512_andnot_epi64(a, b);
    
    /* Verify element 0 */
    int *pa = (int *)&a, *pb = (int *)&b;
    int *pand = (int *)&and32;
    int *por = (int *)&or32;
    int *pxor = (int *)&xor32;
    int *pandn = (int *)&andnot32;
    
    CHECK_EQ("and_epi32[0]", pa[0] & pb[0], pand[0]);
    CHECK_EQ("or_epi32[0]", pa[0] | pb[0], por[0]);
    CHECK_EQ("xor_epi32[0]", pa[0] ^ pb[0], pxor[0]);
    CHECK_EQ("andnot_epi32[0]", (~pa[0]) & pb[0], pandn[0]);
    
    long long *pla = (long long *)&a, *plb = (long long *)&b;
    long long *pand64 = (long long *)&and64;
    long long *por64 = (long long *)&or64;
    long long *pxor64 = (long long *)&xor64;
    long long *pandn64 = (long long *)&andnot64;
    
    CHECK_EQ("and_epi64[0]", pla[0] & plb[0], pand64[0]);
    CHECK_EQ("or_epi64[0]", pla[0] | plb[0], por64[0]);
    CHECK_EQ("xor_epi64[0]", pla[0] ^ plb[0], pxor64[0]);
    CHECK_EQ("andnot_epi64[0]", (~pla[0]) & plb[0], pandn64[0]);
    
    /* === FP arithmetic === */
    __m512 fpa = _mm512_set1_ps(3.5f);
    __m512 fpb = _mm512_set1_ps(2.0f);
    __m512 fpd = _mm512_add_ps(fpa, fpb);
    __m512 fps = _mm512_sub_ps(fpa, fpb);
    __m512 fpm = _mm512_mul_ps(fpa, fpb);
    __m512 fpv = _mm512_div_ps(fpa, fpb);
    __m512 fpmn = _mm512_min_ps(fpa, fpb);
    __m512 fpmx = _mm512_max_ps(fpa, fpb);
    __m512 fpsq = _mm512_sqrt_ps(fpb);
    __m512 fpab = _mm512_abs_ps(_mm512_set1_ps(-3.5f));
    __m512 fpfl = _mm512_floor_ps(_mm512_set1_ps(3.7f));
    __m512 fpcl = _mm512_ceil_ps(_mm512_set1_ps(3.2f));
    __m512 fprd = _mm512_round_ps(_mm512_set1_ps(3.5f), 0);
    
    CHECK_FEQ("add_ps[0]", 3.5f + 2.0f, fpd[0], 0.0001f);
    CHECK_FEQ("sub_ps[0]", 3.5f - 2.0f, fps[0], 0.0001f);
    CHECK_FEQ("mul_ps[0]", 3.5f * 2.0f, fpm[0], 0.0001f);
    CHECK_FEQ("div_ps[0]", 3.5f / 2.0f, fpv[0], 0.0001f);
    CHECK_FEQ("min_ps[0]", 2.0f, fpmn[0], 0.0001f);
    CHECK_FEQ("max_ps[0]", 3.5f, fpmx[0], 0.0001f);
    CHECK_FEQ("sqrt_ps[0]", 2.0f, fpsq[0], 0.0001f);
    CHECK_FEQ("abs_ps[0]", 3.5f, fpab[0], 0.0001f);
    CHECK_FEQ("floor_ps[0]", 3.0f, fpfl[0], 0.0001f);
    CHECK_FEQ("ceil_ps[0]", 4.0f, fpcl[0], 0.0001f);
    CHECK_FEQ("round_ps[0]", 4.0f, fprd[0], 0.0001f);
    
    __m512d fpa64 = _mm512_set1_pd(3.5);
    __m512d fpb64 = _mm512_set1_pd(2.0);
    __m512d fpd64 = _mm512_add_pd(fpa64, fpb64);
    __m512d fps64 = _mm512_sub_pd(fpa64, fpb64);
    __m512d fpm64 = _mm512_mul_pd(fpa64, fpb64);
    __m512d fpv64 = _mm512_div_pd(fpa64, fpb64);
    __m512d fpmn64 = _mm512_min_pd(fpa64, fpb64);
    __m512d fpmx64 = _mm512_max_pd(fpa64, fpb64);
    __m512d fpsq64 = _mm512_sqrt_pd(fpb64);
    __m512d fpab64 = _mm512_abs_pd(_mm512_set1_pd(-3.5));
    __m512d fpfl64 = _mm512_floor_pd(_mm512_set1_pd(3.7));
    __m512d fpcl64 = _mm512_ceil_pd(_mm512_set1_pd(3.2));
    __m512d fprd64 = _mm512_round_pd(_mm512_set1_pd(3.5), 0);
    
    CHECK_FEQ("add_pd[0]", 3.5 + 2.0, fpd64[0], 0.0001);
    CHECK_FEQ("sub_pd[0]", 3.5 - 2.0, fps64[0], 0.0001);
    CHECK_FEQ("mul_pd[0]", 3.5 * 2.0, fpm64[0], 0.0001);
    CHECK_FEQ("div_pd[0]", 3.5 / 2.0, fpv64[0], 0.0001);
    CHECK_FEQ("min_pd[0]", 2.0, fpmn64[0], 0.0001);
    CHECK_FEQ("max_pd[0]", 3.5, fpmx64[0], 0.0001);
    CHECK_FEQ("sqrt_pd[0]", 2.0, fpsq64[0], 0.0001);
    CHECK_FEQ("abs_pd[0]", 3.5, fpab64[0], 0.0001);
    CHECK_FEQ("floor_pd[0]", 3.0, fpfl64[0], 0.0001);
    CHECK_FEQ("ceil_pd[0]", 4.0, fpcl64[0], 0.0001);
    CHECK_FEQ("round_pd[0]", 4.0, fprd64[0], 0.0001);
    
    /* === FP compare masks === */
    __mmask8 cm_pd = _mm512_cmpeq_pd_mask(fpa64, fpb64);
    __mmask16 cm_ps = _mm512_cmpeq_ps_mask(fpa, fpb);
    __mmask8 cm_gt_pd = _mm512_cmpgt_pd_mask(fpa64, fpb64);
    __mmask16 cm_gt_ps = _mm512_cmpgt_ps_mask(fpa, fpb);
    __mmask8 cm_lt_pd = _mm512_cmplt_pd_mask(fpa64, fpb64);
    __mmask16 cm_lt_ps = _mm512_cmplt_ps_mask(fpa, fpb);
    
    CHECK_EQ("cmpeq_pd_mask", 0, cm_pd);  /* 3.5 != 2.0 */
    CHECK_EQ("cmpeq_ps_mask", 0, cm_ps);
    CHECK_EQ("cmpgt_pd_mask", 0xFF, cm_gt_pd);  /* 3.5 > 2.0, all 8 lanes */
    CHECK_EQ("cmpgt_ps_mask", 0xFFFF, cm_gt_ps); /* all 16 lanes */
    CHECK_EQ("cmplt_pd_mask", 0, cm_lt_pd);
    CHECK_EQ("cmplt_ps_mask", 0, cm_lt_ps);
    
    /* === Casts === */
    __m512i ci = _mm512_castpd_si512(fpa64);
    __m512d cpd = _mm512_castsi512_pd(a);
    __m512 cps = _mm512_castsi512_ps(a);
    __m512i cpsi = _mm512_castps_si512(fpa);
    
    /* Verify cast preserves bits */
    long long *pci = (long long *)&ci;
    double *pcpd = (double *)&cpd;
    CHECK_EQ("castpd_si512[0]", *(long long *)&fpa64[0], pci[0]);
    CHECK_EQ("castsi512_pd[0]", *(double *)&pla[0], pcpd[0]);
    
    /* === Load/Store === */
    float fbuf[16] = {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16};
    double dbuf[8] = {1,2,3,4,5,6,7,8};
    
    __m512 ldf = _mm512_loadu_ps(fbuf);
    __m512d ldd = _mm512_loadu_pd(dbuf);
    
    CHECK_FEQ("loadu_ps[0]", 1.0f, ldf[0], 0.0001f);
    CHECK_FEQ("loadu_ps[15]", 16.0f, ldf[15], 0.0001f);
    CHECK_FEQ("loadu_pd[0]", 1.0, ldd[0], 0.0001);
    CHECK_FEQ("loadu_pd[7]", 8.0, ldd[7], 0.0001);
    
    float fbuf2[16] = {0};
    double dbuf2[8] = {0};
    _mm512_storeu_ps(fbuf2, fpa);
    _mm512_storeu_pd(dbuf2, fpa64);
    
    for (int i = 0; i < 16; i++)
        CHECK_FEQ("storeu_ps[i]", 3.5f, fbuf2[i], 0.0001f);
    for (int i = 0; i < 8; i++)
        CHECK_FEQ("storeu_pd[i]", 3.5, dbuf2[i], 0.0001);
    
    /* === Extract/Insert === */
    int e32 = _mm512_extract_epi32(a, 7);
    long long e64 = _mm512_extract_epi64(a, 3);
    int e8 = _mm512_extract_epi8(a, 40);
    
    CHECK_EQ("extract_epi32[7]", 0x00, e32);
    CHECK_EQ("extract_epi64[3]", 0x1100223344556677LL & 0xFFFFFFFFFFFFFFFFLL, (int)e64);
    
    __m512i ins32 = _mm512_insert_epi32(a, 0xDEADBEEF, 0);
    __m512i ins64 = _mm512_insert_epi64(a, 0xDEADBEEFCAFEBABEULL, 0);
    
    int *pins32 = (int *)&ins32;
    long long *pins64 = (long long *)&ins64;
    CHECK_EQ("insert_epi32[0]", 0xDEADBEEF, pins32[0]);
    CHECK_EQ("insert_epi64[0]", 0xDEADBEEFCAFEBABEULL, pins64[0]);
    
    /* === Broadcast === */
    __m512i bri32x4 = _mm512_broadcast_i32x4(_mm_set_epi32(4,3,2,1));
    __m512i bri64x4 = _mm512_broadcast_i64x4(_mm_set_epi64x(2,1));
    __m512 brf32x4 = _mm512_broadcastf32x4(_mm_set_ps(1,2,3,4));
    __m512d brf64x2 = _mm512_broadcastf64x2(_mm_set_pd(1.0,2.0));
    __m512i brmb = _mm512_broadcastmb_epi64(0xAA);
    __m512i brmw = _mm512_broadcastmw_epi32(0x5555);
    __m512i brq = _mm512_broadcastq_epi64(_mm_set_epi64x(42, 0));
    
    int *pbri32 = (int *)&bri32x4;
    CHECK_EQ("broadcast_i32x4[0]", 1, pbri32[0]);
    CHECK_EQ("broadcast_i32x4[1]", 2, pbri32[1]);
    CHECK_EQ("broadcast_i32x4[2]", 3, pbri32[2]);
    CHECK_EQ("broadcast_i32x4[3]", 4, pbri32[3]);
    
    long long *pbri64 = (long long *)&bri64x4;
    CHECK_EQ("broadcast_i64x4[0]", 1, pbri64[0]);
    CHECK_EQ("broadcast_i64x4[1]", 2, pbri64[1]);
    
    float *pbrf32 = (float *)&brf32x4;
    CHECK_EQ("broadcastf32x4[0]", 1.0f, pbrf32[0]);
    CHECK_EQ("broadcastf32x4[1]", 2.0f, pbrf32[1]);
    CHECK_EQ("broadcastf32x4[2]", 3.0f, pbrf32[2]);
    CHECK_EQ("broadcastf32x4[3]", 4.0f, pbrf32[3]);
    
    double *pbrf64 = (double *)&brf64x2;
    CHECK_EQ("broadcastf64x2[0]", 1.0, pbrf64[0]);
    CHECK_EQ("broadcastf64x2[1]", 2.0, pbrf64[1]);
    
    /* maskb: bit i of k -> lane i all 1s or all 0s */
    unsigned long long *pbrmb = (unsigned long long *)&brmb;
    CHECK_EQ("broadcastmb_epi64[0]", 0xFFFFFFFFFFFFFFFFULL, pbrmb[0]);
    CHECK_EQ("broadcastmb_epi64[1]", 0ULL, pbrmb[1]);
    
    /* maskw: 16-bit mask broadcast to 32-bit lanes */
    unsigned int *pbrmw = (unsigned int *)&brmw;
    /* bit 0 set -> lane 0 all 1s, bit 1 clear -> lane 1 all 0s, etc */
    CHECK_EQ("broadcastmw_epi32[0]", 0xFFFFFFFFU, pbrmw[0]);
    CHECK_EQ("broadcastmw_epi32[1]", 0U, pbrmw[1]);
    
    /* broadcastq_epi64: low 64 bits to all lanes */
    long long *pbrq = (long long *)&brq;
    CHECK_EQ("broadcastq_epi64[0]", 42LL, pbrq[0]);
    CHECK_EQ("broadcastq_epi64[7]", 42LL, pbrq[7]);
    
    /* === Shift/Align === */
    __m512i al32 = _mm512_alignr_epi32(b, a, 4);
    __m512i al64 = _mm512_alignr_epi64(b, a, 2);
    __m512i bsll = _mm512_bslli_epi128(b, 1);
    __m512i bsrl = _mm512_bsrli_epi128(b, 1);
    __m512i lz32 = _mm512_lzcnt_epi32(a);
    __m512i lz64 = _mm512_lzcnt_epi64(a);
    
    int *pal32 = (int *)&al32;
    CHECK_EQ("alignr_epi32[0]", pb[12], pal32[0]);  /* b shifted right by 4, element 0 comes from b[4] */
    
    long long *pal64 = (long long *)&al64;
    CHECK_EQ("alignr_epi64[0]", plb[2], pal64[0]);
    
    /* LZCNT: a[0] = 0xFF00EE00... leading zeros = 0 (MSB set) */
    int *plz32 = (int *)&lz32;
    CHECK_EQ("lzcnt_epi32[0]", 0, plz32[0]);  /* 0xFF... has MSB set */
    
    long long *plz64 = (long long *)&lz64;
    CHECK_EQ("lzcnt_epi64[0]", 0, plz64[0]);
    
    /* === Mask2Int === */
    int mi = _mm512_mask2int((__mmask16)0xAAAA);
    CHECK_EQ("mask2int", 0xAAAA, mi);
    
    /* === Multiply === */
    __m512i mu32 = _mm512_mul_epi32(a, b);
    __m512i mu64 = _mm512_mullo_epi64(a, b);
    __m512i muhrs = _mm512_mulhrs_epi16(a, b);
    
    int *pmu32 = (int *)&mu32;
    CHECK_EQ("mul_epi32[0]", pa[0] * pb[0], pmu32[0]);
    CHECK_EQ("mul_epi32[2]", 0, pmu32[2]);  /* odd lanes zeroed */
    
    long long *pmu64 = (long long *)&mu64;
    CHECK_EQ("mullo_epi64[0]", pla[0] * plb[0], pmu64[0]);
    
    /* === Move dup === */
    __m512d md = _mm512_movedup_pd(_mm_set_pd(1.0, 2.0));
    __m512 mh = _mm512_movehdup_ps(_mm_set_ps(1,2,3,4));
    __m512 ml = _mm512_moveldup_ps(_mm_set_ps(1,2,3,4));
    
    double *pmd = (double *)&md;
    CHECK_EQ("movedup_pd[0]", 1.0, pmd[0]);
    CHECK_EQ("movedup_pd[1]", 1.0, pmd[1]);
    CHECK_EQ("movedup_pd[2]", 2.0, pmd[2]);
    CHECK_EQ("movedup_pd[3]", 2.0, pmd[3]);
    
    float *pmh = (float *)&mh;
    CHECK_EQ("movehdup_ps[0]", 3.0f, pmh[0]);
    CHECK_EQ("movehdup_ps[1]", 4.0f, pmh[1]);
    
    float *pml = (float *)&ml;
    CHECK_EQ("moveldup_ps[0]", 1.0f, pml[0]);
    CHECK_EQ("moveldup_ps[1]", 2.0f, pml[1]);
    
    /* === Permute/Shuffle FP === */
    __m512d perp = _mm512_permute_pd(_mm512_set1_pd(1.0), 0x5);
    __m512 perp2 = _mm512_permute_ps(_mm512_set1_ps(1.0), 0x1B);
    
    __m512d shp = _mm512_shuffle_f64x2(fpa64, fpb64, 0x5);
    __m512 shp2 = _mm512_shuffle_f32x4(fpa, fpb, 0x1B);
    
    /* === Extract/Insert FP === */
    __m256 exf = _mm512_extractf32x4_ps(fpa, 1);
    __m256d exd = _mm512_extractf64x2_pd(fpa64, 1);
    __m512 inf = _mm512_insertf32x4(fpa, _mm_set_ps(9,10,11,12), 1);
    __m512d ind = _mm512_insertf64x2(fpa64, _mm_set_pd(9.0,10.0), 1);
    
    /* === Load/Store int === */
    unsigned char ibuf[64] = {0};
    for (int i = 0; i < 64; i++) ibuf[i] = (unsigned char)i;
    
    __m512i li8 = _mm512_loadu_epi8(ibuf);
    __m512i li16 = _mm512_loadu_epi16((unsigned short *)ibuf);
    __m512i li32 = _mm512_loadu_epi32((unsigned int *)ibuf);
    __m512i li64 = _mm512_loadu_epi64((unsigned long long *)ibuf);
    
    unsigned char *pli8 = (unsigned char *)&li8;
    CHECK_EQ("loadu_epi8[0]", 0, pli8[0]);
    CHECK_EQ("loadu_epi8[63]", 63, pli8[63]);
    
    _mm512_storeu_epi8(ibuf, a);
    _mm512_storeu_epi16((unsigned short *)ibuf, a);
    _mm512_storeu_epi32((unsigned int *)ibuf, a);
    _mm512_storeu_epi64((unsigned long long *)ibuf, a);
    
    /* === Test masks === */
    int tm8 = _mm512_test_epi8_mask(a, b);
    int tm32 = _mm512_test_epi32_mask(a, b);
    int tm64 = _mm512_test_epi64_mask(a, b);
    
    /* === Unpack FP === */
    __m512d unpkhi = _mm512_unpackhi_pd(fpa64, fpb64);
    __m512d unpklo = _mm512_unpacklo_pd(fpa64, fpb64);
    __m512 unpkhi_ps = _mm512_unpackhi_ps(fpa, fpb);
    __m512 unpklo_ps = _mm512_unpacklo_ps(fpa, fpb);
    
    double *pupkhi = (double *)&unpkhi;
    CHECK_EQ("unpackhi_pd[0]", fpa64[4], pupkhi[0]);
    CHECK_EQ("unpackhi_pd[1]", fpb64[4], pupkhi[1]);
    
    double *pupklo = (double *)&unpklo;
    CHECK_EQ("unpacklo_pd[0]", fpa64[0], pupklo[0]);
    CHECK_EQ("unpacklo_pd[1]", fpb64[0], pupklo[1]);
    
    /* === Mask variants === */
    __mmask16 kmask = 0xAAAA;
    __m512i __cz = _mm512_setzero_si512();
    __m512i ma = _mm512_mask_add_epi32(a, kmask, b, __cz);
    __m512i mz = _mm512_maskz_add_epi32(kmask, b, __cz);
    
    int *pma = (int *)&ma;
    int *pmz = (int *)&mz;
    /* Lane 0: mask bit 0 = 0, keep a[0] for mask, 0 for maskz */
    CHECK_EQ("mask_add_epi32[0]", pa[0], pma[0]);
    CHECK_EQ("maskz_add_epi32[0]", 0, pmz[0]);
    
    /* Lane 1: mask bit 1 = 1, compute a[1]+0 = a[1] */
    CHECK_EQ("mask_add_epi32[1]", pa[1], pma[1]);
    CHECK_EQ("maskz_add_epi32[1]", pa[1], pmz[1]);
    
    /* === CVT conversions === */
    __m512d cvt64_pd = _mm512_cvtepi64_pd(a);
    __m512 cvt64_ps = _mm512_cvtepi64_ps(a);
    __m512d cvtu32_pd = _mm512_cvtepu32_pd(a);
    __m512 cvtu32_ps = _mm512_cvtepu32_ps(a);
    __m512d cvtu64_pd = _mm512_cvtepu64_pd(a);
    __m512 cvtu64_ps = _mm512_cvtepu64_ps(a);
    
    __m512i cvt_pd_i64 = _mm512_cvtpd_epi64(fpa64);
    __m512i cvt_pd_u32 = _mm512_cvtpd_epu32(fpa64);
    __m512i cvt_pd_u64 = _mm512_cvtpd_epu64(fpa64);
    __m512i cvt_ps_i64 = _mm512_cvtps_epi64(fpa);
    __m512i cvt_ps_u32 = _mm512_cvtps_epu32(fpa);
    __m512i cvt_ps_u64 = _mm512_cvtps_epu64(fpa);
    
    __m512i cvttp_pd_i64 = _mm512_cvttpd_epi64(fpa64);
    __m512i cvttp_pd_u32 = _mm512_cvttpd_epu32(fpa64);
    __m512i cvttp_pd_u64 = _mm512_cvttpd_epu64(fpa64);
    __m512i cvttp_ps_i64 = _mm512_cvttps_epi64(fpa);
    __m512i cvttp_ps_u32 = _mm512_cvttps_epu32(fpa);
    __m512i cvttp_ps_u64 = _mm512_cvttps_epu64(fpa);
    
    /* === DBSAD === */
    unsigned dbsad = _mm512_dbsad_epu8(a, b, 100);
    CHECK_EQ("dbsad_epu8 base", 100 + 0, dbsad);  /* base + sum of abs diffs */
    
    /* === CVTSD/CVTSS === */
    double cvtsd = _mm512_cvtsd_f64(fpa64);
    float cvtss = _mm512_cvtss_f32(fpa);
    CHECK_FEQ("cvtsd_f64", 3.5, cvtsd, 0.0001);
    CHECK_FEQ("cvtss_f32", 3.5f, cvtss, 0.0001f);
    
    /* === Narrowing conversions === */
    __m512i cvt16_8 = _mm512_cvtepi16_epi8(a);
    __m512i cvt32_16 = _mm512_cvtepi32_epi16(a);
    __m512i cvts16_8 = _mm512_cvtsepi16_epi8(a);
    __m512i cvts32_16 = _mm512_cvtsepi32_epi16(a);
    __m512i cvtu16_8 = _mm512_cvtusepi16_epi8(a);
    __m512i cvtu32_16 = _mm512_cvtusepi32_epi16(a);
    
    /* === Variable shifts === */
    __m128i cnt = _mm_set_epi32(3,2,1,0);
    __m512i sll32 = _mm512_sll_epi32(a, cnt);
    __m512i sra32 = _mm512_sra_epi32(a, cnt);
    __m512i srl32 = _mm512_srl_epi32(a, cnt);
    
    /* Undefined */
    __m512 undef_ps = _mm512_undefined_ps();
    __m512d undef_pd = _mm512_undefined_pd();
    __m512i undef_si = _mm512_undefined_si512();
    
    /* Just check they don't crash - values are undefined */
    (void)undef_ps; (void)undef_pd; (void)undef_si;
    
    printf("\n=== Results: %d failures ===\n", failures);
    return failures ? 1 : 0;
}
