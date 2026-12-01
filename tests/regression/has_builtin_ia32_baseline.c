/* Baseline target (no -m flags): AVX-family builtins are unavailable and must report 0.
 *
 * Differential probe of __has_builtin for the x86 SSE/AVX/AES/CRC/mask
 * ia32 builtins. Expected answers are GCC 16.2's (LCCC matches byte for byte;
 * Clang 23 is deliberately not the oracle here: it reports a different subset).
 */
#include <stdio.h>

int main(void) {
    printf("%s %d\n", "__builtin_ia32_addpd", __has_builtin(__builtin_ia32_addpd));
    printf("%s %d\n", "__builtin_ia32_addpd256", __has_builtin(__builtin_ia32_addpd256));
    printf("%s %d\n", "__builtin_ia32_addps", __has_builtin(__builtin_ia32_addps));
    printf("%s %d\n", "__builtin_ia32_addps256", __has_builtin(__builtin_ia32_addps256));
    printf("%s %d\n", "__builtin_ia32_addsd", __has_builtin(__builtin_ia32_addsd));
    printf("%s %d\n", "__builtin_ia32_addss", __has_builtin(__builtin_ia32_addss));
    printf("%s %d\n", "__builtin_ia32_aesdec128", __has_builtin(__builtin_ia32_aesdec128));
    printf("%s %d\n", "__builtin_ia32_aesdeclast128", __has_builtin(__builtin_ia32_aesdeclast128));
    printf("%s %d\n", "__builtin_ia32_aesenc128", __has_builtin(__builtin_ia32_aesenc128));
    printf("%s %d\n", "__builtin_ia32_aesenclast128", __has_builtin(__builtin_ia32_aesenclast128));
    printf("%s %d\n", "__builtin_ia32_aesimc128", __has_builtin(__builtin_ia32_aesimc128));
    printf("%s %d\n", "__builtin_ia32_aeskeygenassist128", __has_builtin(__builtin_ia32_aeskeygenassist128));
    printf("%s %d\n", "__builtin_ia32_andnotsi256", __has_builtin(__builtin_ia32_andnotsi256));
    printf("%s %d\n", "__builtin_ia32_andnpd", __has_builtin(__builtin_ia32_andnpd));
    printf("%s %d\n", "__builtin_ia32_andnpd256", __has_builtin(__builtin_ia32_andnpd256));
    printf("%s %d\n", "__builtin_ia32_andnps", __has_builtin(__builtin_ia32_andnps));
    printf("%s %d\n", "__builtin_ia32_andnps256", __has_builtin(__builtin_ia32_andnps256));
    printf("%s %d\n", "__builtin_ia32_andpd", __has_builtin(__builtin_ia32_andpd));
    printf("%s %d\n", "__builtin_ia32_andpd256", __has_builtin(__builtin_ia32_andpd256));
    printf("%s %d\n", "__builtin_ia32_andps", __has_builtin(__builtin_ia32_andps));
    printf("%s %d\n", "__builtin_ia32_andps256", __has_builtin(__builtin_ia32_andps256));
    printf("%s %d\n", "__builtin_ia32_bzhi_di", __has_builtin(__builtin_ia32_bzhi_di));
    printf("%s %d\n", "__builtin_ia32_bzhi_si", __has_builtin(__builtin_ia32_bzhi_si));
    printf("%s %d\n", "__builtin_ia32_cmpps256", __has_builtin(__builtin_ia32_cmpps256));
    printf("%s %d\n", "__builtin_ia32_crc32di", __has_builtin(__builtin_ia32_crc32di));
    printf("%s %d\n", "__builtin_ia32_crc32hi", __has_builtin(__builtin_ia32_crc32hi));
    printf("%s %d\n", "__builtin_ia32_crc32qi", __has_builtin(__builtin_ia32_crc32qi));
    printf("%s %d\n", "__builtin_ia32_crc32si", __has_builtin(__builtin_ia32_crc32si));
    printf("%s %d\n", "__builtin_ia32_cvtpd2ps", __has_builtin(__builtin_ia32_cvtpd2ps));
    printf("%s %d\n", "__builtin_ia32_cvtsd2si64", __has_builtin(__builtin_ia32_cvtsd2si64));
    printf("%s %d\n", "__builtin_ia32_cvtss2si64", __has_builtin(__builtin_ia32_cvtss2si64));
    printf("%s %d\n", "__builtin_ia32_divsd", __has_builtin(__builtin_ia32_divsd));
    printf("%s %d\n", "__builtin_ia32_divss", __has_builtin(__builtin_ia32_divss));
    printf("%s %d\n", "__builtin_ia32_lfence", __has_builtin(__builtin_ia32_lfence));
    printf("%s %d\n", "__builtin_ia32_loaddqu", __has_builtin(__builtin_ia32_loaddqu));
    printf("%s %d\n", "__builtin_ia32_loaddqu256", __has_builtin(__builtin_ia32_loaddqu256));
    printf("%s %d\n", "__builtin_ia32_loadupd256", __has_builtin(__builtin_ia32_loadupd256));
    printf("%s %d\n", "__builtin_ia32_loadups256", __has_builtin(__builtin_ia32_loadups256));
    printf("%s %d\n", "__builtin_ia32_maskloadd", __has_builtin(__builtin_ia32_maskloadd));
    printf("%s %d\n", "__builtin_ia32_maskloadd256", __has_builtin(__builtin_ia32_maskloadd256));
    printf("%s %d\n", "__builtin_ia32_maskloadpd", __has_builtin(__builtin_ia32_maskloadpd));
    printf("%s %d\n", "__builtin_ia32_maskloadpd256", __has_builtin(__builtin_ia32_maskloadpd256));
    printf("%s %d\n", "__builtin_ia32_maskloadps", __has_builtin(__builtin_ia32_maskloadps));
    printf("%s %d\n", "__builtin_ia32_maskloadps256", __has_builtin(__builtin_ia32_maskloadps256));
    printf("%s %d\n", "__builtin_ia32_maskloadq", __has_builtin(__builtin_ia32_maskloadq));
    printf("%s %d\n", "__builtin_ia32_maskloadq256", __has_builtin(__builtin_ia32_maskloadq256));
    printf("%s %d\n", "__builtin_ia32_maskstored", __has_builtin(__builtin_ia32_maskstored));
    printf("%s %d\n", "__builtin_ia32_maskstored256", __has_builtin(__builtin_ia32_maskstored256));
    printf("%s %d\n", "__builtin_ia32_maskstorepd", __has_builtin(__builtin_ia32_maskstorepd));
    printf("%s %d\n", "__builtin_ia32_maskstorepd256", __has_builtin(__builtin_ia32_maskstorepd256));
    printf("%s %d\n", "__builtin_ia32_maskstoreps", __has_builtin(__builtin_ia32_maskstoreps));
    printf("%s %d\n", "__builtin_ia32_maskstoreps256", __has_builtin(__builtin_ia32_maskstoreps256));
    printf("%s %d\n", "__builtin_ia32_maskstoreq", __has_builtin(__builtin_ia32_maskstoreq));
    printf("%s %d\n", "__builtin_ia32_maskstoreq256", __has_builtin(__builtin_ia32_maskstoreq256));
    printf("%s %d\n", "__builtin_ia32_maxps", __has_builtin(__builtin_ia32_maxps));
    printf("%s %d\n", "__builtin_ia32_maxps256", __has_builtin(__builtin_ia32_maxps256));
    printf("%s %d\n", "__builtin_ia32_maxsd", __has_builtin(__builtin_ia32_maxsd));
    printf("%s %d\n", "__builtin_ia32_maxss", __has_builtin(__builtin_ia32_maxss));
    printf("%s %d\n", "__builtin_ia32_minps", __has_builtin(__builtin_ia32_minps));
    printf("%s %d\n", "__builtin_ia32_minps256", __has_builtin(__builtin_ia32_minps256));
    return 0;
}
