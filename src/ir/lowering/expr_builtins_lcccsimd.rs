//! Generic SIMD intrinsic family: `__lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}`.
//!
//! The instruction mnemonic is part of the builtin NAME; this module is the
//! single audit point mapping mnemonic -> (emission class, IntrinsicOp).
//! Headers call these builtins for every intrinsic that must compile to a
//! real instruction (no scalar fallback loops).
//!
//! Emission classes:
//! - Vec128/Vec256/Vec512: vector result in a fresh stack slot (pointer
//!   returned; backend keeps the value in XMM/YMM/ZMM registers).
//! - Scalar: scalar result in a GPR dest (mask compares, movemask, extracts...).
//! - PtrStore: first arg is the destination pointer (masked stores, stores).

use super::lower::Lowerer;
use crate::common::types::{AddressSpace, IrType};
use crate::frontend::parser::ast::{BinOp, Expr};
use crate::frontend::sema::builtins::BuiltinIntrinsic;
use crate::ir::reexports::{Instruction, IntrinsicOp, IrConst, Operand, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LcccSimdClass {
    Vec128,
    Vec256,
    Vec512,
    Scalar,
    PtrStore,
}

/// mnemonic -> (class, IntrinsicOp)
/// Is this operand an EXACT compile-time integer immediate?
///
/// `operand_to_imm_i64` in the x86 backend has a catch-all arm that returns
/// `0` for floats, decimal containers, `I128` and any SSA `Operand::Value`.
/// Accepting one of those as an immediate would silently emit `$0` instead of
/// a diagnostic -- a wrong-code bug with no warning.  GCC 16.2 says "the last
/// argument must be an 8-bit immediate" and Clang 23.1.5 says "must be a
/// constant integer"; this predicate is the exact, target-independent gate.
/// `I128` is admitted ONLY when it fits in `i64`; no truncation is implied.
fn exact_immediate_operand(op: &Operand) -> bool {
    match op {
        Operand::Const(c) => c.to_i128().and_then(|v| i64::try_from(v).ok()).is_some(),
        Operand::Value(_) => false,
    }
}

/// The message for a rejected immediate. A `__lccc_simd*` helper is the
/// lowering of a public wrapper (`_mm_cvtps_ph`, `_cvtss_sh`): the user never
/// wrote its name, so the message leaves it out and reads as GCC 16.2's does
/// ("the last argument must be an 8-bit immediate"). Any other callee is named
/// as the user wrote it.
fn immediate_diagnostic(callee: &str, requirement: &str) -> String {
    if callee.starts_with("__lccc_") {
        format!("the last argument {requirement}")
    } else {
        format!("the last argument to '{callee}' {requirement}")
    }
}

/// How a diagnostic names the intrinsic a call uses, as the subject of its
/// sentence. A `__lccc_simd*` helper is the lowering of a public wrapper the
/// user did not write, so it is "the intrinsic"; any other name is quoted as
/// written. `quote` is the quotation mark the message uses.
fn named_subject(callee: &str, quote: char) -> String {
    if callee.starts_with("__lccc_") {
        "the intrinsic".to_string()
    } else {
        format!("{quote}{callee}{quote}")
    }
}

/// [`named_subject`] with the backticks of the instruction-set messages.
pub(super) fn intrinsic_subject(callee: &str) -> String {
    named_subject(callee, '`')
}

/// [`named_subject`] with the single quotes of the availability messages.
pub(super) fn quoted_subject(callee: &str) -> String {
    named_subject(callee, '\'')
}

/// Width in bits of the immediate of a generic helper: the constant has to
/// be in `0..1 << bits`, as GCC 16.2 and Clang 23.1.5 require of it.
///
/// Every row is measured: the public intrinsic over the helper was given
/// 0, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 63, 64, 127, 128, 255, 256 and -1
/// under GCC 16.2, and the width is the one of the largest constant it
/// took. (Its message is no guide: `_mm512_extracti32x8_epi32(v, 2)` is
/// refused with "must be an 8-bit immediate", and `_mm256_permute_pd`,
/// whose message says "4-bit", takes 255.) `scripts/x86_intrinsic_values.py`
/// asks the same question of every intrinsic on every run.
///
/// The generic path only checked that the value was an exact integer.
/// Where the instruction ignores the bits it has no use for, a constant
/// out of range compiled to the masked one (`_mm_blend_ps(a, b, 16)` was
/// `blendps $0`, `_mm512_cmp_epi32_mask(a, b, 8)` the predicate 0): a
/// program GCC and Clang refuse ran here, on a selector nobody wrote.
/// Where it does not, the constant went to the assembler, which stopped
/// with "operand type mismatch for `vblendps'" and no line of the program.
///
/// `None`: the helper takes any `int`; see `immediate_is_low_byte` and
/// `count_may_be_runtime`, which between them are the rest of the helpers
/// with an immediate.
fn immediate_bits(mnemonic: &str) -> Option<u32> {
    match mnemonic {
        // One half of two.
        "vinsertf128"
        | "vinsertf128ps"
        | "vinsertf128pd"
        | "vextractf128"
        | "vextractf128ps"
        | "vextractf128pd"
        | "vextracti32x8_512"
        | "vextracti64x4_512"
        | "vextracti64x4_maskz512"
        | "vinserti32x8_512"
        | "vinserti64x4_512" => Some(1),
        // VCVTPS2PH rounding control: the whole imm8 (bits 1:0 mode, bit 2
        // selects MXCSR.RC, bit 3 suppresses the precision exception).
        "cvtps2ph128" | "vcvtps2ph256" => Some(8),
        // One lane of four, one float of four, a blend of two doubles.
        "blendpd128"
        | "extractps128"
        | "vextracti32x4_512"
        | "vextracti32x4_maskz512"
        | "vextracti64x2_512"
        | "vextracti64x2_maskz512"
        | "vinserti32x4_512"
        | "vinserti32x4_maskz512"
        | "vinserti64x2_512"
        | "vinserti64x2_maskz512" => Some(2),
        // One of the eight integer predicates.
        _ if is_integer_compare(mnemonic) => Some(3),
        // A blend of four lanes; a rounding mode with its exception bit.
        "blendps128" | "roundpd128" | "roundps128" | "vblendpd256" | "vroundpd256"
        | "vroundps256" => Some(4),
        // One of the 32 floating-point predicates.
        "cmpps128" | "cmppd128" | "vcmpps256" | "vcmppd256" | "vcmpps512" | "vcmppd512" => Some(5),
        // The byte the instruction encodes.
        "dppd128" | "dpps128" | "insertps128" | "vblendps256" | "vdpps256" | "vpalignr512"
        | "valignq512" | "valignd512" | "vpblendd128" | "vpblendd256" | "vpclmulqdq512"
        | "vperm2f128" | "vperm2f128ps" | "vperm2f128pd" | "vpermilpd256" | "vpermilps128"
        | "vpermilps256" | "vpshufd512" | "vpshufhw512" | "vpshuflw512" => Some(8),
        _ => None,
    }
}

/// `vpcmp{b,w,d,q}` and `vpcmpu{b,w,d,q}` at the three vector widths: the
/// compares into a mask register, whose predicate is three bits.
fn is_integer_compare(mnemonic: &str) -> bool {
    mnemonic.strip_prefix("vpcmp").is_some_and(|rest| {
        let rest = rest.strip_prefix('u').unwrap_or(rest);
        let mut chars = rest.chars();
        matches!(chars.next(), Some('b' | 'w' | 'd' | 'q'))
            && matches!(chars.as_str(), "128" | "256" | "512")
    })
}

/// `true` when `op` is a constant that fits the `bits`-wide immediate `mnemonic`
/// requires, or when that mnemonic has no width contract. A runtime value is
/// refused earlier by `exact_immediate_operand`, so only constants reach here.
fn immediate_in_range(mnemonic: &str, op: &Operand) -> bool {
    let Some(bits) = immediate_bits(mnemonic) else {
        return true;
    };
    match op {
        Operand::Const(c) => c
            .to_i128()
            .is_some_and(|v| (0..(1i128 << bits)).contains(&v)),
        Operand::Value(_) => false,
    }
}

/// May the "immediate" of this helper be a value of the running program?
///
/// The 512-bit element shifts by a count: GCC 16.2 declares the count
/// `unsigned int` and, for one that is no constant, puts it in an XMM
/// register (`vmovd %edi, %xmm1; vpslld %xmm1, %zmm0, %zmm0`). The
/// instruction saturates either way: a count past the lane clears the lane
/// (or fills it with the sign).
fn count_may_be_runtime(mnemonic: &str) -> bool {
    matches!(
        mnemonic,
        "vpsllw512"
            | "vpslld512"
            | "vpsllq512"
            | "vpsrlw512"
            | "vpsrld512"
            | "vpsrlq512"
            | "vpsraw512"
            | "vpsrad512"
            | "vpsraq512"
    )
}

/// Does the instruction take the low eight bits of whatever constant the
/// call names?
///
/// GCC 16.2 refuses a constant past the byte for most immediates ("the last
/// argument must be an 8-bit immediate") and takes any `int` for these:
/// `_mm_shuffle_ps(a, b, 256)` is `shufps $0`, `_mm512_ternarylogic_epi32`
/// with 0x1e4 is the function 0xe4. The constant went to the assembler as
/// it stood, which refused it ("operand type mismatch for `vshufps'").
fn immediate_is_low_byte(mnemonic: &str) -> bool {
    matches!(
        mnemonic,
        "shufps128" | "shufpd128" | "vshufps256" | "vshufpd256"
    ) || mnemonic.starts_with("vpternlog")
}

/// `op` as the instruction encodes it: the low byte of a constant where
/// `immediate_is_low_byte`, `op` itself otherwise.  VALIGNQ/VALIGND are
/// canonicalised to the bits the instruction COUNTS (3/4): SDM Vol. 2B has
/// `imm8[2:0]`/`imm8[3:0]` as the shift count and the upper bits are
/// ignored, and runtime comparison against GCC 16.2 across all 256
/// immediates (tests/regression/pr1238_align_blend.c, plus the epi32
/// key-immediate oracle) confirms identical values.  Masking is therefore
/// semantics-preserving, and it gives switch cases that differ only in the
/// ignored bits byte-identical bodies so they can share one tail - the
/// 128-case alignment switch becomes 8 distinct `valignq` results the way
/// Clang folds it, instead of 128 copies of near-identical code.
fn low_byte_immediate(mnemonic: &str, op: Operand) -> Operand {
    let mask = if immediate_is_low_byte(mnemonic) {
        Some(0xffi64)
    } else {
        match mnemonic {
            "valignq512" => Some(0x7),
            "valignd512" => Some(0xf),
            _ => None,
        }
    };
    match &op {
        Operand::Const(constant) => match mask.and_then(|m| constant.to_i64().map(|v| v & m)) {
            Some(value) => Operand::Const(IrConst::I64(value)),
            None => op,
        },
        _ => op,
    }
}

/// Does this compare ask for a predicate only the VEX encoding has?
///
/// `cmpps`/`cmppd` encode the predicate in three bits: EQ, LT, LE, UNORD,
/// NEQ, NLT, NLE, ORD. The other 24 (`_CMP_EQ_UQ` = 8 to `_CMP_TRUE_US` =
/// 31) exist in `vcmpps`/`vcmppd` only, so `_mm_cmp_pd(a, b, 13)` needs AVX
/// although its operands are 128 bits wide. GCC 16.2: "'__builtin_ia32_cmppd'
/// needs isa option -mavx"; Clang 23.1.5: "needs target feature avx". The
/// legacy encoding ignores the upper bits, so without this rule predicate
/// 13 (GE, ordered) compiled to 5 (NLT, unordered): the opposite answer for
/// a NaN.
fn compare_predicate_needs_avx(mnemonic: &str, op: &Operand) -> bool {
    matches!(mnemonic, "cmpps128" | "cmppd128")
        && matches!(op, Operand::Const(c) if c.to_i128().is_some_and(|v| v > 7))
}

pub(crate) fn lccc_simd_lookup(
    mnemonic: &str,
) -> Option<(LcccSimdClass, IntrinsicOp, bool, usize)> {
    use IntrinsicOp::*;
    use LcccSimdClass::*;
    // (class, op, has_imm, nargs): nargs = real operands after the leading
    // dummy/imm argument. The immediate (if any) arrives as the FIRST call
    // argument; lowering re-appends it as the LAST intrinsic operand so all
    // emitters use a uniform "imm = args.last()" rule.
    let b = |c, o| Some((c, o, false, 2usize));
    let u = |c, o| Some((c, o, false, 1usize));
    let ui = |c, o| Some((c, o, true, 1usize));
    let t = |c, o| Some((c, o, true, 2usize));
    let t3 = |c, o| Some((c, o, true, 3usize));
    let s2 = |c, o| Some((c, o, true, 2usize));
    let s1 = |c, o| Some((c, o, false, 1usize));
    let s1i = |c, o| Some((c, o, true, 1usize));
    let m2 = |c, o| Some((c, o, false, 2usize));
    let m4 = |c, o| Some((c, o, false, 4usize));
    let m3 = |c, o| Some((c, o, false, 3usize));
    let m3i = |c, o| Some((c, o, true, 3usize));
    let m2i = |c, o| Some((c, o, true, 2usize));
    let ps = |c, o| Some((c, o, false, 2usize));
    let ps3 = |c, o| Some((c, o, false, 3usize));
    match mnemonic {
        // ---- 512-bit packed integer binary ----
        "vpaddb512" => b(Vec512, Paddb512),
        "vpaddw512" => b(Vec512, Paddw512),
        "vpaddd512" => b(Vec512, Paddd512),
        "vpaddq512" => b(Vec512, Paddq512),
        "vpsubb512" => b(Vec512, Psubb512),
        "vpsubw512" => b(Vec512, Psubw512),
        "vpsubd512" => b(Vec512, Psubd512),
        "vpsubq512" => b(Vec512, Psubq512),
        "vpaddsb512" => b(Vec512, Paddsb512),
        "vpaddsw512" => b(Vec512, Paddsw512),
        "vpaddusb512" => b(Vec512, Paddusb512),
        "vpaddusw512" => b(Vec512, Paddusw512),
        "vpsubsb512" => b(Vec512, Psubsb512),
        "vpsubsw512" => b(Vec512, Psubsw512),
        "vpsubusb512" => b(Vec512, Psubusb512),
        "vpsubusw512" => b(Vec512, Psubusw512),
        "vpavgb512" => b(Vec512, Pavgb512),
        "vpavgw512" => b(Vec512, Pavgw512),
        "vpmaxub512" => b(Vec512, Pmaxub512),
        "vpminub512" => b(Vec512, Pminub512),
        "vpmaxuw512" => b(Vec512, Pmaxuw512),
        "vpminuw512" => b(Vec512, Pminuw512),
        "vpmaxsb512" => b(Vec512, Pmaxsb512),
        "vpminsb512" => b(Vec512, Pminsb512),
        "vpmaxsw512" => b(Vec512, Pmaxsw512),
        "vpminsw512" => b(Vec512, Pminsw512),
        "vpmaxsd512" => b(Vec512, Pmaxsd512),
        "vpminsd512" => b(Vec512, Pminsd512),
        "vpmaxud512" => b(Vec512, Pmaxud512),
        "vpminud512" => b(Vec512, Pminud512),
        "vpmaxsq512" => b(Vec512, Pmaxsq512),
        "vpminsq512" => b(Vec512, Pminsq512),
        "vpmaxuq512" => b(Vec512, Pmaxuq512),
        "vpminuq512" => b(Vec512, Pminuq512),
        "vpcmpeqd512" => b(Vec512, Pcmpeqd512),
        "vpcmpeqq512" => b(Vec512, Pcmpeqq512),
        "vpcmpgtb512" => b(Vec512, Pcmpgtb512),
        "vpcmpgtw512" => b(Vec512, Pcmpgtw512),
        "vpcmpgtd512" => b(Vec512, Pcmpgtd512),
        "vpcmpgtq512" => b(Vec512, Pcmpgtq512),
        "vpsadbw512" => b(Vec512, Psadbw512),
        "vpmaddubsw512" => b(Vec512, Pmaddubsw512),
        "vpmaddwd512" => b(Vec512, Pmaddwd512),
        "vpmullw512" => b(Vec512, Pmullw512),
        "vpmulhw512" => b(Vec512, Pmulhw512),
        "vpmulhuw512" => b(Vec512, Pmulhuw512),
        "vpmulld512" => b(Vec512, Pmulld512),
        "vpmuludq512" => b(Vec512, Pmuludq512),
        "vpxorq512" => b(Vec512, Pxor512),
        "vpxord512" => b(Vec512, Pxor512),
        "vporq512" => b(Vec512, Por512),
        "vpord512" => b(Vec512, Por512),
        "vpandq512" => b(Vec512, Pand512),
        "vpandd512" => b(Vec512, Pand512),
        "vpandnq512" => b(Vec512, Pandn512),
        "vpandnd512" => b(Vec512, Pandn512),
        "vpshufb512" => b(Vec512, Pshufb512),
        "vpabsb512" => u(Vec512, Pabsb512),
        "vpabsw512" => u(Vec512, Pabsw512),
        "vpabsd512" => u(Vec512, Pabsd512),
        "vpabsq512" => u(Vec512, Pabsq512),
        "vpunpcklbw512" => b(Vec512, Punpcklbw512),
        "vpunpcklwd512" => b(Vec512, Punpcklwd512),
        "vpunpckldq512" => b(Vec512, Punpckldq512),
        "vpunpcklqdq512" => b(Vec512, Punpcklqdq512),
        "vpunpckhbw512" => b(Vec512, Punpckhbw512),
        "vpunpckhwd512" => b(Vec512, Punpckhwd512),
        "vpunpckhdq512" => b(Vec512, Punpckhdq512),
        "vpunpckhqdq512" => b(Vec512, Punpckhqdq512),
        "vpacksswb512" => b(Vec512, Packsswb512),
        "vpackuswb512" => b(Vec512, Packuswb512),
        "vpackssdw512" => b(Vec512, Packssdw512),
        "vpackusdw512" => b(Vec512, Packusdw512),
        // ---- shifts/shuffles with immediate ----
        "vpsllw512" => ui(Vec512, Psllwi512),
        "vpsrlw512" => ui(Vec512, Psrlwi512),
        "vpsraw512" => ui(Vec512, Psrawi512),
        "vpslld512" => ui(Vec512, Psllidi512),
        "vpsrld512" => ui(Vec512, Psrlidi512),
        "vpsrad512" => ui(Vec512, Psradi512),
        "vpsllq512" => ui(Vec512, Psllqi512),
        "vpsrlq512" => ui(Vec512, Psrlqi512),
        "vpsraq512" => ui(Vec512, Psraqi512),
        "vpshufd512" => ui(Vec512, Pshufd512),
        "vpshuflw512" => ui(Vec512, Pshuflw512),
        "vpshufhw512" => ui(Vec512, Pshufhw512),
        "vpalignr512" => t(Vec512, Palignr512),
        "valignq512" => t(Vec512, Valignq512),
        "valignd512" => t(Vec512, Valignd512),
        "vpclmulqdq512" => t(Vec512, Vpclmulqdq512),
        // ---- sign/zero extension (unary, LL from dest) ----
        "vpmovzxbw512" => u(Vec512, Pmovzxbw512),
        "vpmovzxbd512" => u(Vec512, Pmovzxbd512),
        "vpmovzxbq512" => u(Vec512, Pmovzxbq512),
        "vpmovzxwd512" => u(Vec512, Pmovzxwd512),
        "vpmovzxwq512" => u(Vec512, Pmovzxwq512),
        "vpmovzxdq512" => u(Vec512, Pmovzxdq512),
        "vpmovsxbw512" => u(Vec512, Pmovsxbw512),
        "vpmovsxbd512" => u(Vec512, Pmovsxbd512),
        "vpmovsxbq512" => u(Vec512, Pmovsxbq512),
        "vpmovsxwd512" => u(Vec512, Pmovsxwd512),
        "vpmovsxwq512" => u(Vec512, Pmovsxwq512),
        "vpmovsxdq512" => u(Vec512, Pmovsxdq512),
        // ---- popcount ----
        "vpopcntb512" => u(Vec512, Popcntb512),
        "vpopcntw512" => u(Vec512, Popcntw512),
        "vpopcntd512" => u(Vec512, Popcntd512),
        "vpopcntq512" => u(Vec512, Popcntq512),
        // ---- ternary logic ----
        "vpternlogd512" => t3(Vec512, TernaryLogic512),
        "vpternlogq512" => t3(Vec512, TernaryLogic512),
        "vpternlogd256" => t3(Vec256, TernaryLogic256),
        "vpternlogq256" => t3(Vec256, TernaryLogic256),
        "vpternlogd128" => t3(Vec128, TernaryLogic128),
        "vpternlogq128" => t3(Vec128, TernaryLogic128),
        // ---- insert/extract ----
        "vinserti32x4_512" => t(Vec512, InsertI32x4),
        "vinserti64x2_512" => t(Vec512, InsertI64x2),
        "vinserti32x8_512" => t(Vec512, InsertI32x8),
        "vinserti64x4_512" => t(Vec512, InsertI64x4),
        "vextracti32x4_512" => ui(Vec128, ExtractI32x4),
        "vextracti64x2_512" => ui(Vec128, ExtractI64x2),
        "vextracti32x8_512" => ui(Vec256, ExtractI32x8),
        "vextracti64x4_512" => ui(Vec256, ExtractI64x4),
        // ---- permutes ----
        "vpermd512" => b(Vec512, PermutexvarEp32),
        "vpermps512" => b(Vec512, PermutexvarEp32),
        "vpermq_var512" => b(Vec512, PermutexvarEp64),
        "vpermi2d512" => b(Vec512, PermutexvarEp32),
        // ---- broadcast ----
        "vbroadcasti32x4_512" => u(Vec512, BroadcastI32x4),
        "vbroadcasti64x2_512" => u(Vec512, BroadcastI64x2),
        "vbroadcasti32x8_512" => u(Vec512, BroadcastI32x8),
        "vbroadcasti64x4_512" => u(Vec512, BroadcastI64x4),
        "vpbroadcastb512" => u(Vec512, SetEpi8_512),
        "vpbroadcastw512" => u(Vec512, SetEpi16_512),
        "vpbroadcastd512" => u(Vec512, SetEpi32_512),
        "vpbroadcastq512" => u(Vec512, SetEpi64x512),
        // ---- casts ----
        "vzextsi128_512" => u(Vec512, Zext128to512),
        "vcastsi512_256" => u(Vec256, Cast512to256),
        "vcastsi256_512" => u(Vec512, Cast256to512),
        "vcastsi128_512" => u(Vec512, Cast128to512),
        // ---- loads/stores ----
        "vmovdqu64_load" => u(Vec512, Loadu512),
        "vmovdqu64_store" => ps(PtrStore, Storeu512),
        // ---- mask compares (scalar mask in GPR) ----
        "vpcmpub512" => s2(Scalar, CmpeqEpu8Mask512),
        "vpcmpb512" => s2(Scalar, CmpEpi8Mask512),
        "vpcmpuw512" => s2(Scalar, CmpeqEpu16Mask512),
        "vpcmpw512" => s2(Scalar, CmpEpi16Mask512),
        "vpcmpud512" => s2(Scalar, CmpeqEpu32Mask512),
        "vpcmpd512" => s2(Scalar, CmpEpi32Mask512),
        "vpcmpuq512" => s2(Scalar, CmpeqEpu64Mask512),
        "vpcmpq512" => s2(Scalar, CmpEpi64Mask512),
        "vpcmpub256" => s2(Scalar, CmpeqEpu8Mask256),
        "vpcmpb256" => s2(Scalar, CmpEpi8Mask256),
        "vpcmpub128" => s2(Scalar, CmpeqEpu8Mask128),
        "vpcmpb128" => s2(Scalar, CmpEpi8Mask128),
        // AVX-512VL 128/256-bit word/dword/qword mask compares.  The IR ops,
        // the x86 emitter and `simd_mask_facts::mask_compare_shape` already
        // implemented every one of these; only the builtin dispatch was
        // missing, so 26 GCC 16.2 public names were unreachable and their
        // constant-image folds could never fire from C.  The `cmpeq_*` and
        // `cmp_*` public spellings share ONE mnemonic: the predicate reaches
        // the emitter as `args[2]` through the leading `long` immediate.
        "vpcmpuw256" => s2(Scalar, CmpEpu16Mask256),
        "vpcmpw256" => s2(Scalar, CmpEpi16Mask256),
        "vpcmpud256" => s2(Scalar, CmpEpu32Mask256),
        "vpcmpd256" => s2(Scalar, CmpEpi32Mask256),
        "vpcmpuq256" => s2(Scalar, CmpEpu64Mask256),
        "vpcmpq256" => s2(Scalar, CmpEpi64Mask256),
        "vpcmpuw128" => s2(Scalar, CmpEpu16Mask128),
        "vpcmpw128" => s2(Scalar, CmpEpi16Mask128),
        "vpcmpud128" => s2(Scalar, CmpEpu32Mask128),
        "vpcmpd128" => s2(Scalar, CmpEpi32Mask128),
        "vpcmpuq128" => s2(Scalar, CmpEpu64Mask128),
        "vpcmpq128" => s2(Scalar, CmpEpi64Mask128),
        // ---- masked loads/stores ----
        "vmovdqu8_maskz_load512" => m2(Vec512, MaskzLoaduEpi8_512),
        "vmovdqu8_maskz_load256" => m2(Vec256, MaskzLoaduEpi8_256),
        "vmovdqu8_maskz_load128" => m2(Vec128, MaskzLoaduEpi8_128),
        "vmovdqu8_mask_load512" => m3(Vec512, MaskLoaduEpi8_512),
        "vmovdqu8_mask_load256" => m3(Vec256, MaskLoaduEpi8_256),
        "vmovdqu8_mask_load128" => m3(Vec128, MaskLoaduEpi8_128),
        "vmovdqu8_mask_store512" => ps3(PtrStore, MaskStoreuEpi8_512),
        "vmovdqu8_mask_store256" => ps3(PtrStore, MaskStoreuEpi8_256),
        "vmovdqu8_mask_store128" => ps3(PtrStore, MaskStoreuEpi8_128),
        // ---- masked arithmetic ----
        "vpmaddubsw_maskz512" => m3(Vec512, MaskzMaddubsEpi16_512),
        "vpbroadcastw_maskz512" => m2(Vec512, MaskzSet1Epi16_512),
        "vpbroadcastd_maskz512" => m2(Vec512, MaskzSet1Epi32_512),
        "vpbroadcastq_maskz512" => m2(Vec512, MaskzSet1Epi64x512),
        "vinserti64x2_maskz512" => m3i(Vec512, MaskzInsertI64x2),
        "vinserti32x4_maskz512" => m3i(Vec512, MaskzInsertI32x4),
        "vextracti32x4_maskz512" => m2i(Vec128, MaskzExtractI32x4),
        "vextracti64x4_maskz512" => m2i(Vec256, MaskzExtractI64x4),
        "vextracti64x2_maskz512" => m2i(Vec128, MaskzExtractI64x2),
        // Arity must match the x86 emitter and `masked_form`: zeroing
        // reads [mask, a, b] (3), merge reads [mask, src, a, b] (4).
        // The merged tree declared m2/m3, so these two builtins produced
        // short argument lists that no emitter could consume. They were
        // unreachable from C only because no header prototype existed;
        // stage 5 adds the prototypes and fixes the arity together.
        "vpshufb_maskz128" => m3(Vec128, MaskzShuffleEpi8_128),
        "vpshufb_mask128" => m4(Vec128, MaskShuffleEpi8_128),
        "vreduce_add_epu32_512" => s1(Scalar, ReduceAddEpu32_512),
        "vreduce_add_epu64_512" => s1(Scalar, ReduceAddEpu64_512),
        // ---- AVX-VNNI 512 ----
        "vpdpbusd512" => m3(Vec512, Vpdpbusd512),
        "vpdpbusds512" => m3(Vec512, Vpdpbusds512),
        // ---- 512-bit FP ----
        "vaddps512" => b(Vec512, AddPs512),
        "vsubps512" => b(Vec512, SubPs512),
        "vmulps512" => b(Vec512, MulPs512),
        "vdivps512" => b(Vec512, DivPs512),
        "vminps512" => b(Vec512, MinPs512),
        "vmaxps512" => b(Vec512, MaxPs512),
        "vaddpd512" => b(Vec512, AddPd512),
        "vsubpd512" => b(Vec512, SubPd512),
        "vmulpd512" => b(Vec512, MulPd512),
        "vdivpd512" => b(Vec512, DivPd512),
        "vminpd512" => b(Vec512, MinPd512),
        "vmaxpd512" => b(Vec512, MaxPd512),
        "vsqrtps512" => u(Vec512, SqrtPs512),
        "vsqrtpd512" => u(Vec512, SqrtPd512),
        "vcmpps512" => s2(Scalar, CmpPs512),
        "vcmppd512" => s2(Scalar, CmpPd512),
        "vcvtps2pd512" => u(Vec512, CvtPs2Pd512),
        "vcvtpd2ps512" => u(Vec256, CvtPd2Ps512),
        "vcvtdq2ps512" => u(Vec512, CvtEp32_2Ps512),
        "vcvtps2dq512" => u(Vec512, CvtPs2Ep32_512),
        "vcvttps2dq512" => u(Vec512, CvttPs2Ep32_512),
        "vcvtdq2pd512" => u(Vec512, CvtEp32_2Pd512),
        "vcvtpd2dq512" => u(Vec256, CvtPd2Ep32_512),
        "vcvttpd2dq512" => u(Vec256, CvttPd2Ep32_512),
        "vfmadd132ps512" => m3(Vec512, FmaPs132v512),
        "vfmadd213ps512" => m3(Vec512, FmaPs213v512),
        "vfmadd231ps512" => m3(Vec512, FmaPs231v512),
        "vfmadd132pd512" => m3(Vec512, FmaPd132v512),
        "vfmadd213pd512" => m3(Vec512, FmaPd213v512),
        "vfmadd231pd512" => m3(Vec512, FmaPd231v512),
        "vfmsub132ps512" => m3(Vec512, FmsubPs132v512),
        "vfnmadd132ps512" => m3(Vec512, FnmaddPs132v512),
        "vfnmsub132ps512" => m3(Vec512, FnmsubPs132v512),
        "vfmaddsub132ps512" => m3(Vec512, FmaddsubPs132v512),
        "vfmsubadd132ps512" => m3(Vec512, FmsubaddPs132v512),
        "vfmsub132pd512" => m3(Vec512, FmsubPd132v512),
        "vfnmadd132pd512" => m3(Vec512, FnmaddPd132v512),
        "vfnmsub132pd512" => m3(Vec512, FnmsubPd132v512),
        "vfmaddsub132pd512" => m3(Vec512, FmaddsubPd132v512),
        "vfmsubadd132pd512" => m3(Vec512, FmsubaddPd132v512),
        // ---- 128-bit FP (SSE) ----
        "divps128" => b(Vec128, DivPs128),
        "minps128" => b(Vec128, MinPs128),
        "maxps128" => b(Vec128, MaxPs128),
        "sqrtps128" => u(Vec128, SqrtPs128),
        "rcpps128" => u(Vec128, RcpPs128),
        "rsqrtps128" => u(Vec128, RsqrtPs128),
        "andps128" => b(Vec128, AndPs128),
        "andnps128" => b(Vec128, AndnPs128),
        "orps128" => b(Vec128, OrPs128),
        "xorps128" => b(Vec128, XorPs128),
        "addss128" => b(Vec128, AddSs128),
        "subss128" => b(Vec128, SubSs128),
        "mulss128" => b(Vec128, MulSs128),
        "divss128" => b(Vec128, DivSs128),
        "minss128" => b(Vec128, MinSs128),
        "maxss128" => b(Vec128, MaxSs128),
        "sqrtss128" => u(Vec128, SqrtSs128),
        "rcpss128" => u(Vec128, RcpSs128),
        "rsqrtss128" => u(Vec128, RsqrtSs128),
        "cmpps128" => s2(Vec128, CmpPs128),
        "shufps128" => s2(Vec128, ShufPs128),
        "unpcklps128" => b(Vec128, UnpcklPs128),
        "unpckhps128" => b(Vec128, UnpckhPs128),
        "movmskps128" => s1(Scalar, MovemaskPs128),
        // Portable 16-byte sign-bit extraction.  `Pmovmskb128` is one of the
        // few vector instructions with a REAL lowering on all four backends
        // (x86-64 `pmovmskb`, i686 `pmovmskb`, AArch64 NEON reduction,
        // RISC-V software reduction), so it is exposed on every target by
        // `portable_simd_op`.  On x86 it is still SSE2-gated like its
        // siblings; on AArch64/RISC-V it is a target-neutral LCCC helper
        // with exactly defined semantics (bit i = sign bit of byte i).
        "pmovmskb128" => s1(Scalar, Pmovmskb128),
        "cvtps2dq128" => u(Vec128, CvtPs2Ep32_128),
        "cvtdq2ps128" => u(Vec128, CvtEp32ToPs128),
        "cvtph2ps128" => u(Vec128, CvtPh2Ps128),
        "cvtps2ph128" => ui(Vec128, CvtPs2Ph128),
        "cvttps2dq128" => u(Vec128, CvttPs2Ep32_128),
        "cvtps2pd128" => u(Vec128, CvtPs2Pd128),
        "cvtpd2ps128" => u(Vec128, CvtPd2Ps128),
        "divpd128" => b(Vec128, DivPd128),
        "minpd128" => b(Vec128, MinPd128),
        "maxpd128" => b(Vec128, MaxPd128),
        "sqrtpd128" => u(Vec128, SqrtPd128),
        "andpd128" => b(Vec128, AndPd128),
        "andnpd128" => b(Vec128, AndnPd128),
        "orpd128" => b(Vec128, OrPd128),
        "xorpd128" => b(Vec128, XorPd128),
        "addsd128" => b(Vec128, AddSd128),
        "subsd128" => b(Vec128, SubSd128),
        "mulsd128" => b(Vec128, MulSd128),
        "divsd128" => b(Vec128, DivSd128),
        "minsd128" => b(Vec128, MinSd128),
        "maxsd128" => b(Vec128, MaxSd128),
        "sqrtsd128" => b(Vec128, SqrtSd128),
        "cmppd128" => s2(Vec128, CmpPd128),
        "shufpd128" => s2(Vec128, ShufPd128),
        "unpcklpd128" => b(Vec128, UnpcklPd128),
        "unpckhpd128" => b(Vec128, UnpckhPd128),
        "movmskpd128" => s1(Scalar, MovemaskPd128),
        "cvtpd2dq128" => u(Vec128, CvtPd2Ep32_128),
        "cvtdq2pd128" => u(Vec128, CvtEp32ToPd128),
        "cvttpd2dq128" => u(Vec128, CvttPd2Ep32_128),
        "movss128" => b(Vec128, Movss128),
        "movsd128" => b(Vec128, Movsd128),
        "cvtsi2ss128" => b(Vec128, CvtSi2Ss128),
        "cvtsi2sd128" => b(Vec128, CvtSi2Sd128),
        "cvtsi2ss64_128" => b(Vec128, CvtSi2Ss64_128),
        "cvtsi2sd64_128" => b(Vec128, CvtSi2Sd64_128),
        "cvtss2si128" => s1(Scalar, CvtSs2Si128),
        "cvtsd2si128" => s1(Scalar, CvtSd2Si128),
        "cvttss2si128" => s1(Scalar, CvttSs2Si128),
        "cvttsd2si128" => s1(Scalar, CvttSd2Si128),
        "cvtss2sd128" => b(Vec128, CvtSs2Sd128),
        "cvtsd2ss128" => b(Vec128, CvtSd2Ss128),
        "haddps128" => b(Vec128, HaddPs128),
        "hsubps128" => b(Vec128, HsubPs128),
        "addsubps128" => b(Vec128, AddsubPs128),
        "haddpd128" => b(Vec128, HaddPd128),
        "hsubpd128" => b(Vec128, HsubPd128),
        "addsubpd128" => b(Vec128, AddsubPd128),
        "movddup128" => u(Vec128, Movddup128),
        "movsldup128" => u(Vec128, Movsldup128),
        "movshdup128" => u(Vec128, Movshdup128),
        "roundps128" => ui(Vec128, RoundPs128),
        "roundpd128" => ui(Vec128, RoundPd128),
        "blendps128" => s2(Vec128, BlendPs128),
        "blendpd128" => s2(Vec128, BlendPd128),
        "blendvps128" => m3(Vec128, BlendvPs128),
        "blendvpd128" => m3(Vec128, BlendvPd128),
        "dpps128" => s2(Vec128, DpPs128),
        "dppd128" => s2(Vec128, DpPd128),
        "insertps128" => s2(Vec128, InsertPs128),
        "extractps128" => s1i(Scalar, ExtractPs128),
        "vpermilps128" => ui(Vec128, VpermilPs128),
        "fmadd132ps128" => m3(Vec128, FmaPs132),
        "fmadd213ps128" => m3(Vec128, FmaPs213),
        "fmadd231ps128" => m3(Vec128, FmaPs231),
        "fmadd132pd128" => m3(Vec128, FmaPd132),
        "fmadd213pd128" => m3(Vec128, FmaPd213),
        "fmadd231pd128" => m3(Vec128, FmaPd231),
        "fmsub132ps128" => m3(Vec128, FmsubPs132),
        "fnmadd132ps128" => m3(Vec128, FnmaddPs132),
        "fnmsub132ps128" => m3(Vec128, FnmsubPs132),
        "fmaddsub132ps128" => m3(Vec128, FmaddsubPs132),
        "fmsubadd132ps128" => m3(Vec128, FmsubaddPs132),
        "fmsub132pd128" => m3(Vec128, FmsubPd132),
        "fnmadd132pd128" => m3(Vec128, FnmaddPd132),
        "fnmsub132pd128" => m3(Vec128, FnmsubPd132),
        "fmaddsub132pd128" => m3(Vec128, FmaddsubPd132),
        "fmsubadd132pd128" => m3(Vec128, FmsubaddPd132),
        "fmadd132ss128" => m3(Vec128, FmaSs),
        "fmadd132sd128" => m3(Vec128, FmaSd),
        "fmsub132ss128" => m3(Vec128, FmsubSs),
        "fmsub132sd128" => m3(Vec128, FmsubSd),
        "fnmadd132ss128" => m3(Vec128, FnmaddSs),
        "fnmadd132sd128" => m3(Vec128, FnmaddSd),
        "fnmsub132ss128" => m3(Vec128, FnmsubSs),
        "fnmsub132sd128" => m3(Vec128, FnmsubSd),
        // ---- 256-bit FP (AVX) ----
        "vdivps256" => b(Vec256, DivPs256),
        "vminps256" => b(Vec256, MinPs256),
        "vmaxps256" => b(Vec256, MaxPs256),
        "vsqrtps256" => u(Vec256, SqrtPs256),
        "vcmpps256" => s2(Vec256, CmpPs256),
        "vshufps256" => s2(Vec256, ShufPs256),
        "vunpcklps256" => b(Vec256, UnpcklPs256),
        "vunpckhps256" => b(Vec256, UnpckhPs256),
        "vmovmskps256" => s1(Scalar, MovemaskPs256),
        "vcvtps2dq256" => u(Vec256, CvtPs2Ep32_256),
        "vcvtdq2ps256" => u(Vec256, CvtEp32ToPs256),
        "vcvtph2ps256" => u(Vec256, CvtPh2Ps256),
        "vcvtps2ph256" => ui(Vec128, CvtPs2Ph256),
        "vcvttps2dq256" => u(Vec256, CvttPs2Ep32_256),
        "vcvtps2pd256" => u(Vec256, CvtPs2Pd256),
        "vcvtpd2ps256" => u(Vec128, CvtPd2Ps256),
        "vdivpd256" => b(Vec256, DivPd256),
        "vminpd256" => b(Vec256, MinPd256),
        "vmaxpd256" => b(Vec256, MaxPd256),
        "vsqrtpd256" => u(Vec256, SqrtPd256),
        "vcmppd256" => s2(Vec256, CmpPd256),
        "vshufpd256" => s2(Vec256, ShufPd256),
        "vunpcklpd256" => b(Vec256, UnpcklPd256),
        "vunpckhpd256" => b(Vec256, UnpckhPd256),
        "vmovmskpd256" => s1(Scalar, MovemaskPd256),
        "vcvtpd2dq256" => u(Vec128, CvtPd2Ep32_256),
        "vcvtdq2pd256" => u(Vec256, CvtEp32ToPd256),
        "vcvttpd2dq256" => u(Vec128, CvttPd2Ep32_256),
        "vpermilpd256" => ui(Vec256, VpermilPd256),
        "vpermilps256" => ui(Vec256, VpermilPs256),
        "vpermilvarps256" => b(Vec256, VpermilvarPs256),
        "vpermilvarpd256" => b(Vec256, VpermilvarPd256),
        "vperm2f128" | "vperm2f128ps" | "vperm2f128pd" => s2(Vec256, Vperm2f128),
        "vinsertf128" | "vinsertf128ps" | "vinsertf128pd" => s2(Vec256, Vinsertf128),
        "vextractf128" | "vextractf128ps" | "vextractf128pd" => ui(Vec128, Vextractf128),
        "vbroadcastss" => u(Vec256, Vbroadcastss),
        "vbroadcastsd" => u(Vec256, Vbroadcastsd),
        "vtestps256" => b(Scalar, TestzPs256),
        "vroundps256" => ui(Vec256, RoundPs256),
        "vroundpd256" => ui(Vec256, RoundPd256),
        "vblendps256" => s2(Vec256, BlendPs256),
        // VPBLENDD: same lane select as VBLENDPS on the 32-bit lanes; the
        // permission is AVX2 (see `legacy_simd_feature`), not AVX.
        "vpblendd256" => s2(Vec256, BlendPs256),
        "vpblendd128" => s2(Vec128, BlendPs128),
        "vblendpd256" => s2(Vec256, BlendPd256),
        "vblendvps256" => m3(Vec256, BlendvPs256),
        "vblendvpd256" => m3(Vec256, BlendvPd256),
        "vhaddps256" => b(Vec256, HaddPs256),
        "vhsubps256" => b(Vec256, HsubPs256),
        "vaddsubps256" => b(Vec256, AddsubPs256),
        "vaddsubpd256" => b(Vec256, AddsubPd256),
        "vrcpps256" => u(Vec256, RcpPs256),
        "vrsqrtps256" => u(Vec256, RsqrtPs256),
        "vdpps256" => s2(Vec256, DpPs256),
        "vpermilvarps128" => b(Vec128, VpermilvarPs128),
        "vpermilvarpd128" => b(Vec128, VpermilvarPd128),
        "vfmadd132ps256" => m3(Vec256, FmaPs132v256),
        "vfmadd213ps256" => m3(Vec256, FmaPs213v256),
        "vfmadd231ps256" => m3(Vec256, FmaPs231v256),
        "vfmadd132pd256" => m3(Vec256, FmaPd132v256),
        "vfmadd213pd256" => m3(Vec256, FmaPd213v256),
        "vfmadd231pd256" => m3(Vec256, FmaPd231v256),
        "vfmsub132ps256" => m3(Vec256, FmsubPs132v256),
        "vfnmadd132ps256" => m3(Vec256, FnmaddPs132v256),
        "vfnmsub132ps256" => m3(Vec256, FnmsubPs132v256),
        "vfmaddsub132ps256" => m3(Vec256, FmaddsubPs132v256),
        "vfmsubadd132ps256" => m3(Vec256, FmsubaddPs132v256),
        "vfmsub132pd256" => m3(Vec256, FmsubPd132v256),
        "vfnmadd132pd256" => m3(Vec256, FnmaddPd132v256),
        "vfnmsub132pd256" => m3(Vec256, FnmsubPd132v256),
        "vfmaddsub132pd256" => m3(Vec256, FmaddsubPd132v256),
        "vfmsubadd132pd256" => m3(Vec256, FmsubaddPd132v256),
        _ => None,
    }
}

/// Instructions that are implemented on ALL FOUR LCCC backends and may
/// therefore be exposed as target-neutral helpers on AArch64/RISC-V.
///
/// This is an explicit allowlist, NOT a relaxation of the foreign-builtin
/// contract: `check_foreign_intrinsics.py` still rejects every registered
/// `BuiltinIntrinsic::X86*` name on a non-x86 target.  These ops carry a
/// portable, target-independent semantic definition (bit i of the result is
/// the sign bit of byte i of the 16-byte input) and each has a measured
/// lowering in `src/backend/{x86,i686,arm,riscv}/codegen/intrinsics.rs`.
/// Anything outside this set keeps the historical diagnostic, so no x86-only
/// instruction can silently compile to zeros on another ISA.
fn portable_simd_op(op: IntrinsicOp) -> bool {
    matches!(op, IntrinsicOp::Pmovmskb128)
}

/// Legacy native helper permissions follow the encoded instruction, not the
/// result carrier: AVX conversions can return 128 bits, and 128-bit VPERMIL
/// is still AVX. EVEX helpers use per-instruction subset requirements; a
/// ZMM-width result is not itself evidence that AVX-512F is the only feature.
type SimdFeatureRequirement = (crate::common::x86_features::X86Feature, &'static str);

fn legacy_simd_feature(mnemonic: &str) -> Option<SimdFeatureRequirement> {
    use crate::common::x86_features::X86Feature as F;
    if mnemonic.ends_with("512") {
        return None;
    }
    // F16C is its own feature: the `v*` default below would require only AVX,
    // and the non-`v` 128-bit spellings would fall to SSE2.
    if matches!(
        mnemonic,
        "vcvtph2ps256" | "vcvtps2ph256" | "cvtph2ps128" | "cvtps2ph128"
    ) {
        return Some((F::F16c, "-mf16c"));
    }
    let fma_stem = mnemonic.strip_prefix('v').unwrap_or(mnemonic);
    let is_fma3 = ["fmadd", "fmsub", "fnmadd", "fnmsub", "fmaddsub", "fmsubadd"]
        .iter()
        .any(|stem| fma_stem.starts_with(stem));
    Some(if is_fma3 {
        (F::Fma, "-mfma")
    } else if matches!(mnemonic, "vpblendd256" | "vpblendd128") {
        // VPBLENDD is AVX2; a `v`-prefix default would fail open to AVX.
        (F::Avx2, "-mavx2")
    } else if mnemonic.starts_with('v') {
        (F::Avx, "-mavx")
    } else {
        match mnemonic {
            "divps128" | "minps128" | "maxps128" | "sqrtps128" | "rcpps128" | "rsqrtps128"
            | "andps128" | "andnps128" | "orps128" | "xorps128" | "addss128" | "subss128"
            | "mulss128" | "divss128" | "minss128" | "maxss128" | "sqrtss128" | "rcpss128"
            | "rsqrtss128" | "cmpps128" | "shufps128" | "unpcklps128" | "unpckhps128"
            | "movmskps128" | "movss128" | "cvtsi2ss128" | "cvtsi2ss64_128" | "cvtss2si128"
            | "cvttss2si128" => (F::Sse, "-msse"),
            "haddps128" | "hsubps128" | "addsubps128" | "haddpd128" | "hsubpd128"
            | "addsubpd128" | "movddup128" | "movsldup128" | "movshdup128" => (F::Sse3, "-msse3"),
            "roundps128" | "roundpd128" | "blendps128" | "blendpd128" | "blendvps128"
            | "blendvpd128" | "dpps128" | "dppd128" | "insertps128" | "extractps128" => {
                (F::Sse41, "-msse4.1")
            }
            _ => (F::Sse2, "-msse2"),
        }
    })
}

/// Required subsets for the EVEX instructions actually exposed by this
/// builtin family. Keep this list instruction-based: AVX-512F does not imply
/// BW/DQ, and the 128/256-bit EVEX forms additionally require AVX512VL.
fn simd_feature_requirements(mnemonic: &str) -> Vec<SimdFeatureRequirement> {
    use crate::common::x86_features::X86Feature as F;
    let is_512 = mnemonic.ends_with("512") || mnemonic.ends_with("_512");
    let mut req = Vec::new();

    // EVERY `vpcmp*128`/`vpcmp*256` helper in this family is an EVEX
    // mask-compare encoding.  Before the AVX-512VL completion only the byte
    // forms existed here, and the evex predicate named just `vpcmpb`/`vpcmpub`;
    // a newly added `vpcmpd128` would therefore have fallen through to
    // `legacy_simd_feature`, which answers `F::Avx` for any `v*` mnemonic --
    // emitting an AVX-512VL instruction on a plain AVX target.  Recognising
    // the whole 128/256 family by width is the only fail-closed rule: the
    // 512 forms are already covered by `is_512`, and no legacy (non-EVEX)
    // `vpcmp*128/256` helper exists in `lccc_simd_lookup`.
    let mask_cmp_low =
        mnemonic.starts_with("vpcmp") && (mnemonic.ends_with("128") || mnemonic.ends_with("256"));

    let evex = is_512
        || mask_cmp_low
        || mnemonic.starts_with("vpternlog")
        || mnemonic.starts_with("vmovdqu8_mask")
        || matches!(
            mnemonic,
            "vpshufb_maskz128" | "vpshufb_mask128" | "vcastsi512_256"
                // The 512-bit unaligned load/store helpers are generated with
                // digit-less mnemonics (scripts/gen_lcccsimd.py LOAD512 /
                // STORE512), so `is_512` does not recognise them.  Before this
                // clause they fell through to `legacy_simd_feature` and were
                // classified as plain AVX, letting emit_evex_load_512 emit a
                // zmm move under `-mavx` (SA-03).  A mechanical sweep over all
                // 354 `lccc_simd_lookup` keys found exactly these two.
                | "vmovdqu64_load" | "vmovdqu64_store"
        );
    if evex {
        push_feature(&mut req, F::Avx512F, "-mavx512f");
    }

    // Byte/word integer operations are AVX512BW, including the explicit
    // low-width EVEX forms. The list follows the helper's encoded mnemonic,
    // not its C carrier or signedness suffix.
    let bw = [
        "vpaddb",
        "vpaddw",
        "vpsubb",
        "vpsubw",
        "vpaddsb",
        "vpaddsw",
        "vpaddusb",
        "vpaddusw",
        "vpsubsb",
        "vpsubsw",
        "vpsubusb",
        "vpsubusw",
        "vpavgb",
        "vpavgw",
        "vpmaxub",
        "vpminub",
        "vpmaxuw",
        "vpminuw",
        "vpmaxsb",
        "vpminsb",
        "vpmaxsw",
        "vpminsw",
        "vpsadbw",
        "vpmaddubsw",
        "vpmaddwd",
        "vpmullw",
        "vpmulhw",
        "vpmulhuw",
        "vpshufb",
        "vpabsb",
        "vpabsw",
        "vpunpcklbw",
        "vpunpcklwd",
        "vpunpckhbw",
        "vpunpckhwd",
        "vpacksswb",
        "vpackuswb",
        "vpackssdw",
        "vpackusdw",
        "vpsllw",
        "vpsrlw",
        "vpsraw",
        "vpalignr",
        "vpmovzxbw",
        "vpmovzxbd",
        "vpmovzxbq",
        "vpmovzxwd",
        "vpmovzxwq",
        "vpmovsxbw",
        "vpmovsxbd",
        "vpmovsxbq",
        "vpmovsxwd",
        "vpmovsxwq",
        "vpbroadcastb",
        "vpbroadcastw",
        "vpcmpb",
        "vpcmpub",
        "vpcmpw",
        "vpcmpuw",
        "vpcmpeqb",
        "vpcmpeqw",
        "vpcmpgtb",
        "vpcmpgtw",
        "vmovdqu8_mask",
        "vpshufb_mask",
    ];
    // Exact names, not stems: `vpshuflw`/`vpshufhw` also exist as legacy
    // VEX 128/256 forms that need only AVX, so a prefix rule would
    // over-constrain them.  GCC 16.2 puts `_mm512_shufflelo_epi16` and
    // `_mm512_shufflehi_epi16` in avx512bwintrin.h (SA-04).
    const BW_EXACT: &[&str] = &["vpshuflw512", "vpshufhw512"];
    if bw.iter().any(|stem| mnemonic.starts_with(stem)) || BW_EXACT.contains(&mnemonic) {
        push_feature(&mut req, F::Avx512Bw, "-mavx512bw");
    }

    // The 256-bit insert/extract halves of a zmm are AVX512DQ encodings, not
    // plain F: GCC 16.2 declares them in avx512dqintrin.h.  A GCC-16.2 header
    // sweep over the generated intrinsic wrappers found exactly these six
    // missing DQ requirements; the names are pinned here rather than matched
    // by prefix so unrelated `vinsert*`/`vextract*` helpers cannot inherit a
    // feature they do not need.
    const DQ_EXACT: &[&str] = &[
        "vextracti32x8_512",
        "vextracti64x2_512",
        "vextracti64x2_maskz512",
        "vinserti32x8_512",
        "vinserti64x2_512",
        "vinserti64x2_maskz512",
    ];
    if DQ_EXACT.contains(&mnemonic) {
        push_feature(&mut req, F::Avx512Dq, "-mavx512dq");
    }

    // The qword absolute/min/max operations are AVX512F (the `q` describes
    // lane width, not the AVX512DQ subset); only the six insert/extract
    // helpers above actually carry the DQ bit.  Any further DQ encoding must
    // be added to DQ_EXACT with a GCC/SDM citation, not inferred from a name.

    if mnemonic.starts_with("vpopcntb") || mnemonic.starts_with("vpopcntw") {
        push_feature(&mut req, F::Avx512BitAlg, "-mavx512bitalg");
    }
    if mnemonic.starts_with("vpopcntd") || mnemonic.starts_with("vpopcntq") {
        push_feature(&mut req, F::Avx512Vpopcntdq, "-mavx512vpopcntdq");
    }
    if mnemonic.starts_with("vpdpbusd") {
        push_feature(&mut req, F::Avx512Vnni, "-mavx512vnni");
    }
    if mnemonic.starts_with("vpternlog")
        || mnemonic.starts_with("vpcmp")
        || mnemonic.starts_with("vmovdqu8_mask")
        || matches!(mnemonic, "vpshufb_maskz128" | "vpshufb_mask128")
    {
        if !is_512 {
            push_feature(&mut req, F::Avx512Vl, "-mavx512vl");
        }
    }

    // These EVEX encodings use the VPCLMULQDQ extension in addition to F.
    if mnemonic == "vpclmulqdq512" {
        push_feature(&mut req, F::Vpclmulqdq, "-mvpclmulqdq");
    }

    if evex {
        req
    } else {
        legacy_simd_feature(mnemonic).into_iter().collect()
    }
}

fn push_feature(
    req: &mut Vec<SimdFeatureRequirement>,
    feature: crate::common::x86_features::X86Feature,
    flag: &'static str,
) {
    if !req.iter().any(|(seen, _)| *seen == feature) {
        req.push((feature, flag));
    }
}

/// The register-form map op a 256-bit FMA3 mnemonic denotes, with the lane
/// type and register width.
///
/// The three encodings of one family (`132`/`213`/`231`) differ ONLY in which
/// register the destructive FMA3 form overwrites; the algebra is always
/// `±(a·b) ± c` over the builtin's `[a, b, c]` operand order (Intel SDM
/// Vol. 2B, VFMADD132PS/VFMADD213PS/VFMADD231PS — the digit names the
/// destination role).  The register-form emitter re-encodes any of the four
/// sign structures into whichever 132/213/231 spelling fits the operands'
/// allocated homes (`emit_avx_map_fma_inner`, `fma_form_reencode`), so the
/// digit never survives into code selection — only the sign algebra does.
///
/// `None` for every other mnemonic, including the `fmaddsub`/`fmsubadd`
/// alternating families: those are NOT `a·b ± c` and must never be routed
/// through this mapping (the strict `<digits><ps|pd>256` tail parse rejects
/// them).
fn native_fma_256(mnemonic: &str) -> Option<(IntrinsicOp, IrType, usize)> {
    use IntrinsicOp::*;
    let stem = mnemonic.strip_prefix('v')?;
    // Order matters: `fnmsub`/`fnmadd` share the `f`+`n` prefix with `fmsub`.
    let (negative_product, negative_addend, rest) = if let Some(r) = stem.strip_prefix("fnmsub") {
        (true, true, r)
    } else if let Some(r) = stem.strip_prefix("fnmadd") {
        (true, false, r)
    } else if let Some(r) = stem.strip_prefix("fmsub") {
        (false, true, r)
    } else if let Some(r) = stem.strip_prefix("fmadd") {
        (false, false, r)
    } else {
        return None;
    };
    // `rest` is `<132|213|231><ps|pd>256`; anything else (an `addsub` tail, a
    // 128/512-bit width, a scalar form) has no 256-bit register-form twin.
    let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let digits_len = rest.len() - digits.len();
    if !matches!(digits_len, 3) || !matches!(rest.get(..3), Some("132" | "213" | "231")) {
        return None;
    }
    match digits {
        "ps256" => Some((
            VecMaddF32x8Signed(negative_product, negative_addend),
            IrType::F32,
            32,
        )),
        "pd256" => Some((
            VecMaddF64x4Signed(negative_product, negative_addend),
            IrType::F64,
            32,
        )),
        _ => None,
    }
}

/// The 128-bit twin of [`native_fma_256`]: `fmadd<132|213|231><ps|pd>128`
/// (the SSE-width FMA3 spellings carry no `v` and an explicit `128`).
///
/// The three-digit forms differ only in which register the encoding makes
/// destructive; the header's wrapper lists the operands so that all three
/// compute the same function, exactly as the 256-bit arm relies on.  The SIGN
/// structure is what selects the twin: `fmsub` is `a*b - c`, `fnmadd` is
/// `-(a*b) + c`, `fnmsub` is `-(a*b) - c`, and the register twins say exactly
/// that.
fn native_fma_128(mnemonic: &str) -> Option<(IntrinsicOp, IrType, usize)> {
    use IntrinsicOp::*;
    // Order matters: `fnmsub`/`fnmadd` share the `f`+`n` prefix with `fmsub`.
    let (negative_product, negative_addend, rest) = if let Some(r) = mnemonic.strip_prefix("fnmsub")
    {
        (true, true, r)
    } else if let Some(r) = mnemonic.strip_prefix("fnmadd") {
        (true, false, r)
    } else if let Some(r) = mnemonic.strip_prefix("fmsub") {
        (false, true, r)
    } else if let Some(r) = mnemonic.strip_prefix("fmadd") {
        (false, false, r)
    } else {
        return None;
    };
    let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let digits_len = rest.len() - digits.len();
    if digits_len != 3 || !matches!(rest.get(..3), Some("132" | "213" | "231")) {
        return None;
    }
    match (digits, negative_product, negative_addend) {
        ("ps128", false, false) => Some((VecFmaF32x4, IrType::F32, 16)),
        ("ps128", false, true) => Some((VecFmsF32x4, IrType::F32, 16)),
        ("ps128", true, false) => Some((VecFnmaF32x4, IrType::F32, 16)),
        ("ps128", true, true) => Some((VecFnmsF32x4, IrType::F32, 16)),
        ("pd128", false, false) => Some((VecFmaF64x2, IrType::F64, 16)),
        ("pd128", false, true) => Some((VecFmsF64x2, IrType::F64, 16)),
        ("pd128", true, false) => Some((VecFnmaF64x2, IrType::F64, 16)),
        ("pd128", true, true) => Some((VecFnmsF64x2, IrType::F64, 16)),
        _ => None,
    }
}

/// What a pointer-form packed map op needs beyond its vector operands.
///
/// `Binary` covers the families whose only arguments are the two register
/// images.  The other two shapes exist because the register twins are NOT
/// drop-in renames of the pointer forms:
///
/// * a shift twin takes the count as an IMMEDIATE operand with a per-lane
///   bound (`psllw` defines 1..=15, `pslld` 1..=31, `psllq` 1..=63) and
///   asserts on anything outside it, while the C-level `_mm_slli_epi32(a, 0)`
///   is a legal identity and `_mm_slli_epi16(a, 40)` is a legal zeroing shift;
/// * a compare twin takes a PREDICATE immediate in the vectorizer's canonical
///   encoding, where signed greater-than is not a predicate at all.
#[derive(Clone, Copy)]
enum NativeMapTail {
    Binary,
    /// `dst = a << k`: second argument is an immediate in `1..=max`.
    ShiftImm {
        max: i64,
    },
    /// `dst = a ? b`: the twin takes the predicate immediate; `gt` is the
    /// signed less-than predicate with the operands swapped, because no x86
    /// encoding has a greater-than form for every lane width.
    Compare {
        predicate: i64,
        swap: bool,
    },
}

/// `CCC_NO_NATIVE_PACKED_MAP`: revert every routed map op to its pointer
/// form.  Read once — the lowering consults it per intrinsic.
fn packed_map_disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var_os("CCC_NO_NATIVE_PACKED_MAP").is_some())
}

/// Pointer-form packed map op -> its register-valued twin.
///
/// This is the RH-03 audit table: one row per BUILTIN-VISIBLE pointer op, the
/// twin the backend already implements and the SLP vectorizer already emits,
/// the twin's lane type and the register width.  A row is only present when
/// the twin exists in `src/ir/intrinsics.rs` AND the x86 backend emits a
/// single instruction for it; the pointer form stays for everything else
/// (word-high multiplies, variable-count shifts, byte shifts, `pmuludq`,
/// shuffles, extracts, and the three-operand blends, whose twin takes a third
/// vector operand that these tails do not model).
///
/// The lane type is the TWIN's lane, and it is what makes the table
/// self-checking: `Paddb` adds BYTES, so a wrong lane here is a wrong
/// arithmetic width that no instruction count can see (byte add and qword add
/// are both one instruction).  The operand C types are deliberately NOT part
/// of the key: `__m128i` is declared `long long __vector(2)` in
/// `include/lcccsimd.h`, so `_mm_add_epi8`'s arguments are i64x2 at the C
/// level while the operation is per-byte.  Requiring the declared lane type to
/// match would reject every real call, and inferring the lane type from it
/// would compute a different function.  Bitwise identity of the register image
/// (16 or 32 bytes) plus the twin's own lane type is the whole contract.
fn native_packed_map(op: IntrinsicOp) -> Option<(IntrinsicOp, IrType, usize, NativeMapTail)> {
    use IntrinsicOp::*;
    use NativeMapTail::Binary;
    let row = match op {
        // ---- 128-bit register images -------------------------------------
        Paddb128 => (VecAddI8x16, IrType::I8, 16, Binary),
        Paddw128 => (VecAddI16x8, IrType::I16, 16, Binary),
        Paddd128 => (VecAddI32x4, IrType::I32, 16, Binary),
        Paddq128 => (VecAddI64x2, IrType::I64, 16, Binary),
        Psubb128 => (VecSubI8x16, IrType::I8, 16, Binary),
        Psubw128 => (VecSubI16x8, IrType::I16, 16, Binary),
        Psubd128 => (VecSubI32x4, IrType::I32, 16, Binary),
        Psubq128 => (VecSubI64x2, IrType::I64, 16, Binary),
        // Bitwise: any lane width emits the identical encoding, so the table
        // names the dword twin (and the byte twin is equally valid); what
        // matters is that `pand`/`por`/`pxor` never route through an
        // ARITHMETIC twin, where the lane width would change the answer.
        Pand128 => (VecAndI32x4, IrType::I32, 16, Binary),
        Por128 => (VecOrI32x4, IrType::I32, 16, Binary),
        Pxor128 => (VecXorI32x4, IrType::I32, 16, Binary),
        // The 128-bit float bitwise forms are the same instructions; without
        // this they lose a home per operand and a home for the result.
        AndPs128 => (VecAndI32x4, IrType::I32, 16, Binary),
        OrPs128 => (VecOrI32x4, IrType::I32, 16, Binary),
        XorPs128 => (VecXorI32x4, IrType::I32, 16, Binary),
        Pmullw128 => (VecMulI16x8, IrType::I16, 16, Binary),
        Pmulld128 => (VecMulI32x4, IrType::I32, 16, Binary),
        Pmaxub128 => (VecMaxU8x16, IrType::U8, 16, Binary),
        Pminub128 => (VecMinU8x16, IrType::U8, 16, Binary),
        Pminsw128 => (VecMinI16x8, IrType::I16, 16, Binary),
        Pmaxsw128 => (VecMaxI16x8, IrType::I16, 16, Binary),
        // The 16-bit extrema builtins lower straight to these value ops
        // (x86_intrinsic_op), so the row is the identity twin: the register
        // op is its own twin, and without it the pointer form spills both
        // operands to frame slots.
        VecMaxU16x8 => (VecMaxU16x8, IrType::U16, 16, Binary),
        VecMinU16x8 => (VecMinU16x8, IrType::U16, 16, Binary),
        VecMaxI16x8 => (VecMaxI16x8, IrType::I16, 16, Binary),
        VecMinI16x8 => (VecMinI16x8, IrType::I16, 16, Binary),
        // SSE4.1 extrema.  The dword twins are the vectorizer's own
        // (`VecSminI32x4`/`VecSmaxI32x4` are `pminsd`/`pmaxsd`; the unsigned
        // pair is `VecMinU32x4`/`VecMaxU32x4`), the byte pair needed a twin
        // of its own.  Lane type is the TWIN's, which is why unsigned dword
        // is `U32` even though the C argument is an i64x2 `__m128i`.
        Pminud128 => (VecMinU32x4, IrType::U32, 16, Binary),
        Pmaxud128 => (VecMaxU32x4, IrType::U32, 16, Binary),
        Pminsd128 => (VecSminI32x4, IrType::I32, 16, Binary),
        Pmaxsd128 => (VecSmaxI32x4, IrType::I32, 16, Binary),
        Pminsb128 => (VecMinI8x16, IrType::I8, 16, Binary),
        Pmaxsb128 => (VecMaxI8x16, IrType::I8, 16, Binary),
        // The six SSE2 singles that had no twin at all: one row each turns a
        // spilled pointer form (5 instructions) into the encoding itself (2).
        Pandn128 => (VecAndNotI32x4, IrType::I32, 16, Binary),
        Pavgb128 => (VecAvgU8x16, IrType::U8, 16, Binary),
        Pmulhuw128 => (VecMulHiU16x8, IrType::U16, 16, Binary),
        Paddsb128 => (VecAddSatI8x16, IrType::I8, 16, Binary),
        Packsswb128 => (VecPacksswbI16x8, IrType::I16, 16, Binary),
        Punpcklbw128 => (VecUnpackLoI8x16, IrType::I8, 16, Binary),
        // Unsigned 16-bit saturating subtract, the only SATURATING map op in
        // the register set.  `pminuw`/`pmaxuw` are no longer expressed
        // through it: `_mm_min/max_epu16` and `_mm256_min/max_epu16` reach
        // their own instructions (see include/smmintrin.h and
        // include/avx2intrin.h).
        Psubusw128 => (VecSubSatU16x8, IrType::I16, 16, Binary),

        // ---- 256-bit register images -------------------------------------
        Paddb256 => (VecAddI8x32, IrType::I8, 32, Binary),
        Paddw256 => (VecAddI16x16, IrType::I16, 32, Binary),
        Paddd256 => (VecAddI32x8, IrType::I32, 32, Binary),
        Paddq256 => (VecAddI64x4, IrType::I64, 32, Binary),
        Psubb256 => (VecSubI8x32, IrType::I8, 32, Binary),
        Psubw256 => (VecSubI16x16, IrType::I16, 32, Binary),
        Psubd256 => (VecSubI32x8, IrType::I32, 32, Binary),
        Psubq256 => (VecSubI64x4, IrType::I64, 32, Binary),
        Pand256 => (VecAndI32x8, IrType::I32, 32, Binary),
        Por256 => (VecOrI32x8, IrType::I32, 32, Binary),
        // XOR is lane-agnostic: the 256-bit qword family (I64x4) is the web the
        // loop-carried accumulators and shuffles live in. The I32x8 spelling put
        // this XOR in a different web from its operands, so it was homed in memory.
        Pxor256 => (VecXorI64x4, IrType::I64, 32, Binary),
        Pmullw256 => (VecMulI16x16, IrType::I16, 32, Binary),
        Pmulld256 => (VecMulI32x8, IrType::I32, 32, Binary),
        Pmaxub256 => (VecMaxU8x32, IrType::U8, 32, Binary),
        Pminub256 => (VecMinU8x32, IrType::U8, 32, Binary),
        Pminsd256 => (VecMinI32x8, IrType::I32, 32, Binary),
        Pmaxsd256 => (VecMaxI32x8, IrType::I32, 32, Binary),
        Pminud256 => (VecMinU32x8, IrType::U32, 32, Binary),
        Pmaxud256 => (VecMaxU32x8, IrType::U32, 32, Binary),
        Pminsb256 => (VecMinI8x32, IrType::I8, 32, Binary),
        Pmaxsb256 => (VecMaxI8x32, IrType::I8, 32, Binary),
        Pandn256 => (VecAndNotI32x8, IrType::I32, 32, Binary),
        Punpcklbw256 => (VecUnpackLoI8x32, IrType::I8, 32, Binary),
        Psubusw256 => (VecSubSatU16x16, IrType::I16, 32, Binary),
        VecMaxU16x16 => (VecMaxU16x16, IrType::U16, 32, Binary),
        VecMinU16x16 => (VecMinU16x16, IrType::U16, 32, Binary),
        VecMaxI16x16 => (VecMaxI16x16, IrType::I16, 32, Binary),
        VecMinI16x16 => (VecMinI16x16, IrType::I16, 32, Binary),

        _ => return None,
    };
    Some(row)
}

/// Pointer-form immediate-shift op -> (twin, lane, bytes, largest defined
/// shift).  Variable-count forms (`_mm_sll_epi32` and friends) are absent on
/// purpose: their twin would have to materialise a count vector, which is not
/// a single instruction for every lane width.
fn native_packed_shift(op: IntrinsicOp) -> Option<(IntrinsicOp, IrType, usize, i64)> {
    use IntrinsicOp::*;
    Some(match op {
        Psllwi128 => (VecShlI16x8, IrType::I16, 16, 15),
        Psrlwi128 => (VecLShrI16x8, IrType::I16, 16, 15),
        Psrawi128 => (VecAShrI16x8, IrType::I16, 16, 15),
        Pslldi128 => (VecShlI32x4, IrType::I32, 16, 31),
        Psrldi128 => (VecLShrI32x4, IrType::I32, 16, 31),
        Psradi128 => (VecAShrI32x4, IrType::I32, 16, 31),
        Psllqi128 => (VecShlI64x2, IrType::I64, 16, 63),
        Psrlqi128 => (VecLShrI64x2, IrType::I64, 16, 63),
        Psllwi256 => (VecShlI16x16, IrType::I16, 32, 15),
        Psrlwi256 => (VecLShrI16x16, IrType::I16, 32, 15),
        Psrawi256 => (VecAShrI16x16, IrType::I16, 32, 15),
        Psllidi256 => (VecShlI32x8, IrType::I32, 32, 31),
        Psrlidi256 => (VecLShrI32x8, IrType::I32, 32, 31),
        Psradi256 => (VecAShrI32x8, IrType::I32, 32, 31),
        Psllqi256 => (VecShlI64x4, IrType::I64, 32, 63),
        Psrlqi256 => (VecLShrI64x4, IrType::I64, 32, 63),
        _ => return None,
    })
}

/// Pointer-form compare op -> (twin, lane, bytes, predicate, swap).
///
/// The predicate encoding is the vectorizer's (`emit_int_cmp`): 0 = equal,
/// 1 = signed less-than, 2 = signed less-or-equal, 4 = not-equal, 5/6 = the
/// unsigned forms.  `pcmpgtX` is the SIGNED greater-than of the pointer op,
/// which is exactly `lt` with the operands exchanged.
fn native_packed_cmp(op: IntrinsicOp) -> Option<(IntrinsicOp, IrType, usize, i64, bool)> {
    use IntrinsicOp::*;
    Some(match op {
        Pcmpeqb128 => (VecCmpI8x16, IrType::I8, 16, 0, false),
        Pcmpeqw128 => (VecCmpI16x8, IrType::I16, 16, 0, false),
        Pcmpeqd128 => (VecCmpI32x4, IrType::I32, 16, 0, false),
        Pcmpgtb128 => (VecCmpI8x16, IrType::I8, 16, 1, true),
        Pcmpgtw128 => (VecCmpI16x8, IrType::I16, 16, 1, true),
        Pcmpgtd128 => (VecCmpI32x4, IrType::I32, 16, 1, true),
        Pcmpeqb256 => (VecCmpI8x32, IrType::I8, 32, 0, false),
        Pcmpeqd256 => (VecCmpI32x8, IrType::I32, 32, 0, false),
        Pcmpeqq256 => (VecCmpI64x4, IrType::I64, 32, 0, false),
        Pcmpgtb256 => (VecCmpI8x32, IrType::I8, 32, 1, true),
        Pcmpgtd256 => (VecCmpI32x8, IrType::I32, 32, 1, true),
        Pcmpgtq256 => (VecCmpI64x4, IrType::I64, 32, 1, true),
        _ => return None,
    })
}

/// Operand shape of a SHA instruction's register-valued form.
struct NativeShaForm {
    /// Byte width of each operand, in argument order.
    widths: &'static [usize],
    /// Lane element type of the instruction: qword for SHA-512, dword for SHA-256.
    elem: IrType,
    /// Byte width of the register result.
    result_bytes: usize,
}

/// The register-valued form of each SHA instruction the lowering routes.
///
/// SHA-512 (VEX.256): `msg1`'s second operand and `rnds2`'s W+K are 16-byte
/// operands read at 16 bytes, never 32. SHA-256 (128-bit): every operand and
/// the result are 16 bytes of dword lanes.
fn native_sha_form(op: IntrinsicOp) -> Option<NativeShaForm> {
    Some(match op {
        IntrinsicOp::Sha512msg1256 => NativeShaForm {
            widths: &[32, 16],
            elem: IrType::I64,
            result_bytes: 32,
        },
        IntrinsicOp::Sha512msg2256 => NativeShaForm {
            widths: &[32, 32],
            elem: IrType::I64,
            result_bytes: 32,
        },
        IntrinsicOp::Sha512rnds2256 => NativeShaForm {
            widths: &[32, 32, 16],
            elem: IrType::I64,
            result_bytes: 32,
        },
        IntrinsicOp::Sha256msg1128 | IntrinsicOp::Sha256msg2128 => NativeShaForm {
            widths: &[16, 16],
            elem: IrType::I32,
            result_bytes: 16,
        },
        IntrinsicOp::Sha256rnds2128 => NativeShaForm {
            widths: &[16, 16, 16],
            elem: IrType::I32,
            result_bytes: 16,
        },
        _ => return None,
    })
}

impl Lowerer {
    /// Keep packed FP helpers in the same register-valued IR as native vector
    /// arithmetic. The legacy address result remains an addressable object;
    /// whole-vector stores/loads let vec_ssa eliminate it instead of hiding
    /// the producer behind the pointer-result instruction family.
    fn try_native_packed_fp_helper(
        &mut self,
        op: IntrinsicOp,
        mnemonic: &str,
        args: &[Expr],
    ) -> Option<Operand> {
        use IntrinsicOp::*;
        // The FMA3 map families have no memory-form IntrinsicOp at all: their
        // only encoding is the destructive register form, and the `m3` table
        // entry (`FmaPs132v256` & co.) exists purely to describe the operand
        // list.  Keyed on the mnemonic because one opcode names four sign
        // structures, and the sign structure — not the op — selects the op.
        // Both widths: the 256-bit table keys on the VEX spellings
        // (`vfmadd132ps256`), the 128-bit one on the SSE-width spellings
        // (`fmadd132ps128`).  Before this, every 128-bit FMA kept the pointer
        // form: `_mm_fmadd_ps(_mm_loadu_ps(p), b, c)` cost 9 instructions and
        // a 120-byte frame against GCC's 2.
        let fma = native_fma_256(mnemonic).or_else(|| native_fma_128(mnemonic));
        let (native, element, bytes) = match fma {
            Some(triple) => triple,
            None => match op {
                DivPs128 => (VecDivF32x4, IrType::F32, 16),
                MinPs128 => (VecMinF32x4, IrType::F32, 16),
                MaxPs128 => (VecMaxF32x4, IrType::F32, 16),
                SqrtPs128 => (VecSqrtF32x4, IrType::F32, 16),
                DivPd128 => (VecDivF64x2, IrType::F64, 16),
                MinPd128 => (VecMinF64x2, IrType::F64, 16),
                MaxPd128 => (VecMaxF64x2, IrType::F64, 16),
                SqrtPd128 => (VecSqrtF64x2, IrType::F64, 16),
                DivPs256 => (VecDivF32x8, IrType::F32, 32),
                MinPs256 => (VecMinF32x8, IrType::F32, 32),
                MaxPs256 => (VecMaxF32x8, IrType::F32, 32),
                SqrtPs256 => (VecSqrtF32x8, IrType::F32, 32),
                DivPd256 => (VecDivF64x4, IrType::F64, 32),
                MinPd256 => (VecMinF64x4, IrType::F64, 32),
                MaxPd256 => (VecMaxF64x4, IrType::F64, 32),
                SqrtPd256 => (VecSqrtF64x4, IrType::F64, 32),
                _ => return None,
            },
        };
        if self.target != crate::backend::Target::X86_64 {
            return None;
        }
        // Both 128-bit families take the value form now.  The double family
        // used to be refused because its result crosses the I128 aggregate
        // carrier (a `__m128d` value is an I128 at the ABI boundary), and an
        // earlier measurement saw the pointer form win: 74 -> 89 provider
        // instructions.  That measurement predates the load-fold and
        // zero-copy FMA work this campaign landed -- the carrier alloca is
        // now forwarded into the consumer, so the value form is strictly
        // cheaper on every measured shape:
        //   _mm_fmadd_pd(loadu(p), b, c)        11 -> 2   (GCC 2)
        //   _mm_fmadd_pd(a, b, c)                6 -> 2   (GCC 2)
        //   nested (fma(fma(load,b,c),b,c))     14 -> 4   (GCC 4)
        // The store-through shapes still pay a staging copy for the I128
        // carrier; that is the general value-to-store forwarding gap shared
        // with every packed twin (`_mm_storeu_ps(q, _mm_add_ps(...))`), not
        // a property of this family, and it is tracked separately.
        // Resolve the complete plan before evaluating any operand. Volatile,
        // foreign address spaces and mismatched types retain the legacy path.
        let types: Vec<_> = args.iter().map(|arg| self.expr_ctype(arg)).collect();
        let shape = super::vector_simd::simd_shape(types.first()?)?;
        if shape.bytes != bytes || shape.elem_ir != element {
            return None;
        }
        for (arg, ty) in args.iter().zip(&types) {
            let other = super::vector_simd::simd_shape(ty)?;
            if other.bytes != bytes
                || other.elem_ir != element
                || self.expr_access_is_volatile(arg)
                || self.aggregate_lvalue_space(arg) != crate::common::types::AddressSpace::Default
            {
                return None;
            }
        }
        let mut operands = Vec::with_capacity(args.len());
        for (arg, ty) in args.iter().zip(&types) {
            let ptr = self.vector_operand_ptr(arg, ty);
            operands.push(Operand::Value(self.emit_vec_load(&shape, ptr)));
        }
        let value = self.fresh_value();
        self.emit(Instruction::Intrinsic {
            dest: Some(value),
            op: native,
            dest_ptr: None,
            args: operands,
        });
        let result = self.emit_entry_alloca(IrType::Ptr, bytes, bytes, false);
        self.emit_vec_store(&shape, value, result);
        Some(Operand::Value(result))
    }

    /// Is `arg` a whole 16/32-byte register image that this rewrite may copy
    /// as ONE packed instruction?
    ///
    /// `simd_shape` is the same predicate the vector-extension lowering uses:
    /// dense lanes, no bit-packed `_Bool` vector, 16 or 32 bytes, and available
    /// on this target's vector lowering ceiling.  It deliberately accepts a
    /// FLOAT element type — `_mm_add_epi8` may be handed a `__m128` through an
    /// implicit conversion, and the bytewise sum of those bytes is what the
    /// builtin computes.  Volatile objects and foreign address spaces are
    /// refused: the `Vec*` families carry no volatility and address no segment,
    /// so those keep the pointer path that the legacy emitter provides.
    fn packed_map_operand_ok(&self, arg: &Expr, bytes: usize) -> bool {
        let ty = self.expr_ctype(arg);
        super::vector_simd::simd_shape(&ty).is_some_and(|shape| shape.bytes == bytes)
            && !self.expr_access_is_volatile(arg)
            && self.aggregate_lvalue_space(arg) == crate::common::types::AddressSpace::Default
    }

    /// Route a pointer-form packed integer/bitwise op through its
    /// register-valued twin (RH-03).
    ///
    /// The pointer forms take one ADDRESS per operand and write their result
    /// through a fourth, so every operand is a real frame slot even when the
    /// value already lives in `%xmm`/`%ymm`:
    ///
    /// ```text
    ///   movdqu %xmm1, 32(%rsp)          ; operand home
    ///   vpaddb 32(%rsp), %xmm0, %xmm0   ; the operation, on memory
    /// ```
    ///
    /// The twin does the same arithmetic on register values, and the entry
    /// alloca this returns is the same address-result convention the pointer
    /// form uses, so `vector_temp_promotion` deletes it exactly as it does for
    /// the FP helpers -- the caller's `(A)(...)` deref becomes a whole-vector
    /// read of the forwarded source.
    ///
    /// Refusal is total and silent: every shape the table does not own, every
    /// volatile/foreign-space operand, every shift count outside the
    /// instruction's defined range and every non-constant shift count keeps
    /// the established pointer path, which is always correct.
    pub(super) fn try_native_packed_map(
        &mut self,
        op: IntrinsicOp,
        args: &[Expr],
    ) -> Option<Operand> {
        // Resolve the whole plan BEFORE lowering anything.  Lowering is not
        // idempotent: an argument that emits IR (a call, a compound
        // assignment) must not be evaluated once for a plan that is then
        // abandoned and a second time by the pointer path.
        let (twin, lane, bytes, tail) = match native_packed_map(op) {
            Some((twin, lane, bytes, tail)) => (twin, lane, bytes, tail),
            None => match native_packed_shift(op) {
                Some((twin, lane, bytes, max)) => {
                    (twin, lane, bytes, NativeMapTail::ShiftImm { max })
                }
                None => {
                    let (twin, lane, bytes, predicate, swap) = native_packed_cmp(op)?;
                    (
                        twin,
                        lane,
                        bytes,
                        NativeMapTail::Compare { predicate, swap },
                    )
                }
            },
        };
        // Kill switch, in the same spirit as `CCC_NO_VLFOLD`: it returns to
        // the pointer form, which is semantically identical and merely slower.
        // It exists so the gate can prove itself non-vacuous against a real
        // pre-fix lowering instead of against a hand-edited budget.
        if packed_map_disabled() {
            return None;
        }
        // x86-64 only.  The i686 backend implements a SUBSET of the packed
        // families in their value form: `emit_intrinsic` asserts "only the
        // dest_ptr form is supported here" for the rest (`VecMinU8x16` is one
        // of them), so routing i686 through this table would turn a working
        // program into an internal compiler error.  32-bit keeps the pointer
        // path until those emitters grow the value form.
        if self.target != crate::backend::Target::X86_64 {
            return None;
        }
        if args.len() != 2 {
            return None;
        }
        // Both register operands, or the one plus an immediate.  The
        // register operand predicate is checked for EVERY operand before any
        // of them is lowered.
        if !self.packed_map_operand_ok(&args[0], bytes) {
            return None;
        }
        let immediate = match tail {
            NativeMapTail::Binary | NativeMapTail::Compare { .. } => {
                if !self.packed_map_operand_ok(&args[1], bytes) {
                    return None;
                }
                None
            }
            NativeMapTail::ShiftImm { max } => {
                // A constant count in the instruction's DEFINED range only:
                // zero is the identity and an over-wide count is defined to
                // shift everything out, and the twin's emitter asserts on
                // both.  Both are rare and the pointer path is exact for
                // them, so they are refused rather than special-cased.
                let count = self.eval_const_expr(&args[1])?.to_i64()?;
                if !(1..=max).contains(&count) {
                    return None;
                }
                Some(Operand::Const(IrConst::I64(count)))
            }
        };
        let lanes = bytes / lane.size();
        let fam = crate::passes::slp_vectorizer::family_for(lane, lanes)?;
        let shape = super::vector_simd::SimdShape {
            fam,
            elem_ir: lane,
            lanes,
            bytes,
        };

        // From here on the answer is committed: operand homes are loaded as
        // whole registers of the TWIN's lane type, which is a bitwise copy.
        //
        // A `_mm*_loadu_*` argument hands over ITS OWN pointer rather than a
        // materialised copy (`direct_vector_load_ptr`): the operand is
        // already the bytes, at an address the consumer can name.  Without
        // this peel the lowering allocates a 32-byte temporary, emits the
        // load into it, stores, and then re-loads it for the twin --
        // `vmovdqu mem,%ymmN` + `vpaddq` where GCC emits `vpaddq mem,...`
        // with no temporary at all.
        let mut operands = Vec::with_capacity(3);
        for (pos, arg) in args.iter().enumerate() {
            if !self.expr_ctype(arg).is_vector() {
                continue;
            }
            // A constant splat in the src2 position becomes the tiled
            // `.rodata` r/m operand instead of a spilled vector (see
            // `splat_lane_const`). Only position 1: every binary emitter's
            // lane-constant form is `args.get(1)`, and the src2 slot is the
            // one a memory operand can legally occupy for either
            // commutativity class.
            if matches!(tail, NativeMapTail::Binary) && pos == 1 && lane.size() >= 1 {
                if let Some(c) = self.splat_lane_const(arg, lane.size(), bytes) {
                    operands.push(Operand::Const(c));
                    continue;
                }
            }
            let ty = self.expr_ctype(arg);
            match self.direct_vector_load_ptr(arg, bytes) {
                Some((ptr, disp)) => {
                    operands.push(Operand::Value(self.emit_vec_load_at(&shape, ptr, disp)));
                }
                None => {
                    let ptr = self.vector_operand_ptr(arg, &ty);
                    operands.push(Operand::Value(self.emit_vec_load(&shape, ptr)));
                }
            }
        }
        match tail {
            NativeMapTail::Binary => {}
            NativeMapTail::ShiftImm { .. } => {
                operands.push(immediate?);
            }
            NativeMapTail::Compare { predicate, swap } => {
                if operands.len() != 2 {
                    return None;
                }
                if swap {
                    operands.swap(0, 1);
                }
                operands.push(Operand::Const(IrConst::I64(predicate)));
            }
        }
        let value = self.fresh_value();
        self.emit(Instruction::Intrinsic {
            dest: Some(value),
            op: twin,
            dest_ptr: None,
            args: operands,
        });
        let result = self.emit_entry_alloca(IrType::Ptr, bytes, bytes, false);
        self.emit_vec_store(&shape, value, result);
        Some(Operand::Value(result))
    }

    /// Route a SHA-NI or SHA-512 pointer form through a register-valued form.
    ///
    /// The SHA instructions have no packed-map twin in the RH-03 table: their
    /// operands are mixed-width (`sha512msg1`'s second operand and `rnds2`'s
    /// W+K are 16 bytes; `sha256rnds2` takes three 16-byte operands) and the
    /// `rnds2` forms take three arguments. They were therefore lowered by the
    /// generic pointer emitter, which passes every operand by address and
    /// writes the result through `dest_ptr`. The `vec_ssa` promotion rule
    /// admits only whole-width family loads and stores, so every SHA state and
    /// schedule value stayed in a stack slot.
    ///
    /// This is the RH-03 shape: each operand is a family `VecLoad` (promotable),
    /// the instruction computes a register `value` with no `dest_ptr`, and the
    /// result is stored to an entry alloca that `vec_ssa` promotes. The backend
    /// already emits the value form (`result_dest` prefers `dest_ptr` and falls
    /// back to `dest`). Shapes are resolved before any operand is lowered, so
    /// refusal leaves no partial IR. i686 keeps the pointer form.
    pub(super) fn try_native_sha(&mut self, op: IntrinsicOp, args: &[Expr]) -> Option<Operand> {
        let form = native_sha_form(op)?;
        if packed_map_disabled() || self.target != crate::backend::Target::X86_64 {
            return None;
        }
        if args.len() != form.widths.len() {
            return None;
        }
        if !args
            .iter()
            .zip(form.widths)
            .all(|(arg, &bytes)| self.packed_map_operand_ok(arg, bytes))
        {
            return None;
        }
        // Resolve every shape BEFORE lowering anything: lowering is not
        // idempotent (see `try_native_packed_map`).
        let elem_bytes = form.elem.size();
        let shape_for = |bytes: usize| -> Option<super::vector_simd::SimdShape> {
            if bytes % elem_bytes != 0 {
                return None;
            }
            let lanes = bytes / elem_bytes;
            let fam = crate::passes::slp_vectorizer::family_for(form.elem, lanes)?;
            Some(super::vector_simd::SimdShape {
                fam,
                elem_ir: form.elem,
                lanes,
                bytes,
            })
        };
        let shapes: Vec<_> = form
            .widths
            .iter()
            .map(|&bytes| shape_for(bytes))
            .collect::<Option<_>>()?;
        let result_shape = shape_for(form.result_bytes)?;

        let mut operands = Vec::with_capacity(form.widths.len());
        for (arg, shape) in args.iter().zip(&shapes) {
            let ty = self.expr_ctype(arg);
            match self.direct_vector_load_ptr(arg, shape.bytes) {
                Some((ptr, disp)) => {
                    operands.push(Operand::Value(self.emit_vec_load_at(shape, ptr, disp)));
                }
                None => {
                    let ptr = self.vector_operand_ptr(arg, &ty);
                    operands.push(Operand::Value(self.emit_vec_load(shape, ptr)));
                }
            }
        }
        let value = self.fresh_value();
        self.emit(Instruction::Intrinsic {
            dest: Some(value),
            op,
            dest_ptr: None,
            args: operands,
        });
        let result =
            self.emit_entry_alloca(IrType::Ptr, form.result_bytes, form.result_bytes, false);
        self.emit_vec_store(&result_shape, value, result);
        Some(Operand::Value(result))
    }

    /// Bytes of the whole-register vector load builtin `name`, if it is one.
    ///
    /// Only the PLAIN loaders belong here: `_mm_loadl_epi64` reads 8 bytes
    /// and `_mm_loadu_si32` reads 4, so neither can stand in for a whole
    /// 16/32-byte operand, and the masked/gather families are not loads of
    /// the operand's width either.
    fn vector_load_builtin_bytes(name: &str) -> Option<usize> {
        Some(match name {
            "_mm_loadu_si128"
            | "_mm_load_si128"
            | "_mm_loadu_ps"
            | "_mm_load_ps"
            | "_mm_loadu_pd"
            | "_mm_load_pd"
            | "__builtin_ia32_loadups"
            | "__builtin_ia32_loaddqu"
            | "__builtin_ia32_loadpd" => 16,
            "_mm256_loadu_si256"
            | "_mm256_load_si256"
            | "_mm256_loadu_ps"
            | "_mm256_loadu_pd"
            | "__builtin_ia32_loadups256"
            | "__builtin_ia32_loaddqu256"
            | "__builtin_ia32_loadpd256" => 32,
            _ => return None,
        })
    }

    /// The address a vector expression reads its bytes from, when that
    /// expression is itself a whole-register intrinsic LOAD.
    ///
    /// `vector_operand_ptr` turns an rvalue into an address by
    /// materialising it: for `_mm256_loadu_si256(p)` that is an alloca, the
    /// load, a store, and then a re-load by the consumer.  Every one of
    /// those bytes is already in memory at `p`, so handing back `p` is the
    /// same read, once, at the same point in the program -- and it is what
    /// lets the consumer's `VecLoad*` be folded into the instruction's r/m
    /// slot by VLFOLD.
    ///
    /// Refusals keep the established (correct, merely slower) path: a
    /// volatile access anywhere in the expression, a non-default address
    /// space, a load whose width differs from the operand's, or a callee
    /// that is not a plain identifier (`(*fp)(p)` may be anything).
    fn direct_vector_load_ptr(&mut self, expr: &Expr, bytes: usize) -> Option<(Value, i64)> {
        let Expr::FunctionCall(callee, call_args, _) = expr else {
            return None;
        };
        if call_args.len() != 1 {
            return None;
        }
        let Expr::Identifier(name, _) = self.resolve_callee(callee) else {
            return None;
        };
        if Self::vector_load_builtin_bytes(name) != Some(bytes) {
            return None;
        }
        if self.expr_access_is_volatile(expr) || self.expr_access_is_volatile(&call_args[0]) {
            return None;
        }
        if self.get_addr_space_of_struct_expr(&call_args[0]) != AddressSpace::Default {
            return None;
        }
        // A CONSTANT byte offset in the address expression is the
        // instruction's displacement: peeling it here means the `+ k`
        // arithmetic is never lowered at all (`vpaddq 8(%rdi), %ymm0, %ymm0`
        // instead of `addq $8, %rdi` + `vpaddq (%rdi), %ymm0, %ymm0`).
        let (base_expr, disp) = self.split_const_offset(&call_args[0]);
        let ptr = self.lower_expr(base_expr);
        Some((self.operand_to_value(ptr), disp))
    }

    /// `expr` split into a base pointer expression and its constant BYTE
    /// offset: `p + 1` for a `const __m256i *p` is `(p, 32)`.
    ///
    /// Only what is an address the whole way is peeled:
    ///
    /// * `pointer + constant`, `constant + pointer` and `pointer - constant`,
    ///   where the constant counts objects of the pointer's own pointee type
    ///   at that level of the expression (one byte for `void` and function
    ///   pointers, GNU C's rule; an array operand counts its elements). A
    ///   pointer into a variable-length array type has no constant scale and
    ///   is the base.
    /// * a cast from a pointer to a pointer, which changes what the next
    ///   level out counts in and not the address.
    ///
    /// Everything else is the base with what has been peeled so far: an
    /// integer sum that is converted to a pointer afterwards (it wraps at the
    /// integer's width, not the pointer's), a constant of an unsigned type
    /// whose value does not fit the signed one of its width, and an offset
    /// that leaves the 32 bits an x86 displacement has.
    ///
    /// The first version of this function took the constant as bytes at every
    /// level and saw through every cast: right for `(const __m256i *)(bytes +
    /// 8)` with a `char` pointer, the shape it was written for, and wrong
    /// code for every other pointee (`_mm256_add_epi32(acc,
    /// _mm256_loadu_si256(p + 1))` read at `1(%rdi)`, and `p + 3` of an `int
    /// *p` at byte 3).
    fn split_const_offset<'e>(&mut self, expr: &'e Expr) -> (&'e Expr, i64) {
        let mut cur = expr;
        let mut disp: i64 = 0;
        loop {
            match cur {
                Expr::Cast(_, inner, _, _)
                    if self.expr_is_pointer(cur) && self.expr_is_pointer(inner) =>
                {
                    cur = inner;
                }
                Expr::BinaryOp(op @ (BinOp::Add | BinOp::Sub), lhs, rhs, _) => {
                    let (pointer, count): (&'e Expr, &'e Expr) =
                        match (self.expr_is_pointer(lhs), self.expr_is_pointer(rhs)) {
                            (true, false) => (lhs, rhs),
                            (false, true) if *op == BinOp::Add => (rhs, lhs),
                            _ => break,
                        };
                    let Some(bytes) = self.const_pointer_step(pointer, count) else {
                        break;
                    };
                    let moved = if *op == BinOp::Add {
                        disp.checked_add(bytes)
                    } else {
                        disp.checked_sub(bytes)
                    };
                    match moved {
                        Some(moved) if i32::try_from(moved).is_ok() => {
                            disp = moved;
                            cur = pointer;
                        }
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        (cur, disp)
    }

    /// The bytes `pointer + count` moves the address by, when `count` is a
    /// constant and the pointee of `pointer` has a constant size.
    fn const_pointer_step(&self, pointer: &Expr, count: &Expr) -> Option<i64> {
        if self.get_vla_stride_for_subscript(pointer).is_some() {
            return None;
        }
        let objects = self.eval_const_expr(count)?.to_i64()?;
        // An unsigned count is zero-extended to the pointer's width: one that
        // reads as negative here is a count of 2^31 objects or more.
        if objects < 0 && self.value_ir_type(count).is_unsigned() {
            return None;
        }
        let size = i64::try_from(self.get_pointer_elem_size_from_expr(pointer)).ok()?;
        objects.checked_mul(size)
    }

    /// The lane constant of a whole-register broadcast of a CONSTANT, when
    /// `expr` is exactly that.
    ///
    /// `_mm256_set1_epi64x(3)` lowers to a splat value, and a map operand
    /// materialises values into temporaries: the consumer then reads the
    /// splat back from a fresh stack slot
    ///
    /// ```text
    /// vpbroadcastq .LC0(%rip), %ymm0 ; vmovdqu %ymm0, 8(%rsp) ; vpaddq 8(%rsp), %ymm2
    /// ```
    ///
    /// where the operand can be the tiled `.rodata` constant itself
    ///
    /// ```text
    /// vpaddq .LC0(%rip), %ymm2, %ymm0
    /// ```
    ///
    /// The backend already has that form (`try_emit_bitwise_lane_const`,
    /// used by every binary emitter); the ONLY thing missing was a lowering
    /// that hands it the constant instead of a spilled vector. Three
    /// instructions and a frame slot per shape, and the frame is what forced
    /// the prologue's `subq $N, %rsp` in the loop shapes.
    ///
    /// Refusals keep the vector path: a non-constant argument, a broadcast
    /// whose width or lane size does not match the consumer's family, or an
    /// FP family (whose lane constants are not integers and whose only
    /// tiled-constant form is the sign mask).
    fn splat_lane_const(
        &mut self,
        expr: &Expr,
        lane_bytes: usize,
        total: usize,
    ) -> Option<IrConst> {
        let Expr::FunctionCall(callee, call_args, _) = expr else {
            return None;
        };
        if call_args.len() != 1 {
            return None;
        }
        let Expr::Identifier(name, _) = self.resolve_callee(callee) else {
            return None;
        };
        let (width, elem) = match name.as_str() {
            "_mm_set1_epi8" => (16, 1),
            "_mm_set1_epi16" => (16, 2),
            "_mm_set1_epi32" => (16, 4),
            "_mm256_set1_epi8" => (32, 1),
            "_mm256_set1_epi16" => (32, 2),
            "_mm256_set1_epi32" => (32, 4),
            "_mm256_set1_epi64x" => (32, 8),
            _ => return None,
        };
        if width != total || elem != lane_bytes {
            return None;
        }
        let value = self.eval_const_expr(&call_args[0])?.to_i64()?;
        Some(match lane_bytes {
            1 => IrConst::I8(value as i8),
            2 => IrConst::I16(value as i16),
            4 => IrConst::I32(value as i32),
            8 => IrConst::I64(value),
            _ => return None,
        })
    }

    /// Lower a call to the generic SIMD family.
    /// Name format: `__lccc_simd{128|256|512}_{i|ps|pd}_{mnemonic}`.
    pub(super) fn lower_lccc_simd(&mut self, name: &str, args: &[Expr]) -> Option<Operand> {
        let rest = name.strip_prefix("__lccc_simd")?;
        let (width_s, rest) = rest.split_once('_')?;
        let (_class_s, mnemonic) = rest.split_once('_')?;
        // Table keys are "<insn><width>" (e.g. vpaddd512); some special forms
        // carry their own suffix (e.g. vinserti32x4_512). Try both.
        let suffixed;
        let (canonical, (class, op, has_imm, nargs)) =
            if let Some(spec) = lccc_simd_lookup(mnemonic) {
                (mnemonic, spec)
            } else {
                suffixed = format!("{}{}", mnemonic, width_s);
                let Some(spec) = lccc_simd_lookup(&suffixed) else {
                    return self.reject_builtin_call(
                        format!("unknown SIMD helper instruction '{mnemonic}' in '{name}'"),
                        args,
                        64,
                    );
                };
                (suffixed.as_str(), spec)
            };
        // The table, not a caller-supplied prototype, owns this contract.
        // Never silently truncate extra operands or hand too few to codegen.
        if args.len() != nargs + 1 {
            return self.reject_builtin_call(
                format!(
                    "'{name}' requires {} arguments including the leading control argument, but {} were provided",
                    nargs + 1,
                    args.len()
                ),
                args,
                64,
            );
        }
        let width = match class {
            LcccSimdClass::Vec128 => 16usize,
            LcccSimdClass::Vec256 => 32,
            LcccSimdClass::Vec512 => 64,
            _ => 0,
        };
        let x86_target = matches!(
            self.target,
            crate::backend::Target::X86_64 | crate::backend::Target::I686
        );
        if !x86_target && !portable_simd_op(op) {
            return self.reject_builtin_call(
                format!(
                    "{} is not available on {}",
                    quoted_subject(name),
                    self.target.triple()
                ),
                args,
                width.max(16),
            );
        }
        // x86 ISA feature permissions are meaningless on AArch64/RISC-V: the
        // portable subset has no x86 encoding to gate.  Keeping the checks
        // x86-only also prevents `check_x86_simd_feature` from diagnosing a
        // missing `-msse2` on a target that has no SSE2 at all.
        if x86_target {
            let feature_requirements = simd_feature_requirements(canonical);
            let uses_avx512 = feature_requirements.iter().any(|(feature, _)| {
                matches!(
                    feature,
                    crate::common::x86_features::X86Feature::Avx512F
                        | crate::common::x86_features::X86Feature::Avx512Bw
                        | crate::common::x86_features::X86Feature::Avx512Dq
                        | crate::common::x86_features::X86Feature::Avx512Vl
                        | crate::common::x86_features::X86Feature::Avx512Vnni
                        | crate::common::x86_features::X86Feature::Avx512BitAlg
                        | crate::common::x86_features::X86Feature::Avx512Vpopcntdq
                        | crate::common::x86_features::X86Feature::Avx512Cd
                        | crate::common::x86_features::X86Feature::Avx512Ifma
                        | crate::common::x86_features::X86Feature::Avx512Vbmi
                        | crate::common::x86_features::X86Feature::Avx512Vbmi2
                        | crate::common::x86_features::X86Feature::Avx512Bf16
                        | crate::common::x86_features::X86Feature::Avx512Fp16
                        | crate::common::x86_features::X86Feature::Avx512Bmm
                        | crate::common::x86_features::X86Feature::Avx512Vp2intersect
                        | crate::common::x86_features::X86Feature::Avx512Er
                        | crate::common::x86_features::X86Feature::Avx512Pf
                )
            });
            if self.target == crate::backend::Target::I686 && uses_avx512 {
                return self.reject_builtin_call(
                    format!(
                        "{} uses an AVX-512 encoding not implemented for i686",
                        quoted_subject(name)
                    ),
                    args,
                    width.max(16),
                );
            }
            for (feature, flag) in feature_requirements {
                self.check_x86_simd_feature(feature, flag, name, args);
            }
        }
        if let Some(result) = self.try_native_packed_fp_helper(op, canonical, &args[1..]) {
            return Some(result);
        }
        // A compile-time immediate is a HARD REQUIREMENT, not a preference.
        // GCC 16.2 says "the last argument must be an 8-bit immediate" and
        // Clang 23.1.5 says "argument ... must be a constant integer"; the
        // x86 backend's `operand_to_imm_i64` silently returns 0 for an SSA
        // `Operand::Value`, so a runtime `vpcmp` predicate used to compile to
        // an EQ compare with NO diagnostic -- a silent miscompile.  Validate
        // the immediate BEFORE evaluating any other operand, so a rejected
        // call cannot leave half-lowered expressions behind.  Constant
        // expressions and enum constants already lower to `Operand::Const`,
        // so only genuinely runtime values are refused.
        let imm_op = if has_imm {
            // An immediate is any integer constant expression. `lower_expr`
            // folds a binary one (`0 - 1`, `1 << 2`) but lowers a unary one
            // to an instruction, so `_mm512_srai_epi32(a, -1)` and a control
            // word written `~0x1b` were refused as "not a constant".
            let op = match self.integer_constant_argument(&args[0]) {
                Some(constant) => Operand::Const(constant),
                None => self.lower_expr(&args[0]),
            };
            // `Operand::Const` alone is not enough: a float, a decimal
            // container or an out-of-i64-range I128 also reaches
            // `operand_to_imm_i64`, whose catch-all arm would silently emit
            // `$0`.  Require an EXACT integer immediate in the i64 domain.
            let runtime_count = count_may_be_runtime(canonical) && matches!(op, Operand::Value(_));
            if !runtime_count && !exact_immediate_operand(&op) {
                return self.reject_builtin_call(
                    immediate_diagnostic(name, "must be a constant integer immediate"),
                    args,
                    width.max(16),
                );
            }
            if !immediate_in_range(canonical, &op) {
                let bits = immediate_bits(canonical).unwrap_or(1);
                let article = if bits == 8 { "an" } else { "a" };
                return self.reject_builtin_call(
                    immediate_diagnostic(name, &format!("must be {article} {bits}-bit immediate")),
                    args,
                    width.max(16),
                );
            }
            if x86_target && compare_predicate_needs_avx(canonical, &op) {
                self.check_x86_simd_feature(
                    crate::common::x86_features::X86Feature::Avx,
                    "-mavx",
                    name,
                    args,
                );
            }
            Some(low_byte_immediate(canonical, op))
        } else {
            None
        };
        // Drop the leading dummy/imm argument; keep exactly nargs real
        // operands; re-append the immediate (if any) as the LAST operand.
        let mut arg_ops: Vec<Operand> = args
            .iter()
            .enumerate()
            .skip(1)
            .take(nargs)
            .map(|(index, arg)| self.lower_typed_x86_builtin_argument(name, arg, index))
            .collect();
        if let Some(op) = imm_op {
            arg_ops.push(op);
        }
        match class {
            LcccSimdClass::Vec128 | LcccSimdClass::Vec256 | LcccSimdClass::Vec512 => {
                let result_alloca = self.fresh_value();
                // Natural alignment for the vector width (Raptor Lake prefers
                // aligned vmovdqa / store-forwarding on 16/32-byte slots).
                let align = match width {
                    64 => 64usize,
                    32 => 32usize,
                    _ => 16usize,
                };
                self.emit(Instruction::Alloca {
                    dest: result_alloca,
                    ty: IrType::Ptr,
                    size: width,
                    align,
                    volatile: false,
                    semantic_volatile: false,
                });
                let dest_val = self.fresh_value();
                self.emit(Instruction::Intrinsic {
                    dest: Some(dest_val),
                    op,
                    dest_ptr: Some(result_alloca),
                    args: arg_ops,
                });
                Some(Operand::Value(result_alloca))
            }
            LcccSimdClass::Scalar => {
                let dest_val = self.fresh_value();
                self.emit(Instruction::Intrinsic {
                    dest: Some(dest_val),
                    op,
                    dest_ptr: None,
                    args: arg_ops,
                });
                Some(Operand::Value(dest_val))
            }
            LcccSimdClass::PtrStore => {
                if arg_ops.is_empty() {
                    return Some(Operand::Const(IrConst::I64(0)));
                }
                let ptr_val = self.operand_to_value(arg_ops[0].clone());
                self.emit(Instruction::Intrinsic {
                    dest: None,
                    op,
                    dest_ptr: Some(ptr_val),
                    args: arg_ops[1..].to_vec(),
                });
                Some(Operand::Const(IrConst::I64(0)))
            }
        }
    }
}

// Keep the enum import used (documentation of classes).
#[allow(dead_code)]
fn _class_doc(c: LcccSimdClass) -> &'static str {
    match c {
        LcccSimdClass::Vec128 => "16-byte vector result",
        LcccSimdClass::Vec256 => "32-byte vector result",
        LcccSimdClass::Vec512 => "64-byte vector result",
        LcccSimdClass::Scalar => "scalar GPR result",
        LcccSimdClass::PtrStore => "store through dest pointer",
    }
}

#[cfg(test)]
mod legacy_permission_tests {
    use super::legacy_simd_feature;
    use crate::common::x86_features::X86Feature as F;

    #[test]
    fn every_generated_helper_prototype_agrees_with_operand_metadata() {
        let mut checked = 0;
        let mut unmapped = std::collections::BTreeSet::new();
        for line in include_str!("../../../include/lcccsimd.h").lines() {
            let line = line.trim();
            if !line.ends_with(");") || line.contains('{') {
                continue;
            }
            let Some((_, rest)) = line.split_once("__lccc_simd") else {
                continue;
            };
            let (name, parameters) = rest.split_once('(').expect("helper prototype");
            let mut fields = name.splitn(3, '_');
            let width = fields.next().expect("width");
            let _kind = fields.next().expect("kind");
            let mnemonic = fields.next().expect("mnemonic");
            let suffixed = format!("{mnemonic}{width}");
            let canonical = if super::lccc_simd_lookup(mnemonic).is_some() {
                mnemonic
            } else {
                suffixed.as_str()
            };
            let Some((_, _, _, operands)) = super::lccc_simd_lookup(canonical) else {
                unmapped.insert(name);
                continue;
            };
            let features = super::simd_feature_requirements(canonical);
            assert!(
                !features.is_empty(),
                "{name} has no ISA permission metadata"
            );
            assert_eq!(parameters.split(',').count(), operands + 1, "{name}");
            checked += 1;
        }
        assert!(checked > 250, "vacuous helper audit: {checked}");
        // Explicit ratchet, not a blanket skip: these historical vector-result
        // AVX512 declarations have no lowering. Valid calls now diagnose;
        // SIMD-TYPE-1 records their removal or supported-contract replacement.
        assert_eq!(
            unmapped,
            std::collections::BTreeSet::from(["512_i_vpcmpeqb512", "512_i_vpcmpeqw512",])
        );
    }

    #[test]
    fn avx512_permissions_are_subset_and_encoding_specific() {
        use crate::common::x86_features::X86Feature as F;
        let cases: &[(&str, &[F])] = &[
            ("vpcmpub128", &[F::Avx512F, F::Avx512Bw, F::Avx512Vl]),
            // AVX-512VL completion: word forms need BW, dword/qword forms do
            // NOT, and every 128/256 EVEX form needs VL. A regression that
            // fell back to `legacy_simd_feature` would answer only `F::Avx`.
            ("vpcmpuw128", &[F::Avx512F, F::Avx512Bw, F::Avx512Vl]),
            ("vpcmpw256", &[F::Avx512F, F::Avx512Bw, F::Avx512Vl]),
            ("vpcmpud128", &[F::Avx512F, F::Avx512Vl]),
            ("vpcmpd256", &[F::Avx512F, F::Avx512Vl]),
            ("vpcmpuq128", &[F::Avx512F, F::Avx512Vl]),
            ("vpcmpq256", &[F::Avx512F, F::Avx512Vl]),
            ("vpcmpud512", &[F::Avx512F]),
            ("vpternlogq256", &[F::Avx512F, F::Avx512Vl]),
            ("vpternlogd512", &[F::Avx512F]),
            (
                "vmovdqu8_maskz_load256",
                &[F::Avx512F, F::Avx512Bw, F::Avx512Vl],
            ),
            ("vmovdqu8_mask_store512", &[F::Avx512F, F::Avx512Bw]),
            ("vpmaxsq512", &[F::Avx512F]),
            ("vpabsq512", &[F::Avx512F]),
            ("vpcmpeqb512", &[F::Avx512F, F::Avx512Bw]),
            ("vpcmpeqw512", &[F::Avx512F, F::Avx512Bw]),
            ("vpcmpgtb512", &[F::Avx512F, F::Avx512Bw]),
            ("vpcmpgtw512", &[F::Avx512F, F::Avx512Bw]),
            ("vpopcntw512", &[F::Avx512F, F::Avx512BitAlg]),
            ("vpopcntq512", &[F::Avx512F, F::Avx512Vpopcntdq]),
            ("vpdpbusd512", &[F::Avx512F, F::Avx512Vnni]),
            ("vfmadd231ps512", &[F::Avx512F]),
            ("vcastsi512_256", &[F::Avx512F]),
            // SA-03: digit-less EVEX loads/stores must not answer F::Avx.
            ("vmovdqu64_load", &[F::Avx512F]),
            ("vmovdqu64_store", &[F::Avx512F]),
            // SA-04: GCC 16.2 avx512bwintrin.h owns the shuffle twins.
            ("vpshuflw512", &[F::Avx512F, F::Avx512Bw]),
            ("vpshufhw512", &[F::Avx512F, F::Avx512Bw]),
            // GCC 16.2 avx512dqintrin.h owns the zmm half insert/extract
            // forms; the mechanical header sweep found exactly six.
            ("vextracti32x8_512", &[F::Avx512F, F::Avx512Dq]),
            ("vextracti64x2_512", &[F::Avx512F, F::Avx512Dq]),
            ("vextracti64x2_maskz512", &[F::Avx512F, F::Avx512Dq]),
            ("vinserti32x8_512", &[F::Avx512F, F::Avx512Dq]),
            ("vinserti64x2_512", &[F::Avx512F, F::Avx512Dq]),
            ("vinserti64x2_maskz512", &[F::Avx512F, F::Avx512Dq]),
            ("vfmadd231ps256", &[F::Fma]),
            ("vfmsub231ps256", &[F::Fma]),
            ("vfnmadd231pd256", &[F::Fma]),
            ("vfnmsub231pd256", &[F::Fma]),
            ("vfmaddsub231ps256", &[F::Fma]),
            ("vfmsubadd231ps256", &[F::Fma]),
            ("vcvtpd2ps256", &[F::Avx]),
        ];
        for (mnemonic, want) in cases {
            let got: Vec<_> = super::simd_feature_requirements(mnemonic)
                .into_iter()
                .map(|(feature, _)| feature)
                .collect();
            assert_eq!(got.as_slice(), *want, "{mnemonic}");
        }
    }

    #[test]
    fn source_instruction_not_result_width_owns_permission() {
        for (mnemonic, feature) in [
            ("minps128", F::Sse),
            ("cvtpd2ps128", F::Sse2),
            ("haddps128", F::Sse3),
            ("roundps128", F::Sse41),
            ("vcvtpd2ps256", F::Avx),
            ("vextractf128", F::Avx),
            ("vcvtph2ps256", F::F16c),
            ("vcvtps2ph256", F::F16c),
            ("cvtph2ps128", F::F16c),
            ("cvtps2ph128", F::F16c),
            ("vpermilps128", F::Avx),
            ("vpblendd256", F::Avx2),
            ("vpblendd128", F::Avx2),
            ("fmadd132ps128", F::Fma),
        ] {
            assert_eq!(legacy_simd_feature(mnemonic).unwrap().0, feature);
        }
        assert!(legacy_simd_feature("vcvtpd2ps512").is_none());
    }
}

#[cfg(test)]
mod portable_subset_tests {
    use super::{LcccSimdClass, lccc_simd_lookup, portable_simd_op, simd_feature_requirements};
    use crate::ir::reexports::IntrinsicOp as O;

    /// The allowlist is ONE instruction wide by design.  Adding a second op
    /// requires a new proof that all four backends implement it; a silent
    /// widening of the gate would let an x86-only encoding through to
    /// AArch64/RISC-V as a no-op or a wrong answer.
    #[test]
    fn pmovmskb128_is_the_only_portable_helper_and_is_exactly_scalar() {
        assert_eq!(
            lccc_simd_lookup("pmovmskb128"),
            Some((LcccSimdClass::Scalar, O::Pmovmskb128, false, 1))
        );
        assert!(portable_simd_op(O::Pmovmskb128));
        // The x86 ISA permission is still required on x86-64/i686.
        assert!(!simd_feature_requirements("pmovmskb128").is_empty());
        // Near misses: same semantic family, different widths or encodings,
        // plus a memory-writing blend.  None has a four-ISA lowering.
        for op in [
            O::MovemaskPs128,
            O::MovemaskPd128,
            O::MovemaskPs256,
            O::Pmovmskb256,
            O::BlendvPs128,
            O::Setzero128,
            O::Pand128,
            O::VecCmpI8x16,
        ] {
            assert!(!portable_simd_op(op), "{op:?} must stay x86-only");
        }
    }

    /// `portable_simd_op` is a PURE predicate over the op, so the target gate
    /// cannot be widened by a target-dependent branch.  Probe a batch of
    /// unrelated ops to make the "one instruction wide" claim non-vacuous.
    #[test]
    fn portable_allowlist_is_fail_closed_for_unrelated_intrinsics() {
        for op in [
            O::Aesenc128,
            O::Crc32_64,
            O::SqrtF64,
            O::Pause,
            O::VecLoadI32x4,
            O::VecStoreI32x4,
            O::LoadF64x2,
            O::Storeldi128,
        ] {
            assert!(!portable_simd_op(op), "{op:?} must stay x86-only");
        }
    }
}

#[cfg(test)]
mod immediate_diagnostic_tests {
    use super::{
        compare_predicate_needs_avx, count_may_be_runtime, exact_immediate_operand, immediate_bits,
        immediate_diagnostic, immediate_in_range, immediate_is_low_byte, intrinsic_subject,
        lccc_simd_lookup, low_byte_immediate, quoted_subject,
    };
    use crate::ir::reexports::{IrConst as C, Operand, Value};

    /// The rejected-immediate message never names an internal helper: a public
    /// wrapper such as `_cvtss_sh` lowers to `__lccc_simd128_ps_cvtps2ph128`,
    /// which the user did not write. A user-written callee is still named.
    #[test]
    fn rejected_immediate_message_hides_internal_helpers() {
        let helper = "__lccc_simd128_ps_cvtps2ph128";
        let msg = immediate_diagnostic(helper, "must be an 8-bit immediate");
        assert_eq!(msg, "the last argument must be an 8-bit immediate");
        assert!(!msg.contains("__lccc_"), "{msg}");
        let msg = immediate_diagnostic(helper, "must be a constant integer immediate");
        assert_eq!(
            msg,
            "the last argument must be a constant integer immediate"
        );
        assert_eq!(
            immediate_diagnostic("_mm_sha1rnds4_epu32", "must be a 2-bit immediate"),
            "the last argument to '_mm_sha1rnds4_epu32' must be a 2-bit immediate"
        );
        assert_eq!(intrinsic_subject(helper), "the intrinsic");
        assert_eq!(quoted_subject(helper), "the intrinsic");
        assert_eq!(quoted_subject("_mm_add_ps"), "'_mm_add_ps'");
        assert_eq!(
            intrinsic_subject("_mm512_cmpeq_epi8_mask"),
            "`_mm512_cmpeq_epi8_mask`"
        );
    }

    /// GCC 16.2 / Clang 23.1.5 hard-error on a runtime `vpcmp` predicate;
    /// LCCC used to emit `$0` with no diagnostic.  The gate must accept every
    /// EXACT integer immediate and refuse every value that the x86 backend's
    /// `operand_to_imm_i64` would silently turn into zero.
    #[test]
    fn exact_immediate_operand_accepts_only_exact_integers() {
        for c in [
            C::I8(-1),
            C::I8(7),
            C::I16(-128),
            C::I16(32767),
            C::I32(i32::MIN),
            C::I32(i32::MAX),
            C::I64(i64::MIN),
            C::I64(i64::MAX),
            C::I128(i64::MIN as i128),
            C::I128(i64::MAX as i128),
            C::Zero,
        ] {
            assert!(
                exact_immediate_operand(&Operand::Const(c)),
                "{c:?} is an exact i64 immediate"
            );
        }
        for c in [
            C::I128(i128::from(i64::MAX) + 1),
            C::I128(i128::from(i64::MIN) - 1),
            C::F32(0.0),
            C::F64(0.0),
            C::D32(0),
            C::D64(0),
            C::LongDouble(0.0, [0u8; 16]),
        ] {
            assert!(
                !exact_immediate_operand(&Operand::Const(c)),
                "{c:?} must NOT become a silent $0"
            );
        }
        assert!(!exact_immediate_operand(&Operand::Value(Value(0))));
        assert!(!exact_immediate_operand(&Operand::Value(Value(u32::MAX))));
    }

    /// The one-bit lane selector of `vinsertf128`/`vextractf128` must be 0 or 1.
    /// GCC 16.2 rejects anything else, so every spelling of the mnemonic is
    /// pinned here, along with a value just past each boundary.
    #[test]
    fn lane_selector_accepts_only_zero_and_one() {
        for mn in [
            "vinsertf128",
            "vinsertf128ps",
            "vinsertf128pd",
            "vextractf128",
            "vextractf128ps",
            "vextractf128pd",
        ] {
            for v in [0i64, 1] {
                assert!(
                    immediate_in_range(mn, &Operand::Const(C::I64(v))),
                    "{mn} selector {v} is a valid lane"
                );
            }
            for v in [-1i64, 2, 3, 4, i64::MAX, i64::MIN] {
                assert!(
                    !immediate_in_range(mn, &Operand::Const(C::I64(v))),
                    "{mn} selector {v} must be rejected"
                );
            }
        }
    }

    /// A mnemonic without a width contract is unconstrained, so the rule
    /// cannot leak onto unrelated immediates.
    #[test]
    fn lane_selector_leaves_other_immediates_alone() {
        for mn in ["vshufps256", "vinserti128", "shufps128", "vpsllvd512"] {
            assert_eq!(immediate_bits(mn), None, "{mn} has no width contract");
            assert!(
                immediate_in_range(mn, &Operand::Const(C::I64(255))),
                "{mn} is not governed by a narrower width"
            );
        }
    }

    /// GCC 16.2's range for every helper with one, by the largest constant
    /// the public intrinsic takes (the comment over `immediate_bits` says
    /// how it was measured): the largest is accepted, the next is not, and
    /// neither is -1 nor a constant past the byte.
    #[test]
    fn every_ranged_immediate_has_the_width_gcc_enforces() {
        let widths: [(u32, &[&str]); 6] = [
            (
                1,
                &[
                    "vinsertf128",
                    "vextractf128",
                    "vextracti32x8_512",
                    "vextracti64x4_512",
                    "vextracti64x4_maskz512",
                    "vinserti32x8_512",
                    "vinserti64x4_512",
                ],
            ),
            (
                2,
                &[
                    "blendpd128",
                    "extractps128",
                    "vextracti32x4_512",
                    "vextracti32x4_maskz512",
                    "vextracti64x2_512",
                    "vextracti64x2_maskz512",
                    "vinserti32x4_512",
                    "vinserti32x4_maskz512",
                    "vinserti64x2_512",
                    "vinserti64x2_maskz512",
                ],
            ),
            (
                3,
                &[
                    "vpcmpb128",
                    "vpcmpw256",
                    "vpcmpd512",
                    "vpcmpq128",
                    "vpcmpub256",
                    "vpcmpuw512",
                    "vpcmpud128",
                    "vpcmpuq512",
                ],
            ),
            (
                4,
                &[
                    "blendps128",
                    "roundpd128",
                    "roundps128",
                    "vblendpd256",
                    "vroundpd256",
                    "vroundps256",
                ],
            ),
            (5, &["cmpps128", "cmppd128", "vcmpps256", "vcmppd256"]),
            (
                8,
                &[
                    "dppd128",
                    "dpps128",
                    "insertps128",
                    "vblendps256",
                    "vdpps256",
                    "vpalignr512",
                    "valignq512",
                    "valignd512",
                    "vpblendd128",
                    "vpblendd256",
                    "vpclmulqdq512",
                    "vperm2f128",
                    "vpermilpd256",
                    "vpermilps256",
                    "vpshufd512",
                    "vpshufhw512",
                    "vpshuflw512",
                ],
            ),
        ];
        for (bits, mnemonics) in widths {
            for mn in mnemonics {
                assert_eq!(immediate_bits(mn), Some(bits), "{mn}");
                let (_, _, has_imm, _) = lccc_simd_lookup(mn).expect(mn);
                assert!(has_imm, "{mn} has an immediate");
                let top = (1i64 << bits) - 1;
                for value in [0, top] {
                    assert!(
                        immediate_in_range(mn, &Operand::Const(C::I64(value))),
                        "{mn} takes {value}"
                    );
                }
                for value in [top + 1, 256, 0x1e4, -1, i64::MIN, i64::MAX] {
                    assert!(
                        !immediate_in_range(mn, &Operand::Const(C::I64(value))),
                        "{mn} refuses {value}"
                    );
                }
            }
        }
    }

    /// Every helper with an immediate has a contract, and one only: a
    /// width, the low byte of any `int`, or a count that may be a value of
    /// the running program. A helper added without one would take whatever
    /// constant the call names and leave it to the instruction, which is
    /// how sixty of them were found.
    #[test]
    fn every_helper_with_an_immediate_has_exactly_one_contract() {
        let header = include_str!("../../../include/lcccsimd.h");
        let mut with_immediate = std::collections::BTreeSet::new();
        for word in header.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            let Some(rest) = word.strip_prefix("__lccc_simd") else {
                continue;
            };
            // `128_ps_blendps128`: the mnemonic is the longest tail the
            // table knows.
            let found = rest
                .match_indices('_')
                .map(|(at, _)| &rest[at + 1..])
                .find(|tail| lccc_simd_lookup(tail).is_some());
            if let Some(mnemonic) = found
                && lccc_simd_lookup(mnemonic).is_some_and(|(_, _, has_imm, _)| has_imm)
            {
                with_immediate.insert(mnemonic);
            }
        }
        // The spellings of the table the generated header does not use:
        // aliases, and the two helpers `avx2intrin.h` spells itself.
        for mnemonic in [
            "vcmpps512",
            "vcmppd512",
            "vextractf128ps",
            "vextractf128pd",
            "vinsertf128ps",
            "vinsertf128pd",
            "vperm2f128ps",
            "vperm2f128pd",
            "vpermilps128",
            "vpternlogq128",
            "vpternlogq256",
            "vpblendd128",
            "vpblendd256",
        ] {
            assert!(
                lccc_simd_lookup(mnemonic).is_some_and(|(_, _, has_imm, _)| has_imm),
                "{mnemonic}"
            );
            with_immediate.insert(mnemonic);
        }
        // 94 as this is written; fewer means the header was not read.
        assert!(
            with_immediate.len() >= 94,
            "the header was read: {} helpers",
            with_immediate.len()
        );
        for mnemonic in with_immediate {
            let contracts = [
                immediate_bits(mnemonic).is_some(),
                immediate_is_low_byte(mnemonic),
                count_may_be_runtime(mnemonic),
            ];
            assert_eq!(
                contracts.iter().filter(|held| **held).count(),
                1,
                "{mnemonic}: width, low byte, runtime count = {contracts:?}"
            );
        }
    }

    /// Only an element shift's count may be a value of the running program,
    /// and every such helper is one the table declares with an immediate.
    #[test]
    fn only_the_512_bit_element_shifts_take_a_runtime_count() {
        for direction in ["sll", "srl", "sra"] {
            for lane in ["w", "d", "q"] {
                let mnemonic = format!("vp{direction}{lane}512");
                assert!(count_may_be_runtime(&mnemonic), "{mnemonic}");
                let (_, _, has_imm, operands) = lccc_simd_lookup(&mnemonic).expect(&mnemonic);
                assert!(has_imm && operands == 1, "{mnemonic}");
            }
        }
        for mnemonic in [
            "vpshufd512",
            "vpshuflw512",
            "vpternlogd512",
            "vpalignr512",
            "valignq512",
            "valignd512",
            "vcmpps512",
            "cmpps128",
            "vpsllvd512",
        ] {
            assert!(!count_may_be_runtime(mnemonic), "{mnemonic}");
        }
    }

    /// GCC takes any `int` for the floating-point shuffles and the ternary
    /// logic and encodes its low byte; every other immediate goes through
    /// as it stands (and is refused where it does not fit).
    #[test]
    fn a_shuffle_and_a_ternary_function_take_the_low_byte_of_their_constant() {
        for mnemonic in [
            "shufps128",
            "shufpd128",
            "vshufps256",
            "vshufpd256",
            "vpternlogd128",
            "vpternlogq256",
            "vpternlogd512",
            "vpternlogq512",
        ] {
            assert!(immediate_is_low_byte(mnemonic), "{mnemonic}");
            let (_, _, has_imm, _) = lccc_simd_lookup(mnemonic).expect(mnemonic);
            assert!(has_imm, "{mnemonic}");
            for (value, encoded) in [
                (0i64, 0i64),
                (0xe4, 0xe4),
                (255, 255),
                (256, 0),
                (0x1e4, 0xe4),
            ] {
                assert_eq!(
                    low_byte_immediate(mnemonic, Operand::Const(C::I32(value as i32))),
                    Operand::Const(C::I64(encoded)),
                    "{mnemonic} {value}"
                );
            }
            assert_eq!(
                low_byte_immediate(mnemonic, Operand::Const(C::I64(-1))),
                Operand::Const(C::I64(255))
            );
        }
        for mnemonic in [
            "vpshufd512",
            "vpblendd256",
            "cmpps128",
            "vpalignr512",
            "vpslld512",
        ] {
            assert!(!immediate_is_low_byte(mnemonic), "{mnemonic}");
            assert_eq!(
                low_byte_immediate(mnemonic, Operand::Const(C::I32(256))),
                Operand::Const(C::I32(256)),
                "{mnemonic}"
            );
        }
        // VALIGNQ/VALIGND canonicalise to the bits the instruction counts
        // (SDM imm8[2:0]/imm8[3:0]; runtime-verified against GCC 16.2 across
        // all 256 immediates by pr1238_align_blend).  256 and 263 share the
        // counted bits with 0 and 7.
        assert_eq!(
            low_byte_immediate("valignq512", Operand::Const(C::I32(256))),
            Operand::Const(C::I64(0)),
            "valignq512 256"
        );
        assert_eq!(
            low_byte_immediate("valignq512", Operand::Const(C::I32(263))),
            Operand::Const(C::I64(7)),
            "valignq512 263"
        );
        assert_eq!(
            low_byte_immediate("valignd512", Operand::Const(C::I32(256))),
            Operand::Const(C::I64(0)),
            "valignd512 256"
        );
        assert_eq!(
            low_byte_immediate("valignd512", Operand::Const(C::I32(271))),
            Operand::Const(C::I64(15)),
            "valignd512 271"
        );
        // A count of the running program is no constant to cut.
        assert_eq!(
            low_byte_immediate("shufps128", Operand::Value(Value(3))),
            Operand::Value(Value(3))
        );
    }

    /// The packed floating-point compares have 32 predicates at every width
    /// (GCC 16.2: "the last argument must be a 5-bit immediate").
    #[test]
    fn compare_predicates_are_five_bits() {
        for mn in [
            "cmpps128",
            "cmppd128",
            "vcmpps256",
            "vcmppd256",
            "vcmpps512",
            "vcmppd512",
        ] {
            assert_eq!(immediate_bits(mn), Some(5), "{mn}");
            for v in [0i64, 7, 8, 31] {
                assert!(
                    immediate_in_range(mn, &Operand::Const(C::I64(v))),
                    "{mn} {v}"
                );
            }
            for v in [-1i64, 32, 255, i64::MAX] {
                assert!(
                    !immediate_in_range(mn, &Operand::Const(C::I64(v))),
                    "{mn} {v}"
                );
            }
        }
    }

    /// Predicates 8 to 31 have no legacy SSE encoding: the 128-bit compare
    /// needs AVX for them, and for nothing else. The 256- and 512-bit
    /// compares need their vector class whatever the predicate.
    #[test]
    fn only_the_vex_predicates_of_a_128_bit_compare_need_avx() {
        for mn in ["cmpps128", "cmppd128"] {
            for v in 0i64..8 {
                assert!(
                    !compare_predicate_needs_avx(mn, &Operand::Const(C::I64(v))),
                    "{mn} {v}"
                );
            }
            for v in 8i64..32 {
                assert!(
                    compare_predicate_needs_avx(mn, &Operand::Const(C::I64(v))),
                    "{mn} {v}"
                );
            }
            assert!(!compare_predicate_needs_avx(mn, &Operand::Value(Value(0))));
        }
        for mn in ["vcmpps256", "vcmppd256", "shufps128", "shufpd128"] {
            assert!(
                !compare_predicate_needs_avx(mn, &Operand::Const(C::I64(13))),
                "{mn}"
            );
        }
    }

    /// Every lookup row that declares `has_imm` must have its leading control
    /// argument checked.  A row added later without the flag would bypass the
    /// diagnostic; pin the mask-compare predicate family explicitly.
    #[test]
    fn mask_compare_predicates_are_declared_as_immediates() {
        use super::lccc_simd_lookup;
        for mnemonic in [
            "vpcmpb128",
            "vpcmpub256",
            "vpcmpw128",
            "vpcmpuw256",
            "vpcmpd128",
            "vpcmpud256",
            "vpcmpq128",
            "vpcmpuq256",
            "vpcmpb512",
            "vpcmpub512",
            "vpcmpw512",
            "vpcmpuw512",
            "vpcmpd512",
            "vpcmpud512",
            "vpcmpq512",
            "vpcmpuq512",
        ] {
            let (_, _, has_imm, nargs) = lccc_simd_lookup(mnemonic)
                .unwrap_or_else(|| panic!("{mnemonic} must be in the dispatch table"));
            assert!(has_imm, "{mnemonic} predicate must be a checked immediate");
            assert_eq!(nargs, 2, "{mnemonic} takes exactly a and b");
        }
    }
}
