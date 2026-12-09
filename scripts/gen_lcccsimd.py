#!/usr/bin/env python3
"""Generate include/lcccsimd.h — the generic SIMD intrinsic layer.

Every entry is (gcc_name, mnemonic, kind, ...). The generator emits:
  1. `__lccc_simd*` builtin prototypes (exact arity per kind)
  2. `_mm*` wrappers calling the builtins (native 128-bit FP results;
     legacy pointer-result adapters are kept separate for other families)

Builtin arg convention: the FIRST argument is the instruction immediate
(0 for non-immediate ops); lowering drops it and re-appends it as the LAST
IR operand.

Regenerate: python3 scripts/gen_lcccsimd.py
"""
import subprocess
import sys
import re
from pathlib import Path

REPO = Path(__file__).parent.parent
HEADER = REPO / "include" / "lcccsimd.h"
OUT = HEADER

# Tables recorded from the header.  Each has a gate of its own in another
# lane, so a regenerated header that leaves one of them as it was passes
# `--check` here and fails there: the 288 named mask compares did exactly
# that to the first two, on one push.  `--check` therefore answers for the
# header and for what is recorded from it.  The two checks it runs need no
# compiler; the third table needs lccc and GCC 16.2 and is only named.
#
# (table, its check or None, the command that records it again)
DEPENDENTS = (
    ("engineering/isa/sse-avx-public-api.json",
     ("scripts/audit_sse_avx_public_api.py", "--check"),
     "python3 scripts/audit_sse_avx_public_api.py --write"),
    ("tests/simd/isa_permissions_gcc16.json",
     ("tests/simd/check_isa_permissions.py",),
     'python3 tests/simd/gen_isa_permissions.py --headers "$(gcc-16 -print-file-name=include)"'),
    ("tests/x86-intrinsics/expected.txt",
     None,
     "python3 scripts/x86_intrinsic_census.py --update --lccc target/fastbuild/lccc --gcc gcc-16"),
)


def failing_dependents():
    """The recorded tables whose check fails, each with the check's last lines."""
    failing = []
    for table, check, record in DEPENDENTS:
        if check is None:
            continue
        run = subprocess.run(
            [sys.executable, str(REPO / check[0]), *check[1:]],
            cwd=REPO, capture_output=True, text=True, check=False,
        )
        if run.returncode != 0:
            tail = (run.stdout + run.stderr).strip().splitlines()[-6:]
            failing.append((table, record, tail))
    return failing


# `--check` regenerates into memory and fails when the committed header differs
# from what this script produces.  The header is machine output -- a hand edit
# silently disappears the next time anyone regenerates, and a stale header
# means the builtins the compiler dispatches on and the prototypes the headers
# call have drifted apart.  `--out` supports the same comparison for other
# targets; it does not change the default path.
_CHECK_ONLY = "--check" in sys.argv
if "--out" in sys.argv:
    OUT = Path(sys.argv[sys.argv.index("--out") + 1])

# (name, mnemonic)
BIN3_512 = [
    ("dpbusd_epi32", "vpdpbusd512"), ("dpbusds_epi32", "vpdpbusds512"),
]

BIN512 = [
    ("add_epi32", "vpaddd512"), ("add_epi64", "vpaddq512"),
    ("sub_epi32", "vpsubd512"), ("sub_epi64", "vpsubq512"),
    ("add_epi8", "vpaddb512"), ("add_epi16", "vpaddw512"),
    ("sub_epi8", "vpsubb512"), ("sub_epi16", "vpsubw512"),
    ("sad_epu8", "vpsadbw512"),
    ("maddubs_epi16", "vpmaddubsw512"), ("madd_epi16", "vpmaddwd512"),
    ("mullo_epi16", "vpmullw512"), ("mulhi_epi16", "vpmulhw512"),
    ("mulhi_epu16", "vpmulhuw512"), ("mullo_epi32", "vpmulld512"),
    ("mul_epu32", "vpmuludq512"),
    ("max_epi8", "vpmaxsb512"), ("min_epi8", "vpminsb512"),
    ("max_epu8", "vpmaxub512"), ("min_epu8", "vpminub512"),
    ("max_epi16", "vpmaxsw512"), ("min_epi16", "vpminsw512"),
    ("max_epu16", "vpmaxuw512"), ("min_epu16", "vpminuw512"),
    ("max_epi32", "vpmaxsd512"), ("min_epi32", "vpminsd512"),
    ("max_epu32", "vpmaxud512"), ("min_epu32", "vpminud512"),
    ("max_epi64", "vpmaxsq512"), ("min_epi64", "vpminsq512"),
    ("max_epu64", "vpmaxuq512"), ("min_epu64", "vpminuq512"),
    ("cmpeq_epi8", "vpcmpeqb512"), ("cmpeq_epi16", "vpcmpeqw512"),
    ("cmpeq_epi32", "vpcmpeqd512"), ("cmpeq_epi64", "vpcmpeqq512"),
    ("cmpgt_epi8", "vpcmpgtb512"), ("cmpgt_epi16", "vpcmpgtw512"),
    ("cmpgt_epi32", "vpcmpgtd512"), ("cmpgt_epi64", "vpcmpgtq512"),
    ("xor_si512", "vpxorq512"), ("or_si512", "vporq512"),
    ("and_si512", "vpandq512"), ("andnot_si512", "vpandnq512"),
    ("shuffle_epi8", "vpshufb512"),
    ("unpacklo_epi8", "vpunpcklbw512"), ("unpackhi_epi8", "vpunpckhbw512"),
    ("unpacklo_epi16", "vpunpcklwd512"), ("unpackhi_epi16", "vpunpckhwd512"),
    ("unpacklo_epi32", "vpunpckldq512"), ("unpackhi_epi32", "vpunpckhdq512"),
    ("unpacklo_epi64", "vpunpcklqdq512"), ("unpackhi_epi64", "vpunpckhqdq512"),
    ("packs_epi16", "vpacksswb512"), ("packus_epi16", "vpackuswb512"),
    ("packs_epi32", "vpackssdw512"), ("packus_epi32", "vpackusdw512"),
    ("avg_epu8", "vpavgb512"), ("avg_epu16", "vpavgw512"),
    ("adds_epi8", "vpaddsb512"), ("adds_epi16", "vpaddsw512"),
    ("adds_epu8", "vpaddusb512"), ("adds_epu16", "vpaddusw512"),
    ("subs_epi8", "vpsubsb512"), ("subs_epi16", "vpsubsw512"),
    ("subs_epu8", "vpsubusb512"), ("subs_epu16", "vpsubusw512"),
    ("permutexvar_epi32", "vpermd512"),
    ("permutexvar_epi64", "vpermq_var512"),
]
UNI512 = [
    ("abs_epi8", "vpabsb512"), ("abs_epi16", "vpabsw512"),
    ("abs_epi32", "vpabsd512"), ("abs_epi64", "vpabsq512"),
    ("popcnt_epi8", "vpopcntb512"), ("popcnt_epi16", "vpopcntw512"),
    ("popcnt_epi32", "vpopcntd512"), ("popcnt_epi64", "vpopcntq512"),
    ("cvtepi8_epi16", "vpmovsxbw512"), ("cvtepi8_epi32", "vpmovsxbd512"),
    ("cvtepi8_epi64", "vpmovsxbq512"), ("cvtepi16_epi32", "vpmovsxwd512"),
    ("cvtepi16_epi64", "vpmovsxwq512"), ("cvtepi32_epi64", "vpmovsxdq512"),
    ("cvtepu8_epi16", "vpmovzxbw512"), ("cvtepu8_epi32", "vpmovzxbd512"),
    ("cvtepu8_epi64", "vpmovzxbq512"), ("cvtepu16_epi32", "vpmovzxwd512"),
    ("cvtepu16_epi64", "vpmovzxwq512"), ("cvtepu32_epi64", "vpmovzxdq512"),
]
BIN_IMM512 = [
    ("slli_epi16", "vpsllw512"), ("srli_epi16", "vpsrlw512"),
    ("srai_epi16", "vpsraw512"),
    ("slli_epi32", "vpslld512"), ("srli_epi32", "vpsrld512"),
    ("srai_epi32", "vpsrad512"),
    ("slli_epi64", "vpsllq512"), ("srli_epi64", "vpsrlq512"),
    ("srai_epi64", "vpsraq512"),
]
UNI_IMM512 = [
    ("shuffle_epi32", "vpshufd512"),
    ("shufflelo_epi16", "vpshuflw512"), ("shufflehi_epi16", "vpshufhw512"),
]
TRI_IMM512 = [
    ("ternarylogic_epi32", "vpternlogd512"),
    ("ternarylogic_epi64", "vpternlogq512"),
    ("alignr_epi8", "vpalignr512"),
    # `_mm512_alignr_epi32/64` (AVX-512F `valignd/valignq`, imm8 counts low
    # 4/3 bits like GCC) used to be emulated in avx512fintrin.h; they are
    # ordinary leading-immediate three-source ops now.
    ("alignr_epi32", "valignd512"),
    ("alignr_epi64", "valignq512"),
    ("clmulepi64_epi128", "vpclmulqdq512"),
]
EXTRACT512 = [
    ("extracti32x4_epi32", "vextracti32x4_512", "__m128i", "M128I"),
    ("extracti64x2_epi64", "vextracti64x2_512", "__m128i", "M128I"),
    ("extracti32x8_epi32", "vextracti32x8_512", "__m256i", "M256I"),
    ("extracti64x4_epi64", "vextracti64x4_512", "__m256i", "M256I"),
]
INSERT512 = [
    ("inserti32x4", "vinserti32x4_512", "__m128i"),
    ("inserti64x2", "vinserti64x2_512", "__m128i"),
    ("inserti32x8", "vinserti32x8_512", "__m256i"),
    ("inserti64x4", "vinserti64x4_512", "__m256i"),
]
CMP_MASK = [
    # (name, mnemonic, mask type, has_imm)
    ("cmpeq_epu8_mask", "vpcmpub512", "__mmask64", False),
    ("cmp_epu8_mask", "vpcmpub512", "__mmask64", True),
    ("cmpeq_epi8_mask", "vpcmpb512", "__mmask64", False),
    ("cmp_epi8_mask", "vpcmpb512", "__mmask64", True),
    ("cmpeq_epu16_mask", "vpcmpuw512", "__mmask32", False),
    ("cmp_epu16_mask", "vpcmpuw512", "__mmask32", True),
    ("cmpeq_epi16_mask", "vpcmpw512", "__mmask32", False),
    ("cmp_epi16_mask", "vpcmpw512", "__mmask32", True),
    ("cmpeq_epu32_mask", "vpcmpud512", "__mmask16", False),
    ("cmp_epu32_mask", "vpcmpud512", "__mmask16", True),
    ("cmpeq_epi32_mask", "vpcmpd512", "__mmask16", False),
    ("cmp_epi32_mask", "vpcmpd512", "__mmask16", True),
    ("cmpeq_epu64_mask", "vpcmpuq512", "__mmask8", False),
    ("cmp_epu64_mask", "vpcmpuq512", "__mmask8", True),
    ("cmpeq_epi64_mask", "vpcmpq512", "__mmask8", False),
    ("cmp_epi64_mask", "vpcmpq512", "__mmask8", True),
    # 256-bit VL forms. GCC 16.2 and Clang 23.1.5 return exactly these mask
    # widths (measured with `sizeof` on both compilers): byte 4, word 2,
    # dword/qword 1.  The signed/unsigned EQ spellings share ONE mnemonic;
    # the predicate arrives through the leading `long` immediate, so both
    # `cmpeq_*` (no imm) and `cmp_*` (imm) rows are generated from it.
    ("cmpeq_epu8_mask", "vpcmpub256", "__mmask32", False),
    ("cmp_epu8_mask", "vpcmpub256", "__mmask32", True),
    ("cmpeq_epi8_mask", "vpcmpb256", "__mmask32", False),
    ("cmp_epi8_mask", "vpcmpb256", "__mmask32", True),
    ("cmpeq_epu16_mask", "vpcmpuw256", "__mmask16", False),
    ("cmp_epu16_mask", "vpcmpuw256", "__mmask16", True),
    ("cmpeq_epi16_mask", "vpcmpw256", "__mmask16", False),
    ("cmp_epi16_mask", "vpcmpw256", "__mmask16", True),
    ("cmpeq_epu32_mask", "vpcmpud256", "__mmask8", False),
    ("cmp_epu32_mask", "vpcmpud256", "__mmask8", True),
    ("cmpeq_epi32_mask", "vpcmpd256", "__mmask8", False),
    ("cmp_epi32_mask", "vpcmpd256", "__mmask8", True),
    ("cmpeq_epu64_mask", "vpcmpuq256", "__mmask8", False),
    ("cmp_epu64_mask", "vpcmpuq256", "__mmask8", True),
    ("cmpeq_epi64_mask", "vpcmpq256", "__mmask8", False),
    ("cmp_epi64_mask", "vpcmpq256", "__mmask8", True),
    # 128-bit VL forms. Same mnemonics with the 128 suffix; GCC/Clang return
    # `__mmask16` for byte lanes and `__mmask8` for word/dword/qword lanes.
    ("cmpeq_epu8_mask", "vpcmpub128", "__mmask16", False),
    ("cmp_epu8_mask", "vpcmpub128", "__mmask16", True),
    ("cmpeq_epi8_mask", "vpcmpb128", "__mmask16", False),
    ("cmp_epi8_mask", "vpcmpb128", "__mmask16", True),
    ("cmpeq_epu16_mask", "vpcmpuw128", "__mmask8", False),
    ("cmp_epu16_mask", "vpcmpuw128", "__mmask8", True),
    ("cmpeq_epi16_mask", "vpcmpw128", "__mmask8", False),
    ("cmp_epi16_mask", "vpcmpw128", "__mmask8", True),
    ("cmpeq_epu32_mask", "vpcmpud128", "__mmask8", False),
    ("cmp_epu32_mask", "vpcmpud128", "__mmask8", True),
    ("cmpeq_epi32_mask", "vpcmpd128", "__mmask8", False),
    ("cmp_epi32_mask", "vpcmpd128", "__mmask8", True),
    ("cmpeq_epu64_mask", "vpcmpuq128", "__mmask8", False),
    ("cmp_epu64_mask", "vpcmpuq128", "__mmask8", True),
    ("cmpeq_epi64_mask", "vpcmpq128", "__mmask8", False),
    ("cmp_epi64_mask", "vpcmpq128", "__mmask8", True),
]
# `_MM_CMPINT_*` of the predicates GCC names.  3 (false) and 7 (true) have
# no name of their own; `_mm*_cmp_ep*_mask` takes them as a number.
CMP_PREDICATES = [
    ("cmpeq", 0), ("cmplt", 1), ("cmple", 2), ("cmpneq", 4), ("cmpge", 5), ("cmpgt", 6),
]
MZ_LOAD = [
    ("maskz_loadu_epi8", "vmovdqu8_maskz_load512", "__m512i", "__mmask64", "M512I"),
    ("maskz_loadu_epi8", "vmovdqu8_maskz_load256", "__m256i", "__mmask32", "M256I"),
    ("maskz_loadu_epi8", "vmovdqu8_maskz_load128", "__m128i", "__mmask16", "M128I"),
]
M_LOAD = [
    ("mask_loadu_epi8", "vmovdqu8_mask_load512", "__m512i", "__mmask64", "M512I"),
    ("mask_loadu_epi8", "vmovdqu8_mask_load256", "__m256i", "__mmask32", "M256I"),
    ("mask_loadu_epi8", "vmovdqu8_mask_load128", "__m128i", "__mmask16", "M128I"),
]
M_STORE = [
    ("mask_storeu_epi8", "vmovdqu8_mask_store512", "__m512i", "__mmask64", "M512I"),
    ("mask_storeu_epi8", "vmovdqu8_mask_store256", "__m256i", "__mmask32", "M256I"),
    ("mask_storeu_epi8", "vmovdqu8_mask_store128", "__m128i", "__mmask16", "M128I"),
]
MZ_BIN = [
    ("maskz_maddubs_epi16", "vpmaddubsw_maskz512", "__m512i", "__mmask32", "M512I"),
]
# AVX-512VL/BW masked byte shuffles. The lowering and x86 emitter for these
# two mnemonics existed in the merged tree, but NO header prototype exposed
# them to C and their declared arity was one/two operands short of what the
# emitter reads. Stage 5 wires both ends: m3 = [mask,a,b], m4 =
# [mask,src,a,b]; the macro reorders GCC's (src,k,a,b) spelling to that IR.
MZ_SHUFB128 = [
    ("maskz_shuffle_epi8", "vpshufb_maskz128", "__m128i", "__mmask16", "M128I"),
]
M_SHUFB128 = [
    ("mask_shuffle_epi8", "vpshufb_mask128", "__m128i", "__mmask16", "M128I"),
]
MZ_SET1 = [
    # GCC 16.2 / Clang 23.1.5 declare `_mm512_maskz_set1_epi16(..., short)`;
    # `int` was an API deviation (vpbroadcastw reads only the low 16 bits).
    # Pinned by the harness's three-way signature-parity gate.
    ("maskz_set1_epi16", "vpbroadcastw_maskz512", "__m512i", "__mmask32", "short"),
    ("maskz_set1_epi32", "vpbroadcastd_maskz512", "__m512i", "__mmask16", "int"),
    ("maskz_set1_epi64", "vpbroadcastq_maskz512", "__m512i", "__mmask8", "long long"),
]
MZ_INSERT = [
    ("maskz_inserti64x2", "vinserti64x2_maskz512", "__m512i", "__mmask8", "__m128i"),
    ("maskz_inserti32x4", "vinserti32x4_maskz512", "__m512i", "__mmask16", "__m128i"),
]
MZ_EXTRACT = [
    ("maskz_extracti32x4_epi32", "vextracti32x4_maskz512", "__m128i", "__mmask8", "M128I"),
    ("maskz_extracti64x4_epi64", "vextracti64x4_maskz512", "__m256i", "__mmask8", "M256I"),
    ("maskz_extracti64x2_epi64", "vextracti64x2_maskz512", "__m128i", "__mmask8", "M128I"),
]
LOAD512 = [("loadu_si512", "vmovdqu64_load", "M512I")]
STORE512 = [("storeu_si512", "vmovdqu64_store", "M512I")]
SET1 = [
    ("set1_epi8", "vpbroadcastb512", "char"),
    # GCC 16.2 / Clang 23.1.5 both declare `_mm512_set1_epi16(short)`; an
    # `int` parameter was an API deviation AND it widened every literal to an
    # IR I32, so `simd_mask_facts::dest_ptr_splat_shape` could not prove the
    # exact 16-bit lane of a 64-byte broadcast image.  `short` fixes both.
    ("set1_epi16", "vpbroadcastw512", "short"),
    ("set1_epi32", "vpbroadcastd512", "int"),
    ("set1_epi64", "vpbroadcastq512", "long long"),
]
CASTS = [
    ("castsi128_si512", "vcastsi128_512", "__m128i", "M512I"),
    ("zextsi128_si512", "vzextsi128_512", "__m128i", "M512I"),
    ("castsi512_si256", "vcastsi512_256", "__m512i", "M256I"),
    ("castsi256_si512", "vcastsi256_512", "__m256i", "M512I"),
]
REDUCE = [
    ("reduce_add_epu32", "vreduce_add_epu32_512", "unsigned int"),
    ("reduce_add_epi32", "vreduce_add_epu32_512", "int"),
    ("reduce_add_epu64", "vreduce_add_epu64_512", "unsigned long long"),
    ("reduce_add_epi64", "vreduce_add_epu64_512", "long long"),
]

# 128-bit FP: (name, mnemonic, kind) — kind b=bin u=unary s=scalar
FP128_BIN = [
    ("and_ps", "andps128"), ("andnot_ps", "andnps128"), ("or_ps", "orps128"), ("xor_ps", "xorps128"),
    ("and_pd", "andpd128"), ("andnot_pd", "andnpd128"), ("or_pd", "orpd128"), ("xor_pd", "xorpd128"),
    ("add_ss", "addss128"), ("sub_ss", "subss128"), ("mul_ss", "mulss128"), ("div_ss", "divss128"),
    ("min_ss", "minss128"), ("max_ss", "maxss128"),
    ("add_sd", "addsd128"), ("sub_sd", "subsd128"), ("mul_sd", "mulsd128"), ("div_sd", "divsd128"),
    ("min_sd", "minsd128"), ("max_sd", "maxsd128"), ("sqrt_sd", "sqrtsd128"),
    ("div_ps", "divps128"), ("min_ps", "minps128"), ("max_ps", "maxps128"),
    ("unpacklo_ps", "unpcklps128"), ("unpackhi_ps", "unpckhps128"),
    ("div_pd", "divpd128"), ("min_pd", "minpd128"), ("max_pd", "maxpd128"),
    ("unpacklo_pd", "unpcklpd128"), ("unpackhi_pd", "unpckhpd128"),
    ("hadd_ps", "haddps128"), ("hsub_ps", "hsubps128"), ("addsub_ps", "addsubps128"),
    ("hadd_pd", "haddpd128"), ("hsub_pd", "hsubpd128"), ("addsub_pd", "addsubpd128"),
]
FP128_UNI = [
    ("sqrt_ss", "sqrtss128"), ("rcp_ss", "rcpss128"), ("rsqrt_ss", "rsqrtss128"),
    ("sqrt_ps", "sqrtps128"), ("rcp_ps", "rcpps128"), ("rsqrt_ps", "rsqrtps128"),
    ("sqrt_pd", "sqrtpd128"), ("movddup", "movddup128"),
    ("moveldup_ps", "movsldup128"), ("movehdup_ps", "movshdup128"),
    ("cvtps_epi32", "cvtps2dq128"), ("cvtepi32_ps", "cvtdq2ps128"),
    ("cvttps_epi32", "cvttps2dq128"), ("cvtps_pd", "cvtps2pd128"),
    ("cvtpd_ps", "cvtpd2ps128"), ("cvtpd_epi32", "cvtpd2dq128"),
    ("cvtepi32_pd", "cvtdq2pd128"), ("cvttpd_epi32", "cvttpd2dq128"),
]
FP128_SCALAR = [
    ("movemask_ps", "movmskps128", "int", "M128"),
    ("movemask_pd", "movmskpd128", "int", "M128D"),
    ("cvtss_si32", "cvtss2si128", "int", "M128"),
    ("cvtsd_si32", "cvtsd2si128", "int", "M128D"),
    ("cvttss_si32", "cvttss2si128", "int", "M128"),
    ("cvttsd_si32", "cvttsd2si128", "int", "M128D"),
]
FP128_UIMM = [
    ("round_ps", "roundps128", "__m128", "M128"),
    ("round_pd", "roundpd128", "__m128d", "M128D"),
]
FP128_BIMM = [
    ("blend_ps", "blendps128", "__m128", "M128"),
    ("blend_pd", "blendpd128", "__m128d", "M128D"),
    ("dp_ps", "dpps128", "__m128", "M128"),
    ("dp_pd", "dppd128", "__m128d", "M128D"),
    ("insert_ps", "insertps128", "__m128", "M128"),
]
FP128_CMP = [
    ("cmpeq_ps", "cmpps128", "__m128", "M128", 0), ("cmplt_ps", "cmpps128", "__m128", "M128", 1),
    ("cmple_ps", "cmpps128", "__m128", "M128", 2), ("cmpunord_ps", "cmpps128", "__m128", "M128", 3),
    ("cmpneq_ps", "cmpps128", "__m128", "M128", 4), ("cmpnlt_ps", "cmpps128", "__m128", "M128", 5),
    ("cmpnle_ps", "cmpps128", "__m128", "M128", 6), ("cmpord_ps", "cmpps128", "__m128", "M128", 7),
    ("cmpeq_pd", "cmppd128", "__m128d", "M128D", 0), ("cmplt_pd", "cmppd128", "__m128d", "M128D", 1),
    ("cmple_pd", "cmppd128", "__m128d", "M128D", 2), ("cmpunord_pd", "cmppd128", "__m128d", "M128D", 3),
    ("cmpneq_pd", "cmppd128", "__m128d", "M128D", 4), ("cmpnlt_pd", "cmppd128", "__m128d", "M128D", 5),
    ("cmpnle_pd", "cmppd128", "__m128d", "M128D", 6), ("cmpord_pd", "cmppd128", "__m128d", "M128D", 7),
]
FP128_VAR = [
    ("permutevar_ps", "vpermilvarps128", "__m128", "M128"),
    ("permutevar_pd", "vpermilvarpd128", "__m128d", "M128D"),
]
FP128_SHUF = [
    ("shuffle_ps", "shufps128", "__m128", "M128"),
    ("shuffle_pd", "shufpd128", "__m128d", "M128D"),
]
FP128_BLENDV = [
    ("blendv_ps", "blendvps128", "__m128", "M128"),
    ("blendv_pd", "blendvpd128", "__m128d", "M128D"),
]
FP128_FMA = [
    ("fmadd_ps", "fmadd132ps128", "__m128", "M128"),
    ("fmadd_pd", "fmadd132pd128", "__m128d", "M128D"),
    # The rest of the FMA3 family.  Each is ONE instruction that rounds the
    # product once, after the addend is applied; a lane loop over `a*b +- c`
    # rounds twice and only agreed with the reference compilers while
    # -ffp-contract=fast contracted it back into the single instruction.
    ("fmsub_ps", "fmsub132ps128", "__m128", "M128"),
    ("fnmadd_ps", "fnmadd132ps128", "__m128", "M128"),
    ("fnmsub_ps", "fnmsub132ps128", "__m128", "M128"),
    ("fmaddsub_ps", "fmaddsub132ps128", "__m128", "M128"),
    ("fmsubadd_ps", "fmsubadd132ps128", "__m128", "M128"),
    ("fmsub_pd", "fmsub132pd128", "__m128d", "M128D"),
    ("fnmadd_pd", "fnmadd132pd128", "__m128d", "M128D"),
    ("fnmsub_pd", "fnmsub132pd128", "__m128d", "M128D"),
    ("fmaddsub_pd", "fmaddsub132pd128", "__m128d", "M128D"),
    ("fmsubadd_pd", "fmsubadd132pd128", "__m128d", "M128D"),
]

# Scalar FMA3: lane 0 is fused, the upper lanes of `a` pass through, which is
# exactly the 132 placement of the ss/sd encodings.
FP128_FMA_SCALAR = [
    ("fmadd_ss", "fmadd132ss128", "__m128", "M128"),
    ("fmsub_ss", "fmsub132ss128", "__m128", "M128"),
    ("fnmadd_ss", "fnmadd132ss128", "__m128", "M128"),
    ("fnmsub_ss", "fnmsub132ss128", "__m128", "M128"),
    ("fmadd_sd", "fmadd132sd128", "__m128d", "M128D"),
    ("fmsub_sd", "fmsub132sd128", "__m128d", "M128D"),
    ("fnmadd_sd", "fnmadd132sd128", "__m128d", "M128D"),
    ("fnmsub_sd", "fnmsub132sd128", "__m128d", "M128D"),
]
FP128_MOV = [
    ("move_ss", "movss128", "__m128", "M128"),
    ("move_sd", "movsd128", "__m128d", "M128D"),
]
FP128_CVT2 = [
    ("cvtss_sd", "cvtss2sd128", "__m128d", "M128D"),
    ("cvtsd_ss", "cvtsd2ss128", "__m128", "M128"),
]
FP128_SI2FP = [
    ("cvtsi32_ss", "cvtsi2ss128", "__m128", "M128"),
    ("cvtsi64_ss", "cvtsi2ss64_128", "__m128", "M128"),
    ("cvtsi32_sd", "cvtsi2sd128", "__m128d", "M128D"),
    ("cvtsi64_sd", "cvtsi2sd64_128", "__m128d", "M128D"),
]

FP256_BIN = [
    ("div_ps", "vdivps256"), ("min_ps", "vminps256"), ("max_ps", "vmaxps256"),
    ("unpacklo_ps", "vunpcklps256"), ("unpackhi_ps", "vunpckhps256"),
    ("div_pd", "vdivpd256"), ("min_pd", "vminpd256"), ("max_pd", "vmaxpd256"),
    ("unpacklo_pd", "vunpcklpd256"), ("unpackhi_pd", "vunpckhpd256"),
    ("hadd_ps", "vhaddps256"), ("hsub_ps", "vhsubps256"), ("addsub_ps", "vaddsubps256"),
    ("addsub_pd", "vaddsubpd256"),
]
FP256_UNI = [
    ("sqrt_ps", "vsqrtps256"), ("sqrt_pd", "vsqrtpd256"),
    ("cvtps_epi32", "vcvtps2dq256"), ("cvtepi32_ps", "vcvtdq2ps256"),
    ("cvttps_epi32", "vcvttps2dq256"), ("cvtps_pd", "vcvtps2pd256"),
    ("cvtpd_ps", "vcvtpd2ps256"), ("cvtpd_epi32", "vcvtpd2dq256"),
    ("cvtepi32_pd", "vcvtdq2pd256"), ("cvttpd_epi32", "vcvttpd2dq256"),
    ("permutevar_ps", "vpermilvarps256"),
    ("permutevar_pd", "vpermilvarpd256"),
    ("rcp_ps", "vrcpps256"), ("rsqrt_ps", "vrsqrtps256"),
]
FP256_SCALAR = [
    ("movemask_ps", "vmovmskps256", "int", "M256"),
    ("movemask_pd", "vmovmskpd256", "int", "M256D"),
]
FP256_UIMM = [
    ("round_ps", "vroundps256", "__m256", "M256"),
    ("round_pd", "vroundpd256", "__m256d", "M256D"),
    ("permute_ps", "vpermilps256", "__m256", "M256"),
    ("permute_pd", "vpermilpd256", "__m256d", "M256D"),
]
FP256_BIMM = [
    ("blend_ps", "vblendps256", "__m256", "M256"),
    ("blend_pd", "vblendpd256", "__m256d", "M256D"),
    ("dp_ps", "vdpps256", "__m256", "M256"),
]
FP256_CMP = [
    ("cmpeq_ps", "vcmpps256", "__m256", "M256", 0), ("cmplt_ps", "vcmpps256", "__m256", "M256", 1),
    ("cmple_ps", "vcmpps256", "__m256", "M256", 2), ("cmpunord_ps", "vcmpps256", "__m256", "M256", 3),
    ("cmpneq_ps", "vcmpps256", "__m256", "M256", 4), ("cmpnlt_ps", "vcmpps256", "__m256", "M256", 5),
    ("cmpnle_ps", "vcmpps256", "__m256", "M256", 6), ("cmpord_ps", "vcmpps256", "__m256", "M256", 7),
    ("cmpeq_pd", "vcmppd256", "__m256d", "M256D", 0), ("cmplt_pd", "vcmppd256", "__m256d", "M256D", 1),
    ("cmple_pd", "vcmppd256", "__m256d", "M256D", 2), ("cmpunord_pd", "vcmppd256", "__m256d", "M256D", 3),
    ("cmpneq_pd", "vcmppd256", "__m256d", "M256D", 4), ("cmpnlt_pd", "vcmppd256", "__m256d", "M256D", 5),
    ("cmpnle_pd", "vcmppd256", "__m256d", "M256D", 6), ("cmpord_pd", "vcmppd256", "__m256d", "M256D", 7),
]
FP256_SHUF = [
    ("shuffle_ps", "vshufps256", "__m256", "M256"),
    ("shuffle_pd", "vshufpd256", "__m256d", "M256D"),
]
FP256_BLENDV = [
    ("blendv_ps", "vblendvps256", "__m256", "M256"),
    ("blendv_pd", "vblendvpd256", "__m256d", "M256D"),
]
FP256_FMA = [
    ("fmadd_ps", "vfmadd132ps256", "__m256", "M256"),
    ("fmadd_pd", "vfmadd132pd256", "__m256d", "M256D"),
    ("fmsub_ps", "vfmsub132ps256", "__m256", "M256"),
    ("fnmadd_ps", "vfnmadd132ps256", "__m256", "M256"),
    ("fnmsub_ps", "vfnmsub132ps256", "__m256", "M256"),
    ("fmaddsub_ps", "vfmaddsub132ps256", "__m256", "M256"),
    ("fmsubadd_ps", "vfmsubadd132ps256", "__m256", "M256"),
    ("fmsub_pd", "vfmsub132pd256", "__m256d", "M256D"),
    ("fnmadd_pd", "vfnmadd132pd256", "__m256d", "M256D"),
    ("fnmsub_pd", "vfnmsub132pd256", "__m256d", "M256D"),
    ("fmaddsub_pd", "vfmaddsub132pd256", "__m256d", "M256D"),
    ("fmsubadd_pd", "vfmsubadd132pd256", "__m256d", "M256D"),
]
FP256_MISC = [
    ("permute2f128_ps", "vperm2f128", "__m256", "M256"),
    ("permute2f128_pd", "vperm2f128", "__m256d", "M256D"),
    ("insertf128_ps", "vinsertf128", "__m256", "M256"),
    ("insertf128_pd", "vinsertf128", "__m256d", "M256D"),
    ("extractf128_ps", "vextractf128", "__m128", "M128"),
    ("extractf128_pd", "vextractf128", "__m128d", "M128D"),
    ("insertf128_si256", "vinsertf128", "__m256i", "M256I"),
    ("extractf128_si256", "vextractf128", "__m128i", "M128I"),
]

# ------------------------------------------------------------- emit -------
L = []
w = L.append

w("/* Generated by scripts/gen_lcccsimd.py — DO NOT EDIT BY HAND. */")
w("#ifndef _LCCCSIMD_H_INCLUDED")
w("#define _LCCCSIMD_H_INCLUDED")
w("")
w("/* ---- vector types (single definition point for ALL widths) ---- */")
for align, elty, cnt, name in [
    (16, "float", 4, "__m128"), (16, "double", 2, "__m128d"),
    (16, "long long", 2, "__m128i"), (1, "long long", 2, "__m128i_u"),
    (1, "double", 2, "__m128d_u"), (1, "float", 4, "__m128_u"),
    (32, "float", 8, "__m256"), (32, "double", 4, "__m256d"),
    (32, "long long", 4, "__m256i"), (1, "long long", 4, "__m256i_u"),
    (1, "double", 4, "__m256d_u"), (1, "float", 8, "__m256_u"),
    (64, "float", 16, "__m512"), (64, "double", 8, "__m512d"),
    (64, "long long", 8, "__m512i"), (1, "long long", 8, "__m512i_u"),
    (1, "double", 8, "__m512d_u"), (1, "float", 16, "__m512_u"),
]:
    size = cnt * {"float": 4, "double": 8, "long long": 8}[elty]
    alignment = ", __aligned__(1)" if align == 1 else ""
    w(f"typedef {elty} {name} __attribute__((__vector_size__({size}){alignment}, __may_alias__));")
    w("")
w("/* Vector elements are not addressable lvalues in GNU C. */")
w("#define __CCC_LANE_ADDRESS(v, i) ((void *)((unsigned char *)&(v) + sizeof((v)[0]) * (i)))")
w("")
w("/* AVX-512 opmask types */")
w("typedef unsigned char __mmask8;")
w("typedef unsigned short __mmask16;")
w("typedef unsigned int __mmask32;")
w("typedef unsigned long long __mmask64;")
w("")
w("/* GCC-compatible vector extension types used by system headers */")
for elty, cnt, name in [
    ("float", 4, "__v4sf"), ("double", 2, "__v2df"),
    ("long long", 2, "__v2di"), ("unsigned long long", 2, "__v2du"),
    ("int", 4, "__v4si"), ("unsigned int", 4, "__v4su"),
    ("short", 8, "__v8hi"), ("unsigned short", 8, "__v8hu"),
    ("char", 16, "__v16qi"), ("signed char", 16, "__v16qs"),
    ("unsigned char", 16, "__v16qu"),
    ("float", 8, "__v8sf"), ("double", 4, "__v4df"),
    ("long long", 4, "__v4di"), ("unsigned long long", 4, "__v4du"),
    ("int", 8, "__v8si"), ("unsigned int", 8, "__v8su"),
    ("short", 16, "__v16hi"), ("unsigned short", 16, "__v16hu"),
    ("char", 32, "__v32qi"), ("unsigned char", 32, "__v32qu"),
    ("float", 16, "__v16sf"), ("double", 8, "__v8df"),
    ("long long", 8, "__v8di"), ("unsigned long long", 8, "__v8du"),
    ("int", 16, "__v16si"), ("unsigned int", 16, "__v16su"),
    ("short", 32, "__v32hi"), ("unsigned short", 32, "__v32hu"),
    ("char", 64, "__v64qi"), ("unsigned char", 64, "__v64qu"),
]:
    element_bytes = {"float": 4, "double": 8, "long long": 8, "unsigned long long": 8,
                     "int": 4, "unsigned int": 4, "short": 2, "unsigned short": 2,
                     "char": 1, "signed char": 1, "unsigned char": 1}[elty]
    w(f"typedef {elty} {name} __attribute__ ((__vector_size__ ({cnt * element_bytes})));")
w("")
w("/*")
w(" * Generic SIMD builtin family: __lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}.")
w(" * First builtin argument = instruction immediate (0 for non-immediate ops);")
w(" * the compiler drops it and re-appends it as the last IR operand.")
w(" *")
w(" * Public values and 128-bit FP/conversion helper results are native vectors.")
w(" * Other private families retain pointer-result adapters. The backend keeps")
w(" * XMM/YMM/ZMM values between consecutive intrinsics (vec_live_regs cache).")
w(" */")
w("")
# Native result adapters must never reinterpret a returned vector as an address.
for kind in ("M128", "M128D", "M128I", "M256", "M256D"):
    w(f"#define __CCC_{kind}_FROM_NATIVE(e) ((__{kind.lower()})(e))")
w("")
w("#define __CCC_M128I_FROM_BUILTIN(e) (*(__m128i *)(e))")
w("#define __CCC_M128_FROM_BUILTIN(e)  (*(__m128 *)(e))")
w("#define __CCC_M128D_FROM_BUILTIN(e) (*(__m128d *)(e))")
w("#define __CCC_M256I_FROM_BUILTIN(e) (*(__m256i *)(e))")
w("#define __CCC_M256_FROM_BUILTIN(e)  (*(__m256 *)(e))")
w("#define __CCC_M256D_FROM_BUILTIN(e) (*(__m256d *)(e))")
w("#define __CCC_M512I_FROM_BUILTIN(e) (*(__m512i *)(e))")
w("#define __CCC_M512_FROM_BUILTIN(e)  (*(__m512 *)(e))")
w("#define __CCC_M512D_FROM_BUILTIN(e) (*(__m512d *)(e))")
w("")
w("/* A mask argument of a macro, as the mask parameter of GCC's function takes")
w(" * it. A floating value is converted to the mask type: a macro has no")
w(" * parameter to do that, and `(k) & compare(...)` with a `double` k is no")
w(" * expression at all. An integer is left as it is written: the compare it is")
w(" * ANDed with has no bit above the mask's width, so the AND is the")
w(" * conversion, and a cast in front of it would cost a second truncation of a")
w(" * mask kept in a wider object. The selection is made when the macro is")
w(" * compiled, and the argument is evaluated once. */")
w("#define __CCC_MASK_ARG(T, k) \\")
w("    _Generic((k), float: (T)(k), double: (T)(k), long double: (T)(k), default: (k))")
w("")

ALWAYS = "__attribute__((__always_inline__, __artificial__))"

NATIVE_256_FP = {f"256_ps_v{op}{kind}256"
                 for op in ("div", "min", "max", "sqrt") for kind in ("ps", "pd")}
# Every 256-bit FP builtin must return its vector type by value. A name missing
# here falls back to `void *` and is read through the wrong ABI slot (the
# AVX1 mirror `vaddsubpd256` returned garbage until it was listed).
NATIVE_256_FP |= {"256_ps_vaddsubpd256", "256_ps_vaddsubps256", "256_ps_vdpps256",
                  "256_ps_vrcpps256", "256_ps_vrsqrtps256"}

def proto(name, ret, params):
    assert ret == "void" or ret.startswith("m"), f"invalid vector builtin result: {name}: {ret}"
    rt = "void" if ret == "void" else ("__" + ret if name.startswith("128_ps_") or name in NATIVE_256_FP else "void *")
    w(f"{rt} __lccc_simd{name}({', '.join(params)});")

def wrap(decl, body):
    w(f"static __inline__ {ALWAYS} {decl}")
    w(body)
    w("")


def macro(name, body, after=()):
    """Emit a #define wrapper. Used for IMMEDIATE-taking intrinsics: macro
    parameters are substituted textually, so the immediate arrives at the
    builtin call as a literal (a function parameter would be a runtime value
    and the compiler could not fold it into the instruction).

    `after` is a verbatim block emitted between the define and the blank line
    (comments and sibling #defines that belong to the same API group)."""
    w(f"#define {name} {body}")
    for line in after:
        w(line)
    w("")

def r(s):
    return s.replace("__lccc_simd512_i_", "lccc_simd512_i_") if False else s

# ---- 512-bit binary (2-arg) ----
for name, mn in BIN512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a", "__m512i __b"])
for name, mn in BIN512:
    wrap(f"__m512i _mm512_{name}(__m512i __a, __m512i __b)",
         f"{{ return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __a, __b)); }}")
# ---- 512-bit binary (3-arg: dpbusd family) ----
for name, mn in BIN3_512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a", "__m512i __b", "__m512i __c"])
for name, mn in BIN3_512:
    wrap(f"__m512i _mm512_{name}(__m512i __a, __m512i __b, __m512i __c)",
         f"{{ return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __a, __b, __c)); }}")

# ---- 512-bit unary ----
for name, mn in UNI512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a"])
for name, mn in UNI512:
    wrap(f"__m512i _mm512_{name}(__m512i __a)",
         f"{{ return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __a)); }}")
# ---- 512-bit binary+imm ----
for name, mn in BIN_IMM512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a"])
# The count is GCC's `unsigned int`: a negative one is a count past the lane,
# and it need not be a constant (`vpslld %xmm1, %zmm0, %zmm0`).
for name, mn in BIN_IMM512:
    macro(f"_mm512_{name}(__a, __imm)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}((unsigned int)(__imm), (__a)))")
# ---- 512-bit unary+imm ----
for name, mn in UNI_IMM512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a"])
for name, mn in UNI_IMM512:
    macro(f"_mm512_{name}(__a, __imm)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm, __a))")
# ---- 128/256-bit ternary (AVX-512VL) ----
for wd, pfx, m in [(128, "", "M128I"), (256, "256", "M256I")]:
    for el in ["epi32", "epi64"]:
        mn = "vpternlogd" + str(wd)
        ty = "__m128i" if wd == 128 else "__m256i"
        proto(f"{wd}_i_{mn}", "m512i", ["long", ty + " __a", ty + " __b", ty + " __c"])
        macro(f"_mm{pfx}_ternarylogic_{el}(__a, __b, __c, __imm)",
              f"__CCC_{m}_FROM_BUILTIN(__lccc_simd{wd}_i_{mn}(__imm, __a, __b, __c))")

# ---- 512-bit ternary+imm ----
for name, mn in TRI_IMM512:
    is_tern = "ternarylogic" in name
    extra = ", __c" if is_tern else ""
    call = ", __a, __b, __c" if is_tern else ", __a, __b"
    # The immediate arrives through the leading `long` slot (the macro passes
    # `(__imm, __a, __b[, __c])`), so the proto must NOT append a trailing
    # `int __imm` parameter.  A trailing imm made the declaration one longer
    # than the call and the sema arity checker rejected every user-level
    # ternary/alignr/clmul intrinsic (t128/t256/t512 suites).
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a", "__m512i __b"] +
          (["__m512i __c"] if is_tern else []))
    macro(f"_mm512_{name}(__a, __b{extra}, __imm)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm{call}))")
# ---- extract ----
for name, mn, rty, m in EXTRACT512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a"])
for name, mn, rty, m in EXTRACT512:
    macro(f"_mm512_{name}(__a, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm, __a))")
# ---- insert ----
for name, mn, srcty in INSERT512:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a", f"{srcty} __b"])
for name, mn, srcty in INSERT512:
    macro(f"_mm512_{name}(__a, __b, __imm)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm, __a, __b))")
# ---- mask compares ----
# `cmpeq_*` and `cmp_*` share ONE builtin mnemonic (the predicate arrives
# through the leading `long` immediate).  Emitting a prototype per TABLE
# ROW produced 11 duplicate C declarations in the merged tree.  C tolerates
# identical redeclarations, but a generated header must be canonical: dedup
# by mnemonic and FAIL CLOSED if two rows ever disagree on the mask width
# (that disagreement would be a real ABI bug, not harmless noise).
_cmp_proto_seen = {}
for name, mn, mty, has_imm in CMP_MASK:
    if mn in _cmp_proto_seen:
        assert _cmp_proto_seen[mn] == mty, (
            f"{mn}: conflicting mask types {_cmp_proto_seen[mn]} vs {mty}"
        )
        continue
    _cmp_proto_seen[mn] = mty
    vty = "__m512i" if mn.endswith("512") else ("__m256i" if mn.endswith("256") else "__m128i")
    w(f"{mty} __lccc_simd512_i_{mn}(long, {vty} __a, {vty} __b);")
for name, mn, mty, has_imm in CMP_MASK:
    pfx, vty = ("_mm512_", "__m512i") if mn.endswith("512") else (
        ("_mm256_", "__m256i") if mn.endswith("256") else ("_mm_", "__m128i"))
    # BOTH spellings are macros.  A `static __inline__` wrapper takes its
    # `__m512i` parameters BY VALUE, so `_mm512_cmpeq_epi8_mask(v, v)`
    # materialised TWO distinct stack objects and the compiler's
    # repeated-operand identity (`x == x` is all-ones) could not fire --
    # measured: 25 extra instructions and 5 `vpcmp` + 5 `kmovq` pairs in
    # the stage-5 differential fixture.  A macro forwards each argument
    # exactly once to the builtin, so the two operands stay the SAME SSA
    # value and the fold reduces the whole call to an immediate.  GCC 16.2
    # and Clang 23.1.5 use their own headers and are unaffected.
    if has_imm:
        macro(f"{pfx}{name}(__a, __b, __imm)",
              f"({mty})__lccc_simd512_i_{mn}(__imm, __a, __b)")
        # The predicates that have a name, and the forms that take a mask.
        # `vpcmp` has one instruction per element type and takes the
        # predicate as an immediate, so every name below is the builtin of
        # this row with a number in front.  A `_mask_` form computes the
        # compare in the lanes its mask selects and 0 in the others, which
        # is the AND of the two masks.  lccc keeps a mask in a general
        # register, so the AND is an `and` there; GCC moves the mask into a
        # `k` register and compares under it (`vpcmpd ..., %k0{%k1}`).
        element = name[len("cmp_"):-len("_mask")]
        for predicate, imm in CMP_PREDICATES:
            if predicate != "cmpeq":  # `cmpeq` is a row of its own above
                macro(f"{pfx}{predicate}_{element}_mask(__a, __b)",
                      f"({mty})__lccc_simd512_i_{mn}({imm}, __a, __b)")
            macro(f"{pfx}mask_{predicate}_{element}_mask(__k, __a, __b)",
                  f"({mty})(__CCC_MASK_ARG({mty}, __k) & "
                  f"__lccc_simd512_i_{mn}({imm}, __a, __b))")
        # The mask goes through `__CCC_MASK_ARG`: `(__k) &` took whatever
        # was written, and a `double` there was no operand of `&` at all
        # (and the compiler stopped with an internal error where it should
        # have said so). A plain cast to the mask type would be right too
        # and is not free: in a function that keeps one mask in a wider
        # object and uses it at several widths, it is a `movzwl` per call
        # (66 instructions in tests/regression/avx512_mask_compare_names.c).
        macro(f"{pfx}mask_cmp_{element}_mask(__k, __a, __b, __imm)",
              f"({mty})(__CCC_MASK_ARG({mty}, __k) & "
              f"__lccc_simd512_i_{mn}(__imm, __a, __b))")
    else:
        macro(f"{pfx}{name}(__a, __b)",
              f"({mty})__lccc_simd512_i_{mn}(0, __a, __b)")
# ---- masked loads/stores ----
for name, mn, vty, mty, m in MZ_LOAD:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", "const void *__p"])
for name, mn, vty, mty, m in MZ_LOAD:
    pfx = "_mm512_" if mn.endswith("512") else ("_mm256_" if mn.endswith("256") else "_mm_")
    macro(f"{pfx}{name}(__mask, __p)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __mask, __p))")
for name, mn, vty, mty, m in M_LOAD:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", "const void *__p", vty + " __old"])
for name, mn, vty, mty, m in M_LOAD:
    pfx = "_mm512_" if mn.endswith("512") else ("_mm256_" if mn.endswith("256") else "_mm_")
    macro(f"{pfx}{name}(__old, __mask, __p)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __mask, __p, __old))")
for name, mn, vty, mty, m in M_STORE:
    proto(f"512_i_{mn}", "void", ["long", "void *__p", mty + " __mask", vty + " __a"])
for name, mn, vty, mty, m in M_STORE:
    pfx = "_mm512_" if mn.endswith("512") else ("_mm256_" if mn.endswith("256") else "_mm_")
    macro(f"{pfx}{name}(__p, __mask, __a)",
          f"__lccc_simd512_i_{mn}(0, __p, __mask, __a)")
# ---- masked arithmetic ----
for name, mn, vty, mty, m in MZ_BIN:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", "__m512i __a", "__m512i __b"])
for name, mn, vty, mty, m in MZ_BIN:
    macro(f"_mm512_{name}(__mask, __a, __b)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __mask, __a, __b))")
# ---- AVX-512VL/BW masked byte shuffles (128-bit) ----
for name, mn, vty, mty, m in MZ_SHUFB128:
    proto(f"512_i_{mn}", "m512i",
          ["long", mty + " __mask", vty + " __a", vty + " __b"])
for name, mn, vty, mty, m in M_SHUFB128:
    proto(f"512_i_{mn}", "m512i",
          ["long", mty + " __mask", vty + " __src", vty + " __a", vty + " __b"])
# The PUBLIC `_mm_mask*_shuffle_epi8` wrappers live in
# `include/avx512fintrin.h` (hand-maintained, matching GCC's API). Defining
# a same-named macro HERE would textually rewrite that header's inline
# definition into garbage -- measured: 46 parse errors in a clean
# three-way build. Only the builtin prototypes belong in lcccsimd.h.
for name, mn, vty, mty, gty in MZ_SET1:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", gty + " __a"])
for name, mn, vty, mty, gty in MZ_SET1:
    macro(f"_mm512_{name}(__mask, __a)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __mask, __a))")
for name, mn, vty, mty, srcty in MZ_INSERT:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", "__m512i __a", srcty + " __b"])
for name, mn, vty, mty, srcty in MZ_INSERT:
    macro(f"_mm512_{name}(__mask, __a, __b, __imm)",
          f"__CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm, __mask, __a, __b))")
for name, mn, rty, mty, m in MZ_EXTRACT:
    proto(f"512_i_{mn}", "m512i", ["long", mty + " __mask", "__m512i __a"])
for name, mn, rty, mty, m in MZ_EXTRACT:
    macro(f"_mm512_{name}(__mask, __a, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(__imm, __mask, __a))")
# ---- loads/stores/set1/casts/reduce ----
for name, mn, m in LOAD512:
    proto(f"512_i_{mn}", "m512i", ["long", "const void *__p"])
for name, mn, m in LOAD512:
    wrap(f"__m512i _mm512_{name}(const void *__p)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __p)); }}")
for name, mn, m in STORE512:
    proto(f"512_i_{mn}", "void", ["long", "void *__p", "__m512i __a"])
for name, mn, m in STORE512:
    wrap(f"void _mm512_{name}(void *__p, __m512i __a)",
         f"{{ __lccc_simd512_i_{mn}(0, __p, __a); }}")
for name, mn, gty in SET1:
    proto(f"512_i_{mn}", "m512i", ["long", gty + " __a"])
for name, mn, gty in SET1:
    wrap(f"__m512i _mm512_{name}({gty} __a)",
         f"{{ return __CCC_M512I_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __a)); }}")
for name, mn, srcty, m in CASTS:
    proto(f"512_i_{mn}", "m512i", ["long", srcty + " __a"])
for name, mn, srcty, m in CASTS:
    wrap(f"__{m.lower()} _mm512_{name}({srcty} __a)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd512_i_{mn}(0, __a)); }}")
for name, mn, rty in REDUCE:
    proto(f"512_i_{mn}", "m512i", ["long", "__m512i __a"])
for name, mn, rty in REDUCE:
    wrap(f"{rty} _mm512_{name}(__m512i __a)",
         f"{{ return ({rty})__lccc_simd512_i_{mn}(0, __a); }}")

# ---- 128-bit FP ----
for name, mn in FP128_BIN:
    vty, m = ("__m128", "M128") if name.endswith("_ps") or name.endswith("_ss") else ("__m128d", "M128D")
    proto(f"128_ps_{mn}", vty[2:], ["long", vty + " __a", vty + " __b"])
    wrap(f"{vty} _mm_{name}({vty} __a, {vty} __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b)); }}")
# Conversions have independent source/result element types and widths.
# Suffix-based inference cannot describe either the integer carrier or a
# widening/narrowing conversion. Keep one typed table for all three widths.
PACKED_CONVERSIONS = [
    ("cvtps_epi32", "cvtps2dq", "s", "i", False),
    ("cvttps_epi32", "cvttps2dq", "s", "i", False),
    ("cvtepi32_ps", "cvtdq2ps", "i", "s", False),
    ("cvtps_pd", "cvtps2pd", "s", "d", True),
    ("cvtepi32_pd", "cvtdq2pd", "i", "d", True),
    ("cvtpd_ps", "cvtpd2ps", "d", "s", True),
    ("cvtpd_epi32", "cvtpd2dq", "d", "i", True),
    ("cvttpd_epi32", "cvttpd2dq", "d", "i", True),
]

def vector_type(width, kind):
    return f"__m{width}" + {"s": "", "d": "d", "i": "i"}[kind]

for width in (128, 256, 512):
    for name, insn, src_kind, dst_kind, changes_width in PACKED_CONVERSIONS:
        src_width = width // 2 if changes_width and dst_kind == "d" else width
        dst_width = width // 2 if changes_width and src_kind == "d" else width
        src_width, dst_width = max(128, src_width), max(128, dst_width)
        src_ty, dst_ty = vector_type(src_width, src_kind), vector_type(dst_width, dst_kind)
        mn = ("v" if width > 128 else "") + insn + str(width)
        pfx = "_mm_" if width == 128 else f"_mm{width}_"
        proto(f"{width}_ps_{mn}", dst_ty[2:], ["long", src_ty + " __a"])
        wrap(f"{dst_ty} {pfx}{name}({src_ty} __a)",
             f"{{ return __CCC_{dst_ty[2:].upper()}_FROM_BUILTIN(__lccc_simd{width}_ps_{mn}(0, __a)); }}")

# ---- F16C half-precision conversions (<f16cintrin.h>) ----
# vcvtph2ps widens the low halves exactly. vcvtps2ph rounds each float under an
# imm8 that is a builtin immediate, so it is a macro, like _mm_blend_ps.
# The half-precision carrier is __m128i, which the generic conversion table
# above cannot express (it types only the float and double vectors).
w("/* F16C (<f16cintrin.h>). vcvtph2ps widens the four low halves exactly.")
w(" * vcvtps2ph rounds each float under an imm8 that is a builtin immediate,")
w(" * so these two are macros, like _mm_blend_ps. */")
proto("128_ps_cvtph2ps128", "m128", ["long", "__m128i __a"])
wrap("__m128 _mm_cvtph_ps(__m128i __a)",
     "{ return __CCC_M128_FROM_BUILTIN(__lccc_simd128_ps_cvtph2ps128(0, __a)); }")
proto("256_ps_vcvtph2ps256", "m256", ["long", "__m128i __a"])
wrap("__m256 _mm256_cvtph_ps(__m128i __a)",
     "{ return __CCC_M256_FROM_BUILTIN(__lccc_simd256_ps_vcvtph2ps256(0, __a)); }")
proto("128_ps_cvtps2ph128", "m128i", ["long", "__m128 __a"])
macro("_mm_cvtps_ph(__a, __imm)",
      "__CCC_M128I_FROM_BUILTIN(__lccc_simd128_ps_cvtps2ph128(__imm, __a))")
proto("256_ps_vcvtps2ph256", "m128i", ["long", "__m256 __a"])
macro("_mm256_cvtps_ph(__a, __imm)",
      "__CCC_M128I_FROM_BUILTIN(__lccc_simd256_ps_vcvtps2ph256(__imm, __a))")

for name, mn in FP128_UNI:
    if name.startswith("cvt"):
        continue
    vty, m = ("__m128", "M128") if name.endswith("_ps") or name.endswith("_ss") or name.startswith("rcp") or name.startswith("rsqrt") else ("__m128d", "M128D")
    proto(f"128_ps_{mn}", vty[2:], ["long", vty + " __a"])
    wrap(f"{vty} _mm_{name}({vty} __a)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a)); }}")
for name, mn, rty, m in FP128_SCALAR:
    vty = "__" + m.lower()
    w(f"{rty} __lccc_simd128_ps_{mn}(long, {vty} __a);")
    wrap(f"{rty} _mm_{name}({vty} __a)",
         f"{{ return ({rty})__lccc_simd128_ps_{mn}(0, __a); }}")
for name, mn, rty, m in FP128_UIMM:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a"])
    macro(f"_mm_{name}(__a, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(__imm, __a))")
for name, mn, rty, m in FP128_BIMM:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm_{name}(__a, __b, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(__imm, __a, __b))")
# _mm_extract_ps(a, imm) -> int
w("int __lccc_simd128_ps_extractps128(long, __m128 __a);")
macro("_mm_extract_ps(__a, __imm)",
      "(int)__lccc_simd128_ps_extractps128(__imm, __a)")

for name, mn, rty, m, imm in FP128_CMP:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm_{name}(__a, __b)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}({imm}, __a, __b))")
# generic _mm_cmp_ps/_mm_cmp_pd(a, b, imm)
proto("128_ps_cmpps128", "m128", ["long", "__m128 __a", "__m128 __b"])
proto("128_ps_cmppd128", "m128d", ["long", "__m128d __a", "__m128d __b"])
# Scalar compares (CMPSS / CMPSD). Each is a packed compare then a lane merge
# under the same predicate. Emitted verbatim after the packed macro they use.
_CMP_SS_LINES = r'''/* Scalar single-precision compare: low lane from the predicate, upper three
 * lanes from the first operand (CMPSS). See _mm_cmp_sd below. */
#define _mm_cmp_ss(__a, __b, __imm)                                             \
    __extension__ ({                                                           \
        __m128 __cmp_ss_a = (__a);                                             \
        _mm_move_ss(__cmp_ss_a, _mm_cmp_ps(__cmp_ss_a, (__b), (__imm)));       \
    })'''.split("\n")
_CMP_SD_LINES = r'''/* Scalar compares: the low lane is the predicate on the low lanes, the upper lane
 * comes from the first operand (CMPSD / CMPSS). A packed compare then a lane
 * merge gives exactly that, under the same predicate. */
#define _mm_cmp_sd(__a, __b, __imm)                                             \
    __extension__ ({                                                           \
        __m128d __cmp_sd_a = (__a);                                            \
        _mm_move_sd(__cmp_sd_a, _mm_cmp_pd(__cmp_sd_a, (__b), (__imm)));       \
    })'''.split("\n")

macro("_mm_cmp_ps(__a, __b, __imm)",
      "__CCC_M128_FROM_BUILTIN(__lccc_simd128_ps_cmpps128(__imm, __a, __b))",
      _CMP_SS_LINES)
macro("_mm_cmp_pd(__a, __b, __imm)",
      "__CCC_M128D_FROM_BUILTIN(__lccc_simd128_ps_cmppd128(__imm, __a, __b))",
      _CMP_SD_LINES)

for name, mn, rty, m in FP128_VAR:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", "__m128i __b"])
    wrap(f"{rty} _mm_{name}({rty} __a, __m128i __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b)); }}")
for name, mn, rty, m in FP128_SHUF:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm_{name}(__a, __b, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(__imm, __a, __b))")
for name, mn, rty, m in FP128_BLENDV:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __mask", rty + " __a", rty + " __b"])
    wrap(f"{rty} _mm_{name}({rty} __a, {rty} __b, {rty} __mask)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __mask, __a, __b)); }}")
for name, mn, rty, m in FP128_FMA:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b", rty + " __c"])
    macro(f"_mm_{name}(__a, __b, __c)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b, __c))")
for name, mn, rty, m in FP128_FMA_SCALAR:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b", rty + " __c"])
    macro(f"_mm_{name}(__a, __b, __c)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b, __c))")
for name, mn, rty, m in FP128_MOV:
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    wrap(f"{rty} _mm_{name}({rty} __a, {rty} __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b)); }}")
for name, mn, rty, m in FP128_CVT2:
    a_ty = rty
    b_ty = "__m128" if name == "cvtss_sd" else "__m128d"
    proto(f"128_ps_{mn}", rty[2:], ["long", a_ty + " __a", b_ty + " __b"])
    wrap(f"{rty} _mm_{name}({a_ty} __a, {b_ty} __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __b)); }}")
for name, mn, rty, m in FP128_SI2FP:
    gty = "long long" if "64" in name else "int"
    proto(f"128_ps_{mn}", rty[2:], ["long", rty + " __a", gty + " __i"])
    wrap(f"{rty} _mm_{name}({rty} __a, {gty} __i)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd128_ps_{mn}(0, __a, __i)); }}")

# ---- 256-bit FP ----
for name, mn in FP256_BIN:
    vty, m = ("__m256", "M256") if name.endswith("_ps") else ("__m256d", "M256D")
    proto(f"256_ps_{mn}", vty[2:], ["long", vty + " __a", vty + " __b"])
    wrap(f"{vty} _mm256_{name}({vty} __a, {vty} __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(0, __a, __b)); }}")
FP256_VAR = [x for x in FP256_UNI if x[0].startswith("permutevar")]
FP256_UNI = [x for x in FP256_UNI if not x[0].startswith("permutevar")]
for name, mn in FP256_UNI:
    if name.startswith("cvt"):
        continue
    vty, m = ("__m256", "M256") if name.endswith("_ps") else ("__m256d", "M256D")
    proto(f"256_ps_{mn}", vty[2:], ["long", vty + " __a"])
    wrap(f"{vty} _mm256_{name}({vty} __a)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(0, __a)); }}")
for name, mn in FP256_VAR:
    vty, m = ("__m256", "M256") if name.endswith("_ps") else ("__m256d", "M256D")
    rty = "m256" if name.endswith("_ps") else "m256d"
    proto(f"256_ps_{mn}", rty, ["long", vty + " __a", "__m256i __b"])
    wrap(f"{vty} _mm256_{name}({vty} __a, __m256i __b)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(0, __a, __b)); }}")
for name, mn, rty, m in FP256_SCALAR:
    vty = "__" + m.lower()
    w(f"{rty} __lccc_simd256_ps_{mn}(long, {vty} __a);")
    wrap(f"{rty} _mm256_{name}({vty} __a)",
         f"{{ return __lccc_simd256_ps_{mn}(0, __a); }}")
# VTEST is a two-vector sign-bit reduction, not an integer PTEST or a
# floating-point comparison. Keep every width/type/flag API on the raw builtin.
for bits in (128, 256):
    for suffix in ("ps", "pd"):
        vty = f"__m{bits}" + ("d" if suffix == "pd" else "")
        prefix = "_mm256" if bits == 256 else "_mm"
        for flag in ("z", "c", "nzc"):
            name = f"{prefix}_test{flag}_{suffix}"
            builtin = f"__lccc_avx_test{flag}{suffix}{bits}"
            w(f"int {builtin}({vty}, {vty});")
            w(f"static __inline__ int __attribute__((__always_inline__, __artificial__, __target__(\"avx\")))")
            w(f"{name}({vty} __a, {vty} __b)")
            w(f"{{ return {builtin}(__a, __b); }}")
            w("")
# 256-bit integer PTEST (AVX, not AVX2) observes every payload bit; it has its
# own private builtin so it can never be confused with the sign-bit VTEST.
for flag in ("z", "c", "nzc"):
    builtin = f"__lccc_avx_test{flag}si256"
    w(f"int {builtin}(__m256i, __m256i);")
    w(f"static __inline__ int __attribute__((__always_inline__, __artificial__, __target__(\"avx\")))")
    w(f"_mm256_test{flag}_si256(__m256i __a, __m256i __b)")
    w(f"{{ return {builtin}(__a, __b); }}")
    w("")
for name, mn, rty, m in FP256_UIMM:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __a"])
    macro(f"_mm256_{name}(__a, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(__imm, __a))")
for name, mn, rty, m in FP256_BIMM:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm256_{name}(__a, __b, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(__imm, __a, __b))")
for name, mn, rty, m, imm in FP256_CMP:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm256_{name}(__a, __b)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}({imm}, __a, __b))")
for name, mn, rty, m in FP256_SHUF:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
    macro(f"_mm256_{name}(__a, __b, __imm)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(__imm, __a, __b))")
for name, mn, rty, m in FP256_BLENDV:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __mask", rty + " __a", rty + " __b"])
    wrap(f"{rty} _mm256_{name}({rty} __a, {rty} __b, {rty} __mask)",
         f"{{ return __CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(0, __mask, __a, __b)); }}")
for name, mn, rty, m in FP256_FMA:
    proto(f"256_ps_{mn}", rty[2:], ["long", rty + " __a", rty + " __b", rty + " __c"])
    macro(f"_mm256_{name}(__a, __b, __c)",
          f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_ps_{mn}(0, __a, __b, __c))")
for name, mn, rty, m in FP256_MISC:
    # Integer rows use the "i" class, the only integer class the compiler
    # recognises (builtins.rs resolve_builtin). Naming them "si" would leave
    # the call unrecognised and fail at link time.
    family = "i" if name.endswith("_si256") else ("pd" if name.endswith("_pd") else "ps")
    if name.startswith("extract"):
        src_ty = {"M128": "__m256", "M128D": "__m256d", "M128I": "__m256i"}[m]
        proto(f"256_{family}_{mn}", rty[2:], ["long", src_ty + " __a"])
        macro(f"_mm256_{name}(__a, __imm)",
              f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_{family}_{mn}(__imm, __a))")
    elif name.startswith("insert"):
        half_ty = {"M256": "__m128", "M256D": "__m128d", "M256I": "__m128i"}[m]
        proto(f"256_{family}_{mn}", rty[2:], ["long", rty + " __a", half_ty + " __b"])
        macro(f"_mm256_{name}(__a, __b, __imm)",
              f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_{family}_{mn}(__imm, __a, __b))")
    else:
        proto(f"256_{family}_{mn}", rty[2:], ["long", rty + " __a", rty + " __b"])
        macro(f"_mm256_{name}(__a, __b, __imm)",
              f"__CCC_{m}_FROM_BUILTIN(__lccc_simd256_{family}_{mn}(__imm, __a, __b))")
# generic 256 cmp
proto("256_ps_vcmpps256", "m256", ["long", "__m256 __a", "__m256 __b"])
proto("256_ps_vcmppd256", "m256d", ["long", "__m256d __a", "__m256d __b"])
macro("_mm256_cmp_ps(__a, __b, __imm)",
      "__CCC_M256_FROM_BUILTIN(__lccc_simd256_ps_vcmpps256(__imm, __a, __b))")
macro("_mm256_cmp_pd(__a, __b, __imm)",
      "__CCC_M256D_FROM_BUILTIN(__lccc_simd256_ps_vcmppd256(__imm, __a, __b))")

w("#endif /* _LCCCSIMD_H_INCLUDED */")
# Only this family has native result prototypes. Other legacy adapters remain
# pointer-result APIs until their own result-type contracts are migrated.
L = [re.sub(r"__CCC_(M128[DI]?)_FROM_BUILTIN\((__lccc_simd128_ps_)",
            r"__CCC_\1_FROM_NATIVE(\2", line) for line in L]
# The migrated wide FP helpers have native result prototypes too. Keep
# unrelated pointer families separate: no width-wide mechanical conversion.
for i, line in enumerate(L):
    for name in NATIVE_256_FP:
        if "__lccc_simd" + name + "(" in line:
            L[i] = re.sub(r"__CCC_(M256D?)_FROM_BUILTIN", r"__CCC_\1_FROM_NATIVE", line)
generated = "\n".join(L) + "\n"
if _CHECK_ONLY:
    current = OUT.read_text() if OUT.exists() else ""
    if current != generated:
        print(
            f"gen_lcccsimd: {OUT} does not match the generator "
            f"(committed {len(current)} bytes, generated {len(generated)})",
            file=sys.stderr,
        )
        sys.exit(1)
    print(f"gen_lcccsimd: {OUT} matches the generator ({len(L)} lines)")
    # Only the repository's own header has recorded tables; `--out` compares
    # a header written somewhere else.
    if OUT == HEADER:
        failing = failing_dependents()
        for table, record, tail in failing:
            print(f"gen_lcccsimd: {table} is recorded from the header and fails its check:", file=sys.stderr)
            for line in tail:
                print(f"    {line}", file=sys.stderr)
            print(f"  if the header is what changed, record it again and review the diff:\n    {record}",
                  file=sys.stderr)
        if failing:
            sys.exit(1)
        checked = sum(1 for _, check, _ in DEPENDENTS if check is not None)
        print(f"gen_lcccsimd: the {checked} tables recorded from it that need no compiler agree with it")
else:
    OUT.write_text(generated)
    print(f"wrote {OUT} ({len(L)} lines)")
    if OUT == HEADER:
        print("recorded from this header; record them again and review each diff:")
        for table, _, record in DEPENDENTS:
            print(f"  {table}\n    {record}")
