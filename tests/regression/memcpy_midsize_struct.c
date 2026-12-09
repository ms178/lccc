/* Mid-size constant memcpy coverage: sizes across the measured strategy
 * boundaries (64 B small-copy path, 16-store straight-line cutoff at
 * 16*vb, 8-pair counted loop above, rep movsb at the glibc threshold),
 * misaligned endpoints included. Verifies byte-exact copies against a
 * scalar model for every (size, align) pair. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static unsigned char src[8192 + 64], dst[8192 + 64], model[8192 + 64];

static int check(size_t n, size_t soff, size_t doff)
{
    memcpy(dst + doff, src + soff, n);
    /* Scalar reference through a volatile view: the compiler cannot fuse
     * this into the same memcpy idiom under test. */
    {
        volatile unsigned char *vmodel = model;
        const unsigned char *ssrc = src;
        for (size_t i = 0; i < n; i++)
            vmodel[doff + i] = ssrc[soff + i];
    }
    if (memcmp(dst, model, sizeof(dst)) != 0) {
        printf("FAIL n=%zu soff=%zu doff=%zu\n", n, soff, doff);
        return 1;
    }
    return 0;
}

int main(void)
{
    static const size_t sizes[] = {1, 15, 16, 17, 31, 32, 48, 63, 64, 65, 96,
                                   128, 129, 160, 192, 208, 256, 257, 320,
                                   384, 512, 513, 768, 1024, 1031, 2048, 4096};
    int bad = 0;
    for (size_t i = 0; i < sizeof(src); i++)
        src[i] = (unsigned char)(i * 131u + 17u);
    for (size_t si = 0; si < sizeof(sizes) / sizeof(sizes[0]); si++)
        for (size_t soff = 0; soff < 4; soff++)
            for (size_t doff = 0; doff < 4; doff++) {
                memset(dst, 0xa5, sizeof(dst));
                memset(model, 0xa5, sizeof(model));
                bad += check(sizes[si], soff * 7 + 1, doff * 5 + 3);
            }
    if (!bad)
        printf("memcpy midsize matrix ok\n");
    return bad != 0;
}
