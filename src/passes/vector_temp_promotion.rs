//! Late cleanup for pointer-backed SIMD values.
//!
//! LCCC's C intrinsic lowering represents a 128/256-bit vector value by the
//! address of a stack home.  Source assignments consequently tend to leave
//! this shape in late IR:
//!
//! ```text
//!   %tmp = alloca 32, align 32
//!   intrinsic op(...), dest_ptr = %tmp
//!   memcpy %var, %tmp, 32
//! ```
//!
//! This module performs three related, deliberately conservative cleanups:
//!
//! 1. write a full-width intrinsic result directly to `%var` and remove the
//!    temporary/copy;
//! 2. forward a direct SIMD load's source into a compatible pointer-backed
//!    vector consumer when intervening memory effects cannot change it;
//! 3. relax unobservable alignment above 16 bytes to the cheapest alignment
//!    required by the remaining uses.  Most vector homes become ordinary
//!    stack slots; operations such as `movntdq` retain their mandatory 16-byte
//!    alignment without paying the >16-byte runtime-addressing cost.
//!
//! Correctness is fail-closed.  Unequal SSA IDs are not an alias proof,
//! pointer-derived aliases are followed, atomics/fences/volatile accesses are
//! forwarding barriers, and only explicitly classified intrinsic arguments
//! may consume forwarded vector bytes.  Keeping the intrinsic signature table
//! here small and explicit is intentional: an unknown operation loses an
//! optimization rather than changing the program.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::{AddressSpace, IrType};
use crate::ir::instruction::Instruction;
use crate::ir::instruction::{replace_values_in_inst_map, replace_values_in_terminator_map};
use crate::ir::intrinsics::IntrinsicOp;
use crate::ir::reexports::{BasicBlock, IrConst, IrFunction, IrModule, Operand, Value};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug)]
struct AllocaInfo {
    block: usize,
    instruction: usize,
    size: usize,
    /// Declared alignment of the home, needed to decide whether a write that
    /// is re-pointed at it still satisfies the producer's alignment contract.
    align: usize,
    volatile: bool,
    semantic_volatile: bool,
}

fn map_capacity(func: &IrFunction) -> usize {
    let cached = func.next_value_id as usize;
    if cached != 0 {
        return cached.clamp(8, 4096);
    }
    func.blocks
        .iter()
        .map(|block| block.instructions.len())
        .sum::<usize>()
        .clamp(8, 4096)
}

fn collect_allocas(func: &IrFunction) -> FxHashMap<u32, AllocaInfo> {
    let mut allocas =
        FxHashMap::with_capacity_and_hasher((map_capacity(func) / 8).max(8), Default::default());
    for (block_idx, block) in func.blocks.iter().enumerate() {
        for (instruction_idx, inst) in block.instructions.iter().enumerate() {
            if let Instruction::Alloca {
                dest,
                size,
                align,
                volatile,
                semantic_volatile,
                ..
            } = inst
            {
                allocas.insert(
                    dest.0,
                    AllocaInfo {
                        block: block_idx,
                        instruction: instruction_idx,
                        size: *size,
                        align: *align,
                        volatile: *volatile,
                        semantic_volatile: *semantic_volatile,
                    },
                );
            }
        }
    }
    allocas
}

/// Explicit pointer-backed conversion/cast results omitted by the legacy
/// register-value home table. Keep widths local to the audited temp contract;
/// this is not a blanket purity or argument-access classification.
fn temp_result_width(op: IntrinsicOp) -> Option<usize> {
    use IntrinsicOp::*;
    match op {
        CvtPs2Ep32_128 | CvtEp32ToPs128 | CvttPs2Ep32_128 | CvtPs2Pd128 | CvtPd2Ps128
        | CvtPd2Ep32_128 | CvtEp32ToPd128 | CvttPd2Ep32_128 | CvtPd2Ps256 | CvtPd2Ep32_256
        | CvttPd2Ep32_256 | CvtPh2Ps128 | CvtPs2Ph128 | CvtPs2Ph256 => Some(16),
        CvtPs2Ep32_256 | CvtEp32ToPs256 | CvttPs2Ep32_256 | CvtPs2Pd256 | CvtEp32ToPd256
        | CvtPd2Ps512 | CvtPd2Ep32_512 | CvttPd2Ep32_512 | Cast512to256 | VpermilPd256
        | CvtPh2Ps256 => Some(32),
        Loadu512 | CvtPs2Pd512 | CvtEp32_2Ps512 | CvtPs2Ep32_512 | CvttPs2Ep32_512
        | CvtEp32_2Pd512 | Zext128to512 | Cast128to512 | Cast256to512 => Some(64),
        _ => op.vector_result_width().map(|width| width as usize),
    }
}

/// Direct, full-width loads for which `args[0]` denotes exactly the bytes
/// written to `dest_ptr`.  Offset, masked and partial loads are excluded.
pub(super) fn direct_vector_load_width(op: IntrinsicOp) -> Option<usize> {
    match op {
        IntrinsicOp::Loaddqu => Some(16),
        IntrinsicOp::Loadu512 => Some(64),
        IntrinsicOp::Loadu256
        | IntrinsicOp::Load256
        | IntrinsicOp::LoaduPs256
        | IntrinsicOp::LoaduPd256 => Some(32),
        _ => None,
    }
}

/// Width of a pointer-backed vector operand at an intrinsic argument position.
///
/// This is both a type-safety gate for load forwarding and part of alignment
/// relaxation.  Address operands (for example the base of `LoadF64x4`) are
/// deliberately not vector-value operands even though the backend also reads
/// memory through them.  Scalar/immediate positions are likewise excluded.
pub(crate) fn pointer_vector_arg_width(op: IntrinsicOp, index: usize) -> Option<usize> {
    if matches!(op, IntrinsicOp::AvxWiden(_)) {
        return (index == 0).then_some(16);
    }
    if let IntrinsicOp::AvxTest(test) = op {
        return (index < 2).then_some(test.width());
    }
    use IntrinsicOp as O;

    // Load256 is a valid full-width producer, but its source carries a 32-byte
    // alignment contract.  It must not become an arbitrary forwarded memory
    // operand (nor make alignment relaxation believe the source is unaligned-
    // safe) merely because the current backend happens to stage it through a
    // register.
    if op == O::Load256 {
        return None;
    }
    if let Some(width) = direct_vector_load_width(op) {
        return (index == 0).then_some(width);
    }
    match op {
        // Exact source widths, deliberately independent of result widths.
        O::CvtPs2Ep32_128
        | O::CvtEp32ToPs128
        | O::CvttPs2Ep32_128
        | O::CvtPs2Pd128
        | O::CvtPd2Ps128
        | O::CvtPd2Ep32_128
        | O::CvtEp32ToPd128
        | O::CvttPd2Ep32_128
        | O::CvtSs2Si128
        | O::CvtSd2Si128
        | O::CvttSs2Si128
        | O::CvttSd2Si128
        | O::CvtPs2Pd256
        | O::CvtEp32ToPd256
        | O::CvtPh2Ps256
        | O::Zext128to512
        | O::Cast128to512
        | O::CvtPh2Ps128
        | O::CvtPs2Ph128 => return (index == 0).then_some(16),
        O::CvtPs2Ep32_256
        | O::CvtEp32ToPs256
        | O::CvttPs2Ep32_256
        | O::CvtPd2Ps256
        | O::CvtPd2Ep32_256
        | O::CvttPd2Ep32_256
        | O::CvtPs2Ph256
        | O::CvtPs2Pd512
        | O::CvtEp32_2Pd512
        | O::Cast256to512
        | O::VpermilPd256 => return (index == 0).then_some(32),
        O::CvtPd2Ps512
        | O::CvtEp32_2Ps512
        | O::CvtPs2Ep32_512
        | O::CvttPs2Ep32_512
        | O::CvtPd2Ep32_512
        | O::CvttPd2Ep32_512
        | O::Cast512to256
        | O::Storeu512 => return (index == 0).then_some(64),
        // Mixed-width AVX lane construction/casts.
        O::Broadcast128to256 | O::Zext128to256 => {
            return (index == 0).then_some(16);
        }
        O::Cast256to128 => return (index == 0).then_some(32),
        O::Insert128to256 => {
            return match index {
                0 => Some(32),
                1 => Some(16),
                _ => None,
            };
        }
        // 128->256-bit widening extensions read a 128-bit source.
        O::Pmovzxbw256
        | O::Pmovzxbd256
        | O::Pmovzxwd256
        | O::Pmovsxbw256
        | O::Pmovsxbd256
        | O::Pmovsxwd256 => {
            return (index == 0).then_some(16);
        }
        _ => {}
    }

    pointer_vector_arg_width_consumer(op, index)
}

/// Width table for consumer operands, separate from the source-width cases above.
fn pointer_vector_arg_width_consumer(op: IntrinsicOp, index: usize) -> Option<usize> {
    use IntrinsicOp as O;
    // AVX-512 / AVX-512VL `vpcmp*` mask compares.  args[0] and args[1] are
    // the two pointer-backed vector operands; args[2] is a scalar predicate
    // immediate and MUST NOT be classified as vector bytes (forwarding a
    // load into it would replace `$imm` with an address).  The single
    // `IntrinsicOp::mask_compare_vector_width` table is shared with the
    // alignment-relaxation predicate and the x86 emitter; the mask-facts
    // constant-image folder has its own lane-shape table that a source-level
    // parity unit test pins to this same opcode set.
    //
    // Classifying these positions is what lets the audited
    // `fuse_vector_loads` alias proof forward a `_mm_loadu_si128` /
    // `_mm256_loadu_si256` / `_mm512_loadu_si512` source directly into the
    // consumer, removing the vector HOME roundtrip for every runtime mask
    // compare.  EVEX memory operands carry NO alignment contract, so
    // `intrinsic_arg_required_alignment` also correctly reports `Some(0)`
    // for them.
    if let Some(width) = op.mask_compare_vector_width() {
        return (index < 2).then_some(width);
    }
    let width = match op {
        // 128-bit FP destructive two-operand consumers (add/sub/mul/div/min/max
        // in ps/pd/sd/ss): both operands are 16-byte vector slots.  Shared
        // predicate rather than a third copy of the op list.  Leaving them out
        // kept the slot traffic their neighbours avoid: measured on the SSE2
        // codegen matrix, `minpd`/`maxpd`/`divpd` needed 19-20 instructions
        // against 14 for the identical `addpd` kernel, and `shufps`/`cmppd`
        // 34 against 12.
        _ if op.is_sse_fp_128_destructive_binary() => 16,

        // 128-bit stores and scalar extract/reduction consumers.
        O::Storedqu
        | O::Storeldi128
        | O::Movntdq
        | O::Movntpd
        | O::Movntps
        | O::Pmovmskb128
        | O::Cvtsi128Si32
        | O::Cvtsi128Si64
        | O::HorizontalAddF64x2
        | O::HorizontalAddI32x4
        | O::Pabsb128
        | O::Pabsw128
        | O::Pabsd128
        | O::Pmovzxbw128
        | O::Pmovzxwd128
        | O::Aesimc128 => {
            return (index == 0).then_some(16);
        }

        // Scalar conversions and unary SSE forms read one 128-bit vector.
        // Keep the scalar/immediate positions out of this width contract.
        O::CvtSi2Ss128
        | O::CvtSi2Sd128
        | O::CvtSi2Ss64_128
        | O::CvtSi2Sd64_128
        | O::Cvtsd2Si64
        | O::Cvtss2Si64
        | O::MovemaskPs128
        | O::MovemaskPd128
        | O::SqrtPs128
        | O::RcpPs128
        | O::RsqrtPs128
        | O::RcpSs128
        | O::RsqrtSs128
        | O::SqrtPd128 => {
            return (index == 0).then_some(16);
        }

        // Unary FP forms: exactly one 16-byte vector slot, at index 0.  Kept
        // out of the two-operand arm above so an operand index the op does not
        // have can never be reported as a forwardable vector (that would let
        // load forwarding forward an unrelated value).
        O::SqrtSs128
        | O::Movddup128
        | O::Movsldup128
        | O::Movshdup128
        | O::CvtPs2Pd128
        | O::CvtPd2Ps128 => {
            return (index == 0).then_some(16);
        }

        // Unary 128-bit vector + immediate forms.
        O::Aeskeygenassist128
        | O::Pslldqi128
        | O::Psrldqi128
        | O::Psllqi128
        | O::Psrlqi128
        | O::Psllwi128
        | O::Psrlwi128
        | O::Psrawi128
        | O::Psradi128
        | O::Pslldi128
        | O::Psrldi128
        | O::Pshufd128
        | O::Pshuflw128
        | O::Pshufhw128
        | O::Pextrw128
        | O::Pextrd128
        | O::Pextrb128
        | O::Pextrq128
        | O::Pinsrw128
        | O::Pinsrd128
        | O::Pinsrb128
        | O::Pinsrq128 => {
            return (index == 0).then_some(16);
        }

        // Binary 128-bit vector operations.  Operations with an immediate
        // have that immediate after the two vector operands.
        O::Pcmpeqb128
        | O::Pcmpeqd128
        | O::Psubusb128
        | O::Psubsb128
        | O::Por128
        | O::Pand128
        | O::Pxor128
        | O::AndPs128
        | O::AndnPs128
        | O::OrPs128
        | O::XorPs128
        | O::AndPd128
        | O::AndnPd128
        | O::OrPd128
        | O::XorPd128
        | O::CmpPs128
        | O::CmpPd128
        | O::ShufPs128
        | O::ShufPd128
        | O::UnpcklPs128
        | O::UnpckhPs128
        | O::UnpcklPd128
        | O::UnpckhPd128
        | O::HaddPs128
        | O::HsubPs128
        | O::AddsubPs128
        | O::HaddPd128
        | O::HsubPd128
        | O::AddsubPd128
        | O::Movss128
        | O::Movsd128
        | O::CvtSs2Sd128
        | O::CvtSd2Ss128
        | O::Pmuludq128
        | O::Pmuldq128
        | O::Pmulld128
        | O::Paddw128
        | O::Psubw128
        | O::Paddb128
        | O::Psubb128
        | O::Psubusw128
        | O::Psadbw128
        | O::Pmullw128
        | O::Pmaddubsw128
        | O::Phaddw128
        | O::Phaddd128
        | O::Phsubw128
        | O::Phsubd128
        | O::Phaddsw128
        | O::Phsubsw128
        | O::Psignb128
        | O::Psignw128
        | O::Psignd128
        | O::Pmulhrsw128
        | O::Pshufb128
        | O::Palignr128
        | O::Pmaxub128
        | O::Pminub128
        | O::Pblendw128
        | O::Pclmulqdq128
        | O::Sha1rnds4128
        | O::Sha1nexte128
        | O::Sha1msg1128
        | O::Sha1msg2128
        | O::Sha256msg1128
        | O::Sha256msg2128
        | O::Aesenc128
        | O::Aesenclast128
        | O::Aesdec128
        | O::Aesdeclast128
        | O::Psllw128
        | O::Psrlw128
        | O::Pslld128
        | O::Psllq128
        | O::Psrld128
        | O::Psrlq128
        | O::Psraw128
        | O::Psrad128
        | O::Pmulhw128
        | O::Pmaddwd128
        | O::Pcmpgtw128
        | O::Pcmpgtb128
        | O::Paddd128
        | O::Psubd128
        | O::Packssdw128
        | O::Packsswb128
        | O::Packuswb128
        | O::Punpcklbw128
        | O::Punpckhbw128
        | O::Punpcklwd128
        | O::Punpckhwd128
        | O::Paddusb128
        | O::Paddsb128
        | O::Paddusw128
        | O::Paddsw128
        | O::Psubsw128
        | O::Pandn128
        | O::Pcmpeqw128
        | O::Pcmpgtd128
        | O::Pavgb128
        | O::Pavgw128
        | O::Pminsw128
        | O::Pmaxsw128
        | O::Pmulhuw128
        | O::Paddq128
        | O::Psubq128
        | O::Punpckldq128
        | O::Punpckhdq128
        | O::Punpcklqdq128
        | O::Punpckhqdq128
        | O::Pminud128
        | O::Pmaxud128
        | O::Pminsd128
        | O::Pmaxsd128
        | O::Pminsb128
        | O::Pmaxsb128
        | O::AddF64x2
        | O::MulF64x2
        | O::AddI32x4 => 16,

        // PBLENDVB consumes state, true value and mask as vectors.
        O::Pblendvb128 => return (index < 3).then_some(16),
        // SHA-256 rounds: state, state and the implicit WK operand.
        O::Sha256rnds2128 => return (index < 3).then_some(16),
        // SHA-512 (VEX.256): the ymm operands are 32 bytes; the msg1 and rnds2
        // xmm operands are 16. A 32-byte width on a 16-byte operand would let
        // promotion read past the object, so the widths are per operand.
        O::Sha512msg1256 => {
            return match index {
                0 => Some(32),
                1 => Some(16),
                _ => None,
            };
        }
        O::Sha512msg2256 => return (index < 2).then_some(32),
        O::Sha512rnds2256 => {
            return match index {
                0 | 1 => Some(32),
                2 => Some(16),
                _ => None,
            };
        }

        // 256-bit stores and unary consumers.  The two float sign masks read
        // their operand as the byte mask does (`simd_load_arg_to` on x86-64,
        // `emit_avx_load` on i686: a whole unaligned load); without their
        // rows `_mm256_movemask_ps(_mm256_cmp_ps(a, b, 1))` kept the
        // compare's result in a 32-byte-aligned home and copied it there.
        O::Storeu256
        | O::Store256
        | O::StoreuPs256
        | O::StoreuPd256
        | O::Pmovmskb256
        | O::MovemaskPs256
        | O::MovemaskPd256
        | O::HorizontalAddF64x4
        | O::HorizontalAddI32x8
        | O::Pabsb256
        | O::Pabsw256
        | O::Pabsd256
        | O::Psllidi256
        | O::Psrlidi256
        | O::Psllwi256
        | O::Psrlwi256
        | O::Pshufd256
        | O::Pslldqi256
        | O::Psrldqi256
        | O::Psllqi256
        | O::Psrlqi256
        | O::Psrawi256
        | O::Psradi256
        | O::Permute4x64
        | O::Extracti128 => {
            return (index == 0).then_some(32);
        }

        // Unary AVX FP forms, including those with an immediate at args[1].
        // Immediate/scalar positions must never be treated as vector pointers.
        O::SqrtPs256
        | O::SqrtPd256
        | O::RoundPs256
        | O::RoundPd256
        | O::VpermilPs256
        | O::VpermilPd256
        | O::RcpPs256
        | O::RsqrtPs256 => {
            return (index == 0).then_some(32);
        }

        // Binary AVX FP forms. Compare/shuffle/blend have an additional
        // immediate at args[2], deliberately excluded by index < 2 below.
        O::DivPs256
        | O::MinPs256
        | O::MaxPs256
        | O::CmpPs256
        | O::ShufPs256
        | O::DivPd256
        | O::MinPd256
        | O::MaxPd256
        | O::CmpPd256
        | O::ShufPd256
        | O::UnpcklPs256
        | O::UnpckhPs256
        | O::UnpcklPd256
        | O::UnpckhPd256
        | O::HaddPs256
        | O::HsubPs256
        | O::AddsubPs256
        | O::AddsubPd256
        | O::DpPs256
        | O::VpermilvarPs256
        | O::VpermilvarPd256
        | O::BlendPs256
        | O::BlendPd256 => 32,
        // 128-bit variable permutes: 16-byte source and index.
        O::VpermilvarPs128 | O::VpermilvarPd128 => 16,

        // Binary 256-bit vector operations.
        O::Paddb256
        | O::Paddw256
        | O::Paddd256
        | O::Psubb256
        | O::Psubw256
        | O::Psubusw256
        | O::Psadbw256
        | O::Pmaddubsw256
        | O::Pmaddwd256
        | O::Pcmpeqb256
        | O::Pcmpgtb256
        | O::Pshufb256
        | O::Pmaxub256
        | O::Pminub256
        | O::Pxor256
        | O::Por256
        | O::Pand256
        | O::Pmulld256
        | O::Psubd256
        | O::Paddq256
        | O::Psubq256
        | O::Pandn256
        | O::Pcmpeqd256
        | O::Pcmpeqq256
        | O::Pcmpgtd256
        | O::Pcmpgtq256
        | O::AddPs256
        | O::SubPs256
        | O::MulPs256
        | O::AndPs256
        | O::OrPs256
        | O::XorPs256
        | O::AndNotPs256
        | O::AndPd256
        | O::OrPd256
        | O::XorPd256
        | O::AndNotPd256
        | O::AddPd256
        | O::SubPd256
        | O::MulPd256
        | O::Punpcklbw256
        | O::Punpckhbw256
        | O::Punpcklwd256
        | O::Punpckhwd256
        | O::Punpckldq256
        | O::Punpckhdq256
        | O::Punpcklqdq256
        | O::Punpckhqdq256
        | O::Pmullw256
        | O::Pmulhw256
        | O::Pminsd256
        | O::Pmaxsd256
        | O::Pminsb256
        | O::Pmaxsb256
        | O::Pminud256
        | O::Pmaxud256
        | O::Packssdw256
        | O::Packsswb256
        | O::Packuswb256
        | O::Phaddw256
        | O::Phaddd256
        | O::Phaddsw256
        | O::Phsubw256
        | O::Phsubd256
        | O::Phsubsw256
        | O::Pmuludq256
        | O::AddF64x4
        | O::MulF64x4
        | O::AddI32x8 => 32,

        // `vtestps`: two operands and a flag result.
        O::TestzPs256 => 32,

        // Three 256-bit vector operands, each loaded whole and unaligned
        // before the one instruction (`avx_load_arg_to` on x86-64,
        // `emit_avx_load` on i686): the variable blends (mask, a, b), the
        // FMA3 forms (a, b, c) and the VNNI dot products (sum, a, b).
        O::BlendvPs256
        | O::BlendvPd256
        | O::FmaPs132v256
        | O::FmaPs213v256
        | O::FmaPs231v256
        | O::FmaPd132v256
        | O::FmaPd213v256
        | O::FmaPd231v256
        | O::FmsubPs132v256
        | O::FmsubPd132v256
        | O::FnmaddPs132v256
        | O::FnmaddPd132v256
        | O::FnmsubPs132v256
        | O::FnmsubPd132v256
        | O::FmaddsubPs132v256
        | O::FmaddsubPd132v256
        | O::FmsubaddPs132v256
        | O::FmsubaddPd132v256
        | O::Dpbusd256
        | O::Dpbusds256
        | O::Dpwusd256
        | O::Dpwusds256
        | O::Dpbssd256
        | O::Dpbssds256
        | O::Dpbsud256
        | O::Dpbsuds256
        | O::Dpbuud256
        | O::Dpbuuds256
        | O::Dpwuud256
        | O::Dpwuuds256
        | O::Dpwssd256
        | O::Dpwssds256 => return (index < 3).then_some(32),

        // Two vector operands followed by an immediate/control operand.
        O::Permute2x128 => 32,

        // Index vector + data vector.
        O::Permutevar8x32 => 32,

        // FMA memory forms: only the B vector is a pointer-backed vector
        // value; A is a scalar address and dest_ptr is the accumulator.
        O::FmaF64x2 => return (index == 1).then_some(16),
        O::FmaF64x4 => return (index == 1).then_some(32),
        O::FmaF64x2Hoisted | O::MulAddF64x2Hoisted => return (index == 0).then_some(16),
        O::FmaF64x4Hoisted => return (index == 0).then_some(32),

        _ => return None,
    };
    (index < 2).then_some(width)
}

/// Byte width written by a whole-register `VecStore*` family store (the
/// SIMD vector lowering's `emit_vec_store`: `args = [value, ptr, 0]`,
/// `dest_ptr = ptr`).  Every member is emitted through an unaligned store
/// (`vmovups`/`vmovdqu`, `sse_store_dest`), so the destination carries no
/// alignment contract.  `VecStoreI32x4Pair` writes only the low 8 bytes of
/// its 16-byte home and is answered as 8 so the exact-width gate below
/// still rejects it as a whole-object writer.
pub(crate) fn whole_vector_store_width(op: IntrinsicOp) -> Option<usize> {
    use IntrinsicOp as O;
    match op {
        O::VecStoreI32x4
        | O::VecStoreF32x4
        | O::VecStoreF64x2
        | O::VecStoreI64x2
        | O::VecStoreI16x8
        | O::VecStoreI8x16 => Some(16),
        O::VecStoreI32x8
        | O::VecStoreF32x8
        | O::VecStoreF64x4
        | O::VecStoreI64x4
        | O::VecStoreI8x32
        | O::VecStoreI16x16 => Some(32),
        O::VecStoreI32x4Pair => Some(8),
        _ => None,
    }
}

/// Whole-register `VecLoad*` family loads (`emit_vec_load`: `args = [ptr,
/// 0]`).  The x86 emitter reads them with `vmovups`/`vmovdqu`/`movups`
/// (the direct form) and folds them as memory operands only under VEX, whose
/// encodings carry no alignment contract; no other backend implements them.
pub(crate) fn whole_vector_load(op: IntrinsicOp) -> bool {
    use IntrinsicOp as O;
    matches!(
        op,
        O::VecLoadI32x4
            | O::VecLoadF32x4
            | O::VecLoadF64x2
            | O::VecLoadI64x2
            | O::VecLoadI16x8
            | O::VecLoadI8x16
            | O::VecLoadI32x8
            | O::VecLoadF32x8
            | O::VecLoadF64x4
            | O::VecLoadI64x4
            | O::VecLoadI8x32
            | O::VecLoadI16x16
    )
}

/// Byte width of a whole-register `VecLoad*`.
///
/// [`whole_vector_load`] proves the op reads an unaligned-safe whole register
/// through `args[0]` at a constant byte offset; this table supplies the exact
/// byte count so that a forwarding decision can require the reader's width to
/// equal the width the producer wrote.  A 32-byte load feeding a 16-byte read
/// is a partial copy and must refuse.
pub(crate) fn whole_vector_load_width(op: IntrinsicOp) -> Option<usize> {
    if !whole_vector_load(op) {
        return None;
    }
    use IntrinsicOp as O;
    Some(match op {
        O::VecLoadI32x4
        | O::VecLoadF32x4
        | O::VecLoadF64x2
        | O::VecLoadI64x2
        | O::VecLoadI16x8
        | O::VecLoadI8x16 => 16,
        O::VecLoadI32x8
        | O::VecLoadF32x8
        | O::VecLoadF64x4
        | O::VecLoadI64x4
        | O::VecLoadI8x32
        | O::VecLoadI16x16 => 32,
        _ => return None,
    })
}

/// The `emit_vec_load` shape `VecLoad* [base, 0]` reading a whole register of
/// exactly `width` bytes from `base`, with no displacement.
///
/// This is the *register* reader of a vector home: the `VecLoad*` family turns
/// a stack home into an SSA vector value.  It is deliberately not classified
/// by [`pointer_vector_arg_width`], which describes intrinsic arguments that
/// carry vector BYTES; `args[0]` here is an ADDRESS, and the result of the
/// rewrite below re-points that address at the load's source.
fn as_whole_vector_read(inst: &Instruction, width: usize, home: u32) -> bool {
    let Instruction::Intrinsic { op, args, .. } = inst else {
        return false;
    };
    if whole_vector_load_width(*op) != Some(width) {
        return false;
    }
    matches!(
        (args.first(), args.get(1)),
        (Some(Operand::Value(base)), Some(off)) if base.0 == home && operand_is_const_zero(off)
    )
}

/// Minimum stack alignment required when an intrinsic argument refers to an
/// alloca.  `Some(0)` means the backend uses an unaligned-safe access; `None`
/// means that this pass cannot prove the use safe.  Address-valued scalar or
/// immediate positions therefore fail closed rather than being mistaken for
/// vector data.
pub(super) fn intrinsic_arg_required_alignment(op: IntrinsicOp, index: usize) -> Option<usize> {
    use IntrinsicOp as O;
    if op == O::Load256 && index == 0 {
        return Some(32);
    }
    // `movntdqa` faults unless its SOURCE meets the vector width, the same
    // contract as the non-temporal store destinations below.
    if index == 0 {
        match op {
            O::Movntdqa128 => return Some(16),
            O::Movntdqa256 => return Some(32),
            _ => {}
        }
    }
    // `VecLoad*`: args[0] is the base address, args[1] the constant offset.
    if whole_vector_load(op) {
        return (index == 0).then_some(0);
    }
    // `VecStore*`: args[1] is the destination address (the same pointer as
    // `dest_ptr`, audited by `intrinsic_dest_required_alignment`), args[2]
    // the constant byte offset; args[0] is the register value.  A vector
    // alloca in the VALUE position would be an address escape -- it is not
    // listed and fails closed below.
    if whole_vector_store_width(op).is_some() {
        return (index == 1).then_some(0);
    }
    if pointer_vector_arg_width(op, index).is_some() {
        return Some(0);
    }
    let safe = match op {
        // Partial load: eight bytes are read and the upper half is zeroed.  It
        // is alignment-safe but intentionally not forwardable as a 16-byte load.
        O::Loadldi128 => index == 0,

        // Legacy vectorizer loads use base + byte offset.  Only the base is an
        // address; accepting the offset would hide an observable pointer-to-int use.
        O::LoadF64x4 | O::LoadF64x2 | O::LoadI32x8 | O::LoadI32x4 => index == 0,

        // All accesses in these vectorizer memory forms are scalar/unaligned.
        O::FmaF64x2 | O::FmaF64x4 => index < 2,
        O::FmaF64x2Hoisted | O::MulAddF64x2Hoisted | O::FmaF64x4Hoisted => index == 0,
        O::FmaF64x4SIB => index < 3,
        O::FmaF64x4HoistedSIB | O::MulAddF64x4HoistedSIB => index < 2,
        O::BroadcastLoadF64 | O::Rdtscp | O::Clflush => index == 0,
        _ => false,
    };
    safe.then_some(0)
}

pub(super) fn intrinsic_dest_required_alignment(
    op: IntrinsicOp,
    has_result: bool,
    alloca_size: usize,
) -> Option<usize> {
    use IntrinsicOp as O;

    // Compiler-created vector result homes are emitted through unaligned-safe
    // stores.  Exact width also rejects partial/RMW operations accidentally
    // listed by a broad intrinsic family query.
    if has_result && temp_result_width(op) == Some(alloca_size) {
        return Some(0);
    }
    // Whole-object unaligned vector store (the SIMD vector lowering's
    // result/merge temporaries): exact width only.
    if !has_result && whole_vector_store_width(op) == Some(alloca_size) {
        return Some(0);
    }

    match op {
        O::Storedqu
        | O::Storeldi128
        | O::Storeu512
        | O::Storeu256
        | O::StoreuPs256
        | O::StoreuPd256
        | O::Movnti
        | O::Movnti64
        | O::FmaF64x2
        | O::FmaF64x2Hoisted
        | O::MulAddF64x2Hoisted
        | O::FmaF64x4
        | O::FmaF64x4Hoisted
        | O::FmaF64x4SIB
        | O::FmaF64x4HoistedSIB
        | O::MulAddF64x4HoistedSIB => Some(0),
        // The aligned AVX store contract must survive even though today's
        // backend happens to use its generic unaligned destination helper.
        O::Store256 => Some(32),
        // x86 non-temporal vector stores fault unless the destination is
        // 16-byte aligned.  Alignment 16 is still a direct stack slot and
        // therefore avoids the expensive runtime alignment sequence.
        O::Movntdq | O::Movntpd | O::Movntps => Some(16),
        // VEX.256 non-temporal stores fault unless the destination is 32-byte
        // aligned (`vmovntdq ymm` requires it architecturally).
        O::Movntdq256 | O::Movntpd256 | O::Movntps256 => Some(32),
        _ => None,
    }
}

/// Width of a vector REGISTER operand (not an address) at an intrinsic
/// argument position, for the consumers that read a register-result home
/// through the register-aware operand helpers. Each arm names an emitter that
/// takes the operand as a vector value (`avx_load_arg*`/`vex128_source`), so a
/// `Value` that is a forwarded register and a `Value` that is its slot are
/// interchangeable there. Anything not listed keeps its memory image.
pub(crate) fn value_consumer_arg_width(op: IntrinsicOp, index: usize) -> Option<usize> {
    if intrinsic_arg_required_alignment(op, index).is_some() {
        return None;
    }
    register_operand_arg_width(op, index)
}

/// The vector REGISTER width at an argument position of a consumer that reads
/// its operand as a vector VALUE through the register-aware helpers, without
/// the address veto of [`value_consumer_arg_width`].
///
/// The veto exists for positions that can also carry an ADDRESS. The consumers
/// listed here take a register-substituted operand with no address to fold, so
/// the veto made every arm below unreachable. Two callers use this table:
/// `vec_ssa`'s register-read classification (a promoted alloca read at these
/// positions is a register read), and the allocator's
/// `collect_avx256_home_values` (a register-homed SSA value). Moving the veto
/// is measured safe: the AVX-512VL mask-compare matrix, census and memory-safety
/// gates hold at their baseline, and the libtomcrypt `(%rsp)` count falls from
/// 586 to 10.
pub(crate) fn register_operand_arg_width(op: IntrinsicOp, index: usize) -> Option<usize> {
    use IntrinsicOp as O;
    match op {
        // 256-bit binary (args[0] and args[1] are 32-byte vector values).
        O::Permute2x128
        | O::Permutevar8x32
        | O::Pshufb256
        | O::BlendPs256
        | O::BlendPd256
        | O::Sha512msg2256
        | O::VecAddI64x4
        | O::Paddb256
        | O::Paddw256
        | O::Paddd256
        | O::Paddq256
        | O::Psubb256
        | O::Psubw256
        | O::Psubd256
        | O::Psubq256
        | O::Psubusw256
        | O::Psadbw256
        | O::Pmaddubsw256
        | O::Pmaddwd256
        | O::Pmullw256
        | O::Pmulhw256
        | O::Pmulld256
        | O::Pmuludq256
        | O::Pcmpeqb256
        | O::Pcmpeqd256
        | O::Pcmpeqq256
        | O::Pcmpgtb256
        | O::Pcmpgtd256
        | O::Pcmpgtq256
        | O::Pmaxub256
        | O::Pminub256
        | O::Pminsd256
        | O::Pmaxsd256
        | O::Pminsb256
        | O::Pmaxsb256
        | O::Pminud256
        | O::Pmaxud256
        | O::Pxor256
        | O::Por256
        | O::Pand256
        | O::Pandn256
        | O::Punpcklbw256
        | O::Punpckhbw256
        | O::Punpcklwd256
        | O::Punpckhwd256
        | O::Punpckldq256
        | O::Punpckhdq256
        | O::Punpcklqdq256
        | O::Punpckhqdq256
        | O::Packssdw256
        | O::Packsswb256
        | O::Packuswb256
        | O::Phaddw256
        | O::Phaddd256
        | O::Phaddsw256
        | O::Phsubw256
        | O::Phsubd256
        | O::Phsubsw256
        | O::AddPs256
        | O::SubPs256
        | O::MulPs256
        | O::DivPs256
        | O::MinPs256
        | O::MaxPs256
        | O::AddPd256
        | O::SubPd256
        | O::MulPd256
        | O::DivPd256
        | O::MinPd256
        | O::MaxPd256
        | O::AndPs256
        | O::OrPs256
        | O::XorPs256
        | O::AndNotPs256
        | O::AndPd256
        | O::OrPd256
        | O::XorPd256
        | O::AndNotPd256
        | O::HaddPs256
        | O::HsubPs256
        | O::AddsubPs256
        | O::AddsubPd256
        | O::UnpcklPs256
        | O::UnpckhPs256
        | O::UnpcklPd256
        | O::UnpckhPd256
        | O::VpermilvarPs256
        | O::VpermilvarPd256
        | O::DpPs256
        | O::CmpPs256
        | O::CmpPd256
        | O::ShufPs256
        | O::ShufPd256
        | O::Vperm2f128
        | O::TestzPs256
        | O::Aesenc256
        | O::Aesenclast256
        | O::Aesdec256
        | O::Aesdeclast256
        | O::Vpclmulqdq256 => (index < 2).then_some(32),
        // 256-bit ternary (args[0..3] are 32-byte vector values).
        O::BlendvPs256
        | O::BlendvPd256
        | O::FmaPs132v256
        | O::FmaPs213v256
        | O::FmaPs231v256
        | O::FmaPd132v256
        | O::FmaPd213v256
        | O::FmaPd231v256
        | O::FmsubPs132v256
        | O::FnmaddPs132v256
        | O::FnmsubPs132v256
        | O::FmaddsubPs132v256
        | O::FmsubaddPs132v256
        | O::FmsubPd132v256
        | O::FnmaddPd132v256
        | O::FnmsubPd132v256
        | O::FmaddsubPd132v256
        | O::FmsubaddPd132v256
        | O::Dpbusd256
        | O::Dpbusds256
        | O::Dpwusd256
        | O::Dpwusds256
        | O::Dpbssd256
        | O::Dpbssds256
        | O::Dpbsud256
        | O::Dpbsuds256
        | O::Dpbuud256
        | O::Dpbuuds256
        | O::Dpwuud256
        | O::Dpwuuds256
        | O::Dpwssd256
        | O::Dpwssds256 => (index < 3).then_some(32),
        // 256-bit unary & stores (arg 0 is the 32-byte vector value; for stores
        // the address is `dest_ptr`, which callers reject when it names a home).
        O::Permute4x64
        | O::Pshufd256
        | O::Storeu256
        | O::Store256
        | O::StoreuPs256
        | O::StoreuPd256
        | O::Extracti128
        | O::Vextractf128
        | O::CvtPs2Ph256
        | O::Cast256to128
        | O::Pabsb256
        | O::Pabsw256
        | O::Pabsd256
        | O::Psllidi256
        | O::Psrlidi256
        | O::Psllwi256
        | O::Psrlwi256
        | O::Psllqi256
        | O::Psrlqi256
        | O::Psrawi256
        | O::Psradi256
        | O::Pslldqi256
        | O::Psrldqi256
        | O::SqrtPs256
        | O::SqrtPd256
        | O::RcpPs256
        | O::RsqrtPs256
        | O::CvtPs2Ep32_256
        | O::CvtEp32ToPs256
        | O::CvttPs2Ep32_256
        | O::CvtPd2Ps256
        | O::CvtPd2Ep32_256
        | O::CvttPd2Ep32_256
        | O::RoundPs256
        | O::RoundPd256
        | O::VpermilPs256
        | O::VpermilPd256
        | O::Pmovmskb256
        | O::MovemaskPs256
        | O::MovemaskPd256 => (index == 0).then_some(32),
        // Mixed 256-bit + 128-bit operands.
        O::Sha512msg1256 | O::Insert128to256 | O::Vinsertf128 => match index {
            0 => Some(32),
            1 => Some(16),
            _ => None,
        },
        O::Sha512rnds2256 => match index {
            0 | 1 => Some(32),
            2 => Some(16),
            _ => None,
        },
        // 128->256 widening / zero-extension / broadcast (arg 0 is 16 bytes).
        O::Pmovzxbw256
        | O::Pmovzxbd256
        | O::Pmovzxwd256
        | O::Pmovsxbw256
        | O::Pmovsxbd256
        | O::Pmovsxwd256
        | O::CvtPs2Pd256
        | O::CvtEp32ToPd256
        | O::CvtPh2Ps256
        | O::Zext128to256 => (index == 0).then_some(16),
        _ => None,
    }
}

/// Ops whose x86 register-result form is SELF-CONTAINED: the emitter writes
/// the result into `dest`'s register when `dest_ptr` is absent.
///
/// This is a positive allowlist shared by `vector_temp_promotion`, `vec_ssa`,
/// and `regalloc` (`collect_avx256_home_values` / `collect_vector_values`).
/// Every listed op has been verified to resolve its result via `result_dest`
/// or `emit_simd_op`'s `is_avx_fp_256_op` path and commit through
/// `avx_store_dest*` / `sse_store_dest`. An op not named here keeps its
/// memory form (fail closed).
pub(crate) fn register_result_form_is_self_contained(op: IntrinsicOp) -> bool {
    use IntrinsicOp::*;
    matches!(
        op,
        // 256-bit shuffles, permutes, lane inserts/extracts, and SHA-512.
        Permute2x128
            | Permute4x64
            | Permutevar8x32
            | Pshufd256
            | Pshufb256
            | BlendPs256
            | BlendPd256
            | BlendvPs256
            | BlendvPd256
            | Extracti128
            | Vextractf128
            | CvtPs2Ph256
            | Insert128to256
            | Vinsertf128
            | Zext128to256
            | Cast256to128
            | Sha512msg1256
            | Sha512msg2256
            | Sha512rnds2256
            | VecAddI64x4
            // 256-bit packed integer ALU, compares, unpacks, packs, shifts,
            // widens, VAES, VPCLMULQDQ, and VNNI.
            | Paddb256
            | Paddw256
            | Paddd256
            | Paddq256
            | Psubb256
            | Psubw256
            | Psubd256
            | Psubq256
            | Psubusw256
            | Psadbw256
            | Pmaddubsw256
            | Pmaddwd256
            | Pmullw256
            | Pmulhw256
            | Pmulld256
            | Pmuludq256
            | Pcmpeqb256
            | Pcmpeqd256
            | Pcmpeqq256
            | Pcmpgtb256
            | Pcmpgtd256
            | Pcmpgtq256
            | Pmaxub256
            | Pminub256
            | Pminsd256
            | Pmaxsd256
            | Pminsb256
            | Pmaxsb256
            | Pminud256
            | Pmaxud256
            | Pabsb256
            | Pabsw256
            | Pabsd256
            | Pxor256
            | Por256
            | Pand256
            | Pandn256
            | Punpcklbw256
            | Punpckhbw256
            | Punpcklwd256
            | Punpckhwd256
            | Punpckldq256
            | Punpckhdq256
            | Punpcklqdq256
            | Punpckhqdq256
            | Packssdw256
            | Packsswb256
            | Packuswb256
            | Phaddw256
            | Phaddd256
            | Phaddsw256
            | Phsubw256
            | Phsubd256
            | Phsubsw256
            | Psllidi256
            | Psrlidi256
            | Psllwi256
            | Psrlwi256
            | Psllqi256
            | Psrlqi256
            | Psrawi256
            | Psradi256
            | Pslldqi256
            | Psrldqi256
            | Pmovzxbw256
            | Pmovzxbd256
            | Pmovzxwd256
            | Pmovsxbw256
            | Pmovsxbd256
            | Pmovsxwd256
            | Aesenc256
            | Aesenclast256
            | Aesdec256
            | Aesdeclast256
            | Vpclmulqdq256
            | Dpbusd256
            | Dpbusds256
            | Dpwusd256
            | Dpwusds256
            | Dpbssd256
            | Dpbssds256
            | Dpbsud256
            | Dpbsuds256
            | Dpbuud256
            | Dpbuuds256
            | Dpwuud256
            | Dpwuuds256
            | Dpwssd256
            | Dpwssds256
            // 256-bit packed FP arithmetic, bitwise, compares, converts,
            // permutes, broadcasts, and FMA3.
            | AddPs256
            | SubPs256
            | MulPs256
            | DivPs256
            | MinPs256
            | MaxPs256
            | SqrtPs256
            | RcpPs256
            | RsqrtPs256
            | AddPd256
            | SubPd256
            | MulPd256
            | DivPd256
            | MinPd256
            | MaxPd256
            | SqrtPd256
            | AndPs256
            | OrPs256
            | XorPs256
            | AndNotPs256
            | AndPd256
            | OrPd256
            | XorPd256
            | AndNotPd256
            | CmpPs256
            | CmpPd256
            | ShufPs256
            | ShufPd256
            | UnpcklPs256
            | UnpckhPs256
            | UnpcklPd256
            | UnpckhPd256
            | HaddPs256
            | HsubPs256
            | AddsubPs256
            | AddsubPd256
            | DpPs256
            | RoundPs256
            | RoundPd256
            | VpermilPs256
            | VpermilPd256
            | VpermilvarPs256
            | VpermilvarPd256
            | Vperm2f128
            | Vbroadcastss
            | Vbroadcastsd
            | CvtPs2Ep32_256
            | CvtEp32ToPs256
            | CvttPs2Ep32_256
            | CvtPs2Pd256
            | CvtPh2Ps256
            | CvtEp32ToPd256
            | CvtPd2Ps256
            | CvtPd2Ep32_256
            | CvttPd2Ep32_256
            | FmaPs132v256
            | FmaPs213v256
            | FmaPs231v256
            | FmaPd132v256
            | FmaPd213v256
            | FmaPd231v256
            | FmsubPs132v256
            | FnmaddPs132v256
            | FnmsubPs132v256
            | FmaddsubPs132v256
            | FmsubaddPs132v256
            | FmsubPd132v256
            | FnmaddPd132v256
            | FnmsubPd132v256
            | FmaddsubPd132v256
            | FmsubaddPd132v256
            // Constant splats (1-bit through 64-bit lanes, 128/256/512-bit).
            | SetEpi8
            | SetEpi16
            | SetEpi32
            | SetEpi8_256
            | SetEpi16_256
            | SetEpi32_256
            | SetEpi64x256
            | SetEpi64x512
            // Structural zeros.
            | Setzero128
            | Setzero256
            | Setzero512
            | SetzeroPs128
            | VecZeroF32x4
            | VecZeroF32x8
            | VecZeroF64x2
            | VecZeroF64x4
            | VecZeroI32x4
            | VecZeroI32x8
            | VecZeroI64x2
            | VecZeroI64x4
    )
}

/// A vector result width is not by itself a proof that `dest_ptr` is a
/// write-only full result.  These intrinsics read the old destination (or do
/// not materialize the advertised result there), so redirecting them to the
/// memcpy destination changes the value being computed.
fn intrinsic_overwrites_full_result(op: IntrinsicOp) -> bool {
    !matches!(
        op,
        IntrinsicOp::FmaF64x2
            | IntrinsicOp::FmaF64x2Hoisted
            | IntrinsicOp::MulAddF64x2Hoisted
            | IntrinsicOp::FmaF64x4
            | IntrinsicOp::FmaF64x4Hoisted
            | IntrinsicOp::FmaF64x4SIB
            | IntrinsicOp::FmaF64x4HoistedSIB
            | IntrinsicOp::MulAddF64x4HoistedSIB
            | IntrinsicOp::BroadcastLoadF64
            | IntrinsicOp::Storedqu
            | IntrinsicOp::Storeldi128
            | IntrinsicOp::Storeu256
            | IntrinsicOp::Store256
            | IntrinsicOp::StoreuPs256
            | IntrinsicOp::StoreuPd256
            | IntrinsicOp::Movntdq
            | IntrinsicOp::Movntpd
            | IntrinsicOp::Movntps
            | IntrinsicOp::Movntdq256
            | IntrinsicOp::Movntpd256
            | IntrinsicOp::Movntps256
            | IntrinsicOp::MaskStorePs128
            | IntrinsicOp::MaskStorePd128
            | IntrinsicOp::MaskStoreD128
            | IntrinsicOp::MaskStoreQ128
            | IntrinsicOp::MaskStorePs256
            | IntrinsicOp::MaskStorePd256
            | IntrinsicOp::MaskStoreD256
            | IntrinsicOp::MaskStoreQ256
            | IntrinsicOp::VecStoreI64x2
    )
}

fn intrinsic_dest_reads_old_value(op: IntrinsicOp) -> bool {
    matches!(
        op,
        IntrinsicOp::FmaF64x2
            | IntrinsicOp::FmaF64x2Hoisted
            | IntrinsicOp::MulAddF64x2Hoisted
            | IntrinsicOp::FmaF64x4
            | IntrinsicOp::FmaF64x4Hoisted
            | IntrinsicOp::FmaF64x4SIB
            | IntrinsicOp::FmaF64x4HoistedSIB
            | IntrinsicOp::MulAddF64x4HoistedSIB
    )
}

fn instruction_uses_any(inst: &Instruction, values: &FxHashSet<u32>) -> bool {
    let mut found = false;
    inst.for_each_used_value(|value| found |= values.contains(&value));
    found
}

fn operand_is_alias(op: &Operand, aliases: &FxHashSet<u32>) -> bool {
    matches!(op, Operand::Value(value) if aliases.contains(&value.0))
}

fn operand_is_value(op: Operand, value: Value) -> bool {
    matches!(op, Operand::Value(candidate) if candidate == value)
}

fn add_alias_edge(graph: &mut FxHashMap<u32, Vec<u32>>, source: u32, dest: u32) {
    graph.entry(source).or_default().push(dest);
}

/// Build exact pointer-preserving and conservative address-influence graphs.
/// The latter is only used to block store motion, never to prove no-alias.
fn build_alias_graphs(func: &IrFunction) -> (FxHashMap<u32, Vec<u32>>, FxHashMap<u32, Vec<u32>>) {
    let capacity = (map_capacity(func) / 4).max(8);
    let mut exact = FxHashMap::with_capacity_and_hasher(capacity, Default::default());
    let mut conservative = FxHashMap::with_capacity_and_hasher(capacity, Default::default());

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::GetElementPtr { dest, base, .. } => {
                    add_alias_edge(&mut exact, base.0, dest.0);
                    add_alias_edge(&mut conservative, base.0, dest.0);
                    // An address used as a byte offset can still influence the
                    // resulting pointer after pointer-to-integer folding.
                    if let Instruction::GetElementPtr {
                        offset: Operand::Value(offset),
                        ..
                    } = inst
                    {
                        add_alias_edge(&mut conservative, offset.0, dest.0);
                    }
                }
                Instruction::Copy {
                    dest,
                    src: Operand::Value(source),
                } => {
                    add_alias_edge(&mut exact, source.0, dest.0);
                    add_alias_edge(&mut conservative, source.0, dest.0);
                }
                Instruction::Cast {
                    dest,
                    src: Operand::Value(source),
                    from_ty,
                    to_ty,
                } => {
                    if *from_ty == IrType::Ptr && *to_ty == IrType::Ptr {
                        add_alias_edge(&mut exact, source.0, dest.0);
                    }
                    add_alias_edge(&mut conservative, source.0, dest.0);
                }
                Instruction::Phi { dest, ty, incoming } => {
                    for (operand, _) in incoming {
                        if let Operand::Value(source) = operand {
                            if *ty == IrType::Ptr {
                                add_alias_edge(&mut exact, source.0, dest.0);
                            }
                            add_alias_edge(&mut conservative, source.0, dest.0);
                        }
                    }
                }
                Instruction::Select {
                    dest,
                    cond,
                    true_val,
                    false_val,
                    ty,
                } => {
                    for operand in [true_val, false_val] {
                        if let Operand::Value(source) = operand {
                            if *ty == IrType::Ptr {
                                add_alias_edge(&mut exact, source.0, dest.0);
                            }
                            add_alias_edge(&mut conservative, source.0, dest.0);
                        }
                    }
                    if let Operand::Value(source) = cond {
                        add_alias_edge(&mut conservative, source.0, dest.0);
                    }
                }
                Instruction::BinOp { dest, .. } | Instruction::UnaryOp { dest, .. } => {
                    inst.for_each_used_value(|source| {
                        add_alias_edge(&mut conservative, source, dest.0)
                    });
                }
                _ => {}
            }
        }
    }
    (exact, conservative)
}

fn alias_closure(root: u32, graph: &FxHashMap<u32, Vec<u32>>) -> FxHashSet<u32> {
    let mut aliases = FxHashSet::with_capacity_and_hasher(8, Default::default());
    let mut work = VecDeque::with_capacity(8);
    aliases.insert(root);
    work.push_back(root);
    while let Some(value) = work.pop_front() {
        if let Some(successors) = graph.get(&value) {
            for &successor in successors {
                if aliases.insert(successor) {
                    work.push_back(successor);
                }
            }
        }
    }
    aliases
}

struct DestinationFacts {
    aliases: FxHashSet<u32>,
    escaped: bool,
}

fn analyze_destination(
    func: &IrFunction,
    root: u32,
    conservative_graph: &FxHashMap<u32, Vec<u32>>,
) -> DestinationFacts {
    let aliases = alias_closure(root, conservative_graph);
    let mut escaped = false;

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                // The alloca address is stored as data and may subsequently be
                // recovered under an unrelated SSA ID.
                Instruction::Store { val, .. } => escaped |= operand_is_alias(val, &aliases),
                Instruction::AtomicStore { val, .. } | Instruction::AtomicRmw { val, .. } => {
                    escaped |= operand_is_alias(val, &aliases)
                }
                Instruction::AtomicCmpxchg {
                    expected, desired, ..
                } => {
                    escaped |=
                        operand_is_alias(expected, &aliases) || operand_is_alias(desired, &aliases)
                }
                Instruction::Call { .. }
                | Instruction::CallIndirect { .. }
                | Instruction::InlineAsm { .. }
                | Instruction::StackRestore { .. } => {
                    escaped |= instruction_uses_any(inst, &aliases)
                }
                _ => {}
            }
        }
        block
            .terminator
            .for_each_used_value(|value| escaped |= aliases.contains(&value));
    }

    DestinationFacts { aliases, escaped }
}

fn destination_unobserved_between(
    instructions: &[Instruction],
    from: usize,
    to: usize,
    facts: &DestinationFacts,
    destination: u32,
    allocas: &FxHashMap<u32, AllocaInfo>,
) -> bool {
    if facts.escaped {
        return false;
    }
    if from >= to || from >= instructions.len() {
        return true;
    }
    let end = to.min(instructions.len());
    for inst in &instructions[from..end] {
        if instruction_uses_any(inst, &facts.aliases) {
            return false;
        }
        let safe = match inst {
            // These instructions neither access memory nor trap. Unknown
            // instructions fail closed instead of relying on pointer-ID
            // inequality or a missing address-influence edge.
            Instruction::Alloca { .. }
            | Instruction::Copy { .. }
            | Instruction::GetElementPtr { .. }
            | Instruction::GlobalAddr { .. }
            | Instruction::LabelAddr { .. }
            | Instruction::Phi { .. }
            | Instruction::Select { .. }
            | Instruction::ParamRef { .. } => true,
            Instruction::BinOp { op, ty, .. } => !op.can_trap() && ty.is_integer(),
            Instruction::Load {
                ptr,
                ty,
                volatile: false,
                seg_override: AddressSpace::Default,
                ..
            }
            | Instruction::Store {
                ptr,
                ty,
                volatile: false,
                seg_override: AddressSpace::Default,
                ..
            } => {
                // An in-bounds scalar access to a different, direct alloca
                // is disjoint; derived and segment-relative pointers are not.
                // Check the possibly accessed extent rather than the object
                // size: on i686 an F128 constant store may touch 16 bytes even
                // though a long-double object has size 12.
                ptr.0 != destination
                    && ty.access_extent().is_some_and(|(_, may)| {
                        may > 0
                            && allocas.get(&ptr.0).is_some_and(|info| {
                                !info.semantic_volatile && (may as u64) <= info.size as u64
                            })
                    })
            }
            _ => false,
        };
        if !safe {
            return false;
        }
    }
    true
}

/// Hoist every `Alloca` to the head of its block, preserving relative order.
///
/// A promotion rewrites a producer's `dest_ptr` to point directly at the
/// copy destination's slot, but that slot's `Alloca` can sit BELOW the
/// producer in the block — the inliner appends callee parameter allocas
/// after the caller's setup, and the caller's setup is exactly where the
/// vector producers live. The rewrite then leaves a textual use-before-def
/// (benign for codegen, which treats allocas as position-independent frame
/// slots, but a violation of the IR contract the verifier enforces and
/// that every instruction-ordering pass is entitled to rely on). `Alloca`
/// reads no operand, so moving it earlier within its own block is always
/// semantics-preserving; hoisting the whole class at once also covers any
/// future producer shape instead of patching this one site.
///
/// The hoist target is the end of the block's *phi prefix*, not index 0:
/// phis must remain a contiguous prefix (the IR contract this same rewrite
/// exists to honour), so an alloca may only move above the non-phi body.
fn hoist_block_allocas(block: &mut BasicBlock) {
    let phi_prefix = block
        .instructions
        .iter()
        .take_while(|inst| matches!(inst, Instruction::Phi { .. }))
        .count();
    // Fast path: the lowering emits allocas clustered at the head, so most
    // blocks have nothing below the first non-alloca. `skip_while` eats the
    // head cluster; `any` then finds a late alloca iff one exists.
    let late_alloca = block.instructions[phi_prefix..]
        .iter()
        .skip_while(|inst| matches!(inst, Instruction::Alloca { .. }))
        .any(|inst| matches!(inst, Instruction::Alloca { .. }));
    if !late_alloca {
        return;
    }
    // Permutation: phi prefix, then every alloca from the body, then the rest.
    let mut order: Vec<usize> = Vec::with_capacity(block.instructions.len());
    order.extend(0..phi_prefix);
    order.extend(
        (phi_prefix..block.instructions.len())
            .filter(|&i| matches!(block.instructions[i], Instruction::Alloca { .. })),
    );
    order.extend(
        (phi_prefix..block.instructions.len())
            .filter(|&i| !matches!(block.instructions[i], Instruction::Alloca { .. })),
    );
    // `order` is a permutation, so every slot is taken exactly once; the
    // `filter_map` cannot drop anything and keeps this free of panics.
    let mut slot: Vec<Option<Instruction>> = std::mem::take(&mut block.instructions)
        .into_iter()
        .map(Some)
        .collect();
    block.instructions = order.iter().filter_map(|&i| slot[i].take()).collect();
    // Same permutation for the spans (the shared discipline: in lockstep when
    // parallel, cleared when stale).
    if block.source_spans.len() == order.len() {
        let mut spans: Vec<Option<_>> = std::mem::take(&mut block.source_spans)
            .into_iter()
            .map(Some)
            .collect();
        block.source_spans = order.iter().filter_map(|&i| spans[i].take()).collect();
    }
    if block.source_inline_ids.len() == order.len() {
        let mut ids: Vec<Option<_>> = std::mem::take(&mut block.source_inline_ids)
            .into_iter()
            .map(Some)
            .collect();
        block.source_inline_ids = order.iter().filter_map(|&i| ids[i].take()).collect();
    }
}

/// Remove instruction indices while maintaining BasicBlock's parallel source
/// span table.  The input is normalized here so callers can cheaply append
/// removals from independent rewrites.
pub(crate) fn remove_instructions(block: &mut BasicBlock, removed: &mut Vec<usize>) {
    if removed.is_empty() {
        return;
    }
    removed.sort_unstable();
    removed.dedup();
    debug_assert!(
        removed
            .last()
            .is_none_or(|&index| index < block.instructions.len())
    );

    let instruction_count = block.instructions.len();
    let spans_in_lockstep = block.source_spans.len() == instruction_count;
    let ids_in_lockstep = block.source_inline_ids.len() == instruction_count;
    if !block.source_spans.is_empty() && !spans_in_lockstep {
        // Stale line mappings are worse than absent mappings.
        block.source_spans.clear();
        block.source_inline_ids.clear();
    }

    let mut next_removed = 0usize;
    let mut index = 0usize;
    block.instructions.retain(|_| {
        let drop = removed.get(next_removed).copied() == Some(index);
        next_removed += usize::from(drop);
        index += 1;
        !drop
    });

    if spans_in_lockstep {
        let mut next_removed = 0usize;
        let mut index = 0usize;
        block.source_spans.retain(|_| {
            let drop = removed.get(next_removed).copied() == Some(index);
            next_removed += usize::from(drop);
            index += 1;
            !drop
        });
    }
    if ids_in_lockstep {
        let mut next_removed = 0usize;
        let mut index = 0usize;
        block.source_inline_ids.retain(|_| {
            let drop = removed.get(next_removed).copied() == Some(index);
            next_removed += usize::from(drop);
            index += 1;
            !drop
        });
    }
}

#[derive(Clone, Copy, Debug)]
struct Promotion {
    block: usize,
    producer: usize,
    memcpy: usize,
    tmp: u32,
    destination: u32,
}

/// Promote full-width intrinsic result temporaries into copy destinations.
pub(crate) fn promote_vector_temps(module: &mut IrModule) -> usize {
    module
        .functions
        .iter_mut()
        .filter(|func| !func.is_declaration && !func.blocks.is_empty())
        .map(promote_in_function)
        .sum()
}

fn promote_in_function(func: &mut IrFunction) -> usize {
    let allocas = collect_allocas(func);
    if allocas.is_empty() {
        return 0;
    }

    let mut uses = FxHashMap::with_capacity_and_hasher(allocas.len(), Default::default());
    for block in &func.blocks {
        for inst in &block.instructions {
            inst.for_each_used_value(|value| {
                if allocas.contains_key(&value) {
                    *uses.entry(value).or_insert(0usize) += 1;
                }
            });
        }
        block.terminator.for_each_used_value(|value| {
            if allocas.contains_key(&value) {
                *uses.entry(value).or_insert(0usize) += 1;
            }
        });
    }

    let (_, conservative_graph) = build_alias_graphs(func);
    let mut destination_facts: FxHashMap<u32, DestinationFacts> =
        FxHashMap::with_capacity_and_hasher(8, Default::default());
    let mut promotions = Vec::new();

    for (block_idx, block) in func.blocks.iter().enumerate() {
        let mut producer_at = FxHashMap::with_capacity_and_hasher(4, Default::default());
        for (instruction_idx, inst) in block.instructions.iter().enumerate() {
            match inst {
                Instruction::Intrinsic {
                    dest: Some(_),
                    op,
                    dest_ptr: Some(tmp),
                    ..
                } => {
                    let Some(info) = allocas.get(&tmp.0) else {
                        continue;
                    };
                    if temp_result_width(*op) == Some(info.size)
                        && intrinsic_overwrites_full_result(*op)
                        && !info.volatile
                        && !info.semantic_volatile
                    {
                        producer_at.insert(tmp.0, instruction_idx);
                    }
                }
                Instruction::Memcpy { dest, src, size } => {
                    let Some(&producer) = producer_at.get(&src.0) else {
                        continue;
                    };
                    let (Some(tmp), Some(destination)) =
                        (allocas.get(&src.0), allocas.get(&dest.0))
                    else {
                        continue;
                    };
                    if src == dest
                        || uses.get(&src.0) != Some(&2)
                        || tmp.size != *size
                        || destination.size < *size
                        || tmp.volatile
                        || tmp.semantic_volatile
                        || destination.volatile
                        || destination.semantic_volatile
                    {
                        continue;
                    }

                    let facts = destination_facts
                        .entry(dest.0)
                        .or_insert_with(|| analyze_destination(func, dest.0, &conservative_graph));
                    if destination_unobserved_between(
                        &block.instructions,
                        producer + 1,
                        instruction_idx,
                        facts,
                        dest.0,
                        &allocas,
                    ) {
                        promotions.push(Promotion {
                            block: block_idx,
                            producer,
                            memcpy: instruction_idx,
                            tmp: src.0,
                            destination: dest.0,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    if promotions.is_empty() {
        return 0;
    }

    let mut removals = vec![Vec::new(); func.blocks.len()];
    let mut applied = 0usize;
    for promotion in promotions {
        let inst = &mut func.blocks[promotion.block].instructions[promotion.producer];
        match inst {
            Instruction::Intrinsic {
                dest_ptr: Some(pointer),
                ..
            } if pointer.0 == promotion.tmp => {
                *pointer = Value(promotion.destination);
            }
            _ => {
                debug_assert!(false, "vector-temp producer changed during planning");
                continue;
            }
        }
        removals[promotion.block].push(promotion.memcpy);
        let tmp = allocas[&promotion.tmp];
        removals[tmp.block].push(tmp.instruction);
        applied += 1;
    }

    for (block, removed) in func.blocks.iter_mut().zip(&mut removals) {
        remove_instructions(block, removed);
        hoist_block_allocas(block);
    }
    applied
}

/// How a compiler-created vector home is retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HomeBypass {
    /// The home is a relay: its single reader is a `VecLoad` whose result is
    /// stored straight to the real destination. Redirect the producer's
    /// `dest_ptr` to that destination and delete the load/store pair.
    ///
    /// This mirrors `promote_in_function`, which performs the same redirect
    /// for the legacy `Memcpy` relay. The generic family spells the copy as
    /// `VecLoad`+`VecStore`, which that pass cannot see, so it survived as a
    /// full stack roundtrip per operation.
    Relay { destination: u32 },
    /// The home is a spill of a register value (`VecStore*`), and every
    /// reader is a full-width vector read. Hand the stored register to the
    /// readers and delete the store.
    Spill,
    /// The home is the memory image of the producing intrinsic's OWN register
    /// result (`dest_ptr` names the home, `dest` names the register), and
    /// every reader is a whole-vector load of that home. Substitute the
    /// register for each load's result and retire the memory write.
    ///
    /// This is the width-independent sibling of `Relay`: `Relay` requires the
    /// read to be stored straight back (a contiguous producer/load/store
    /// triple), while this shape consumes the value in arithmetic. It is what
    /// `const __m256i k = _mm256_set1_epi64x(3);` inside a loop lowers to --
    /// one `vpbroadcastq`, a spill of it to the home, and a reload per use.
    Result,
}

/// One planned home bypass.
struct HomeForward {
    block: usize,
    producer: usize,
    home: u32,
    kind: HomeBypass,
    /// Register value that replaces every read of the home. `None` for a
    /// relay, which re-points the producer instead of forwarding a value --
    /// using 0 as a placeholder would collide with real value id 0.
    value: Option<u32>,
    /// `(instruction, argument index)` reads rewritten in place.
    arg_rewrites: Vec<(usize, usize)>,
    /// Load results replaced by `value` (the `Result` shape): `(block,
    /// instruction)` pairs whose results are substituted everywhere, and
    /// which are then deleted.
    load_rewrites: Vec<(usize, usize)>,
    /// Instructions removed outright: the retired producer (`Spill`) and the
    /// relay's `VecStore` (`Relay`).
    dead: Vec<usize>,
}

/// True when `operand` is the canonical constant-zero offset slot the SIMD
/// lowering puts on whole-register loads and stores.
fn operand_is_const_zero(operand: &Operand) -> bool {
    matches!(
        operand,
        Operand::Const(IrConst::I8(0))
            | Operand::Const(IrConst::I16(0))
            | Operand::Const(IrConst::I32(0))
            | Operand::Const(IrConst::I64(0))
            | Operand::Const(IrConst::I128(0))
    )
}

/// Sentinel instruction index recorded for terminator uses. It shares the
/// real block id, so every consumer must compare against it by NAME, not by
/// trusting the block id: a value live across a branch must never be treated
/// as forwardable, and indexing an instruction list with it would panic.
const TERMINATOR: usize = usize::MAX;

/// Count how many instructions in `func` read `value`, per instruction.
/// Every use site of every value in `func`, built in one sweep.
///
/// `plan_home_forwards` needs the uses of a home for each candidate producer
/// and, on the relay path, of the loaded register as well. Scanning the whole
/// function per query makes planning quadratic in the size of the block being
/// rewritten; one sweep turns each query into a lookup. The IR is immutable
/// for the entire planning phase, so the index cannot go stale.
struct UseIndex(FxHashMap<u32, FxHashMap<(usize, usize), usize>>);

impl UseIndex {
    fn build(func: &IrFunction) -> Self {
        let mut index: FxHashMap<u32, FxHashMap<(usize, usize), usize>> =
            FxHashMap::with_capacity_and_hasher(
                (map_capacity(func) / 8).max(8),
                Default::default(),
            );
        for (bi, b) in func.blocks.iter().enumerate() {
            for (ii, i) in b.instructions.iter().enumerate() {
                i.for_each_used_value(|v| {
                    *index.entry(v).or_default().entry((bi, ii)).or_insert(0) += 1;
                });
            }
            b.terminator.for_each_used_value(|v| {
                *index
                    .entry(v)
                    .or_default()
                    .entry((bi, TERMINATOR))
                    .or_insert(0) += 1;
            });
        }
        Self(index)
    }

    /// The use sites of `value`, if it has any.
    fn uses(&self, value: u32) -> Option<&FxHashMap<(usize, usize), usize>> {
        self.0.get(&value)
    }

    /// The sole use site of a value, when it is read exactly once.
    fn single_use_site(&self, value: u32) -> Option<((usize, usize), usize)> {
        let sites = self.0.get(&value)?;
        if sites.len() != 1 {
            return None;
        }
        sites.iter().next().map(|(&site, &n)| (site, n))
    }

    /// True when `forwarded` accounts for every use of `value` exactly.
    /// Allocation-free: the query compares against the index in place rather
    /// than cloning it.
    fn matches(&self, value: u32, forwarded: &FxHashMap<(usize, usize), usize>) -> bool {
        match self.0.get(&value) {
            None => forwarded.is_empty(),
            Some(uses) => uses == forwarded,
        }
    }
}

/// Width of the vector REGISTER carried at intrinsic argument position
/// `index`, or `None` when that position does not hold a whole vector
/// register.
///
/// This is the dual of [`intrinsic_arg_required_alignment`]. That table is
/// the audited list of argument positions that name an ADDRESS; every
/// position it claims must keep an address, because the backend dereferences
/// it. Substituting a forwarded register there hands the emitter the vector's
/// own bit pattern as a pointer.
///
/// That is not hypothetical. `AddSs128`/`SubSs128`/`AddSd128`/`SubSd128` are
/// `is_sse_fp_128_destructive_binary`, so both of their operands are
/// addresses of 16-byte slots, not registers. Forwarding a spill into one of
/// them made `_mm_cvtss_si64` dereference `0x4b000000` -- the 8388608.0f
/// round-trip constant -- and fault on i686.
///
/// The table therefore fails closed: a position is forwardable only when it
/// is positively known to carry a register of exactly the home's width.
fn vector_register_arg_width(op: IntrinsicOp, index: usize) -> Option<usize> {
    // Anything the alignment table claims is an address, never a register.
    if intrinsic_arg_required_alignment(op, index).is_some() {
        return None;
    }
    // `VecStore*`: args[0] is the stored register, args[1] the destination
    // address, args[2] the byte offset.
    if let Some(width) = whole_vector_store_width(op) {
        return (index == 0).then_some(width);
    }
    None
}

/// The stored register value of a whole-register `VecStore*` that writes
/// exactly `width` bytes to `home`.
fn as_whole_vector_store(inst: &Instruction, width: usize, home: u32) -> Option<u32> {
    let Instruction::Intrinsic {
        dest,
        op,
        dest_ptr,
        args,
    } = inst
    else {
        return None;
    };
    // A store has no register result; anything with `dest` is a computation.
    if dest.is_some() {
        return None;
    }
    if whole_vector_store_width(*op) != Some(width) {
        return None;
    }
    // `emit_vec_store` shape: args = [value, ptr, 0].
    let (Some(Operand::Value(src)), Some(Operand::Value(ptr)), Some(off)) =
        (args.first(), args.get(1), args.get(2))
    else {
        return None;
    };
    if !operand_is_const_zero(off) {
        return None;
    }
    // The store must target the home being analysed: a store to any other
    // slot says nothing about this home's contents.
    if dest_ptr.as_ref()?.0 != home || ptr.0 != home {
        return None;
    }
    Some(src.0)
}

/// The destination of the exact whole-register store `VecStore* [ld, dst, 0]`.
///
/// `dest_ptr` alone is not a store contract: the stored VALUE must be the
/// reload, the address operand must agree with the effect destination, and
/// the offset must be zero. Extra operands and malformed lookalikes fail closed.
fn relay_store_destination(inst: &Instruction, width: usize, ld: u32) -> Option<u32> {
    let Instruction::Intrinsic {
        dest,
        op,
        dest_ptr,
        args,
    } = inst
    else {
        return None;
    };
    if dest.is_some() || whole_vector_store_width(*op) != Some(width) || args.len() != 3 {
        return None;
    }
    if !matches!(&args[0], Operand::Value(v) if v.0 == ld) || !operand_is_const_zero(&args[2]) {
        return None;
    }
    let Operand::Value(ptr) = &args[1] else {
        return None;
    };
    let dst = dest_ptr.as_ref()?.0;
    (ptr.0 == dst).then_some(dst)
}

/// Object root for a relay destination, following only pointer-preserving
/// copies/casts and GEPs with a literal constant offset. The shared root
/// analysis deliberately stops at nonzero GEPs because it proves the *exact*
/// address; aliasing a private compiler home only needs the enclosing object.
/// A constant offset from a parameter/global cannot name a private alloca.
/// For an alloca, every moved byte must stay inside the object. Variable or
/// negative offsets, cycles and integer-derived pointers fail closed.
fn relay_destination_object_root(
    mut value: u32,
    func: &IrFunction,
    value_defs: &FxHashMap<u32, (usize, usize)>,
    roots: &FxHashMap<u32, PointerRoot>,
    allocas: &FxHashMap<u32, AllocaInfo>,
    width: usize,
) -> Option<PointerRoot> {
    for _ in 0..16 {
        if let Some(&root) = roots.get(&value) {
            return Some(root);
        }
        let &(block, instr) = value_defs.get(&value)?;
        match func.blocks.get(block)?.instructions.get(instr)? {
            Instruction::GetElementPtr { base, offset, .. } => {
                let Operand::Const(offset) = offset else {
                    return None;
                };
                let offset = offset.to_i128()?;
                if offset < 0 {
                    return None;
                }
                let offset = usize::try_from(offset).ok()?;
                if let Some(info) = allocas.get(&base.0) {
                    if offset.checked_add(width)? > info.size {
                        return None;
                    }
                }
                value = base.0;
            }
            Instruction::Copy {
                src: Operand::Value(src),
                ..
            }
            | Instruction::Cast {
                src: Operand::Value(src),
                from_ty: IrType::Ptr,
                to_ty: IrType::Ptr,
                ..
            } => value = src.0,
            _ => return None,
        }
    }
    None
}

/// Conservative interval test for a private spill home. Forwarding the
/// stored register deletes the home's defining store, so every intervening
/// access must be unable to observe or change those bytes. Rooted accesses to
/// a proven-distinct object are harmless; unknown pointer roots, calls,
/// atomics, fences and volatile/segment effects fail closed.
fn spill_home_may_be_clobbered(
    inst: &Instruction,
    home: u32,
    roots: &FxHashMap<u32, PointerRoot>,
) -> bool {
    let target = Value(home);
    let may_alias = |ptr: u32| write_may_clobber(target, roots.get(&ptr).copied(), roots);
    match inst {
        Instruction::Store {
            ptr,
            volatile,
            seg_override,
            ..
        }
        | Instruction::Load {
            ptr,
            volatile,
            seg_override,
            ..
        } => *volatile || *seg_override != AddressSpace::Default || may_alias(ptr.0),
        Instruction::Memcpy { dest, src, .. } => may_alias(dest.0) || may_alias(src.0),
        Instruction::VaArg { va_list_ptr, .. }
        | Instruction::VaStart { va_list_ptr }
        | Instruction::VaEnd { va_list_ptr } => may_alias(va_list_ptr.0),
        Instruction::VaCopy { dest_ptr, src_ptr } => may_alias(dest_ptr.0) || may_alias(src_ptr.0),
        Instruction::VaArgStruct {
            dest_ptr,
            va_list_ptr,
            ..
        } => may_alias(dest_ptr.0) || may_alias(va_list_ptr.0),
        // Operands are untyped here. Every Value exposed to a pure intrinsic
        // must have a proven-distinct root, even at a position the address
        // table does not classify. A constant in an audited address position
        // is an absolute address and also fails closed. This deliberately
        // sacrifices forwarding across register-only computations rather than
        // guessing which unclassified operand might be a pointer.
        Instruction::Intrinsic {
            dest_ptr, op, args, ..
        } => {
            if !op.is_pure() {
                return true;
            }
            if let Some(pointer) = dest_ptr {
                if may_alias(pointer.0) {
                    return true;
                }
            }
            for (idx, arg) in args.iter().enumerate() {
                match arg {
                    Operand::Value(pointer) => {
                        if may_alias(pointer.0) {
                            return true;
                        }
                    }
                    Operand::Const(_) => {
                        if intrinsic_arg_required_alignment(*op, idx).is_some() {
                            return true;
                        }
                    }
                }
            }
            false
        }
        Instruction::AtomicLoad { .. }
        | Instruction::AtomicRmw { .. }
        | Instruction::AtomicInc { .. }
        | Instruction::AtomicCmpxchg { .. }
        | Instruction::AtomicStore { .. }
        | Instruction::Fence { .. }
        | Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::InlineAsm { .. }
        | Instruction::PgoCounterInc { .. }
        | Instruction::StackRestore { .. }
        | Instruction::DynAlloca { .. }
        | Instruction::SetStaticChain { .. }
        | Instruction::InitTrampoline { .. }
        | Instruction::NonlocalGotoSave { .. }
        | Instruction::NonlocalGoto { .. } => true,
        _ => false,
    }
}

/// Plan every safe vector-home bypass in `func`.
///
/// The gate is a whitelist, not a blacklist: a home is retired only when
/// *every* use of it is accounted for as either the single defining write
/// (plus its address slot) or a read this plan rewrites. A second write, a
/// narrower or unclassified read, a use before the definition, a use in
/// another block, or an escape into a call or a pointer store leaves the two
/// counts unequal and aborts the home.
///
/// That exactness is the safety argument. Both bypass forms stop the write
/// that previously defined the home, so any reader the plan failed to
/// classify would silently observe whatever stale bytes the stack slot
/// happens to hold. Requiring the per-instruction use counts to match the
/// rewritten counts is what rules that out; there is no "probably fine"
/// path here.
fn plan_home_forwards(
    func: &IrFunction,
    allocas: &FxHashMap<u32, AllocaInfo>,
    value_defs: &FxHashMap<u32, (usize, usize)>,
    roots: &FxHashMap<u32, PointerRoot>,
    allow_result_forward: bool,
) -> Vec<HomeForward> {
    let use_index = UseIndex::build(func);
    // Built on first use: most functions have no register-result home at all,
    // and a per-function dominator tree is not free.
    let mut cfg: Option<crate::ir::analysis::CfgAnalysis> = None;
    let mut plans = Vec::new();
    for (block_idx, block) in func.blocks.iter().enumerate() {
        for (producer, inst) in block.instructions.iter().enumerate() {
            let Instruction::Intrinsic {
                dest, op, dest_ptr, ..
            } = inst
            else {
                continue;
            };
            let Some(home_ptr) = dest_ptr else { continue };
            let home = home_ptr.0;
            let Some(info) = allocas.get(&home) else {
                continue;
            };
            if info.volatile || info.semantic_volatile {
                continue;
            }
            // The write must cover and OVERWRITE the entire object. An
            // accumulator reads its old destination; moving that read to a
            // different object changes the computation, not just the write.
            let width = match dest {
                Some(_) => {
                    if !intrinsic_overwrites_full_result(*op) {
                        continue;
                    }
                    match temp_result_width(*op) {
                        Some(w) if w == info.size => w,
                        _ => continue,
                    }
                }
                None => match whole_vector_store_width(*op) {
                    Some(w) if w == info.size => w,
                    _ => continue,
                },
            };
            let Some(home_uses) = use_index.uses(home) else {
                continue;
            };
            let mut forwarded: FxHashMap<(usize, usize), usize> = FxHashMap::default();
            let mut arg_rewrites = Vec::new();
            let mut dead = Vec::new();
            // Register-result shape: the home is the memory image of this
            // instruction's own `dest`, and every reader is a whole-vector
            // load.  Tried first because it proves its own complete use
            // accounting and needs no adjacency; the relay below then only has
            // to handle the read-modify-store triple this shape rejects.
            if allow_result_forward && let Some(register) = dest {
                // A producer that is itself a direct full-width load has a
                // canonical MEMORY form (`VecLoad*`), and the load
                // canonicalizer downstream turns the home round-trip into it;
                // a memory operand folds into the consumer, a register value
                // does not.  Leave those to that pass -- forwarding the
                // register here would replace a foldable load with a separate
                // one (measured: `_mm256_storeu_ps(q, a+b)` went 4 -> 8).
                if direct_vector_load_width(*op).is_none()
                    && register_result_form_is_self_contained(*op)
                {
                    if let Some(plan) = plan_result_forward(
                        block_idx, producer, home, width, register.0, home_uses, &use_index,
                        &mut cfg, func,
                    ) {
                        plans.push(plan);
                        continue;
                    }
                }
            }
            let plan = match dest {
                // Prove the CONTIGUOUS triple producer -> home;
                // ld = VecLoad(home, 0); VecStore(dst) <- ld. Moving a write
                // across even one call or scalar store can change which write
                // wins. Contiguity removes the destination-observation interval.
                Some(_) => {
                    let reader = producer + 1;
                    let store = producer + 2;
                    let Some(r_inst) = block.instructions.get(reader) else {
                        continue;
                    };
                    let Some(s_inst) = block.instructions.get(store) else {
                        continue;
                    };
                    let Instruction::Intrinsic {
                        dest: Some(ld),
                        op: r_op,
                        dest_ptr: None,
                        args: r_args,
                    } = r_inst
                    else {
                        continue;
                    };
                    if !whole_vector_load(*r_op)
                        || temp_result_width(*r_op) != Some(width)
                        || r_args.len() != 2
                        || !matches!(&r_args[0], Operand::Value(v) if v.0 == home)
                        || !operand_is_const_zero(&r_args[1])
                    {
                        continue;
                    }
                    if use_index.single_use_site(ld.0) != Some(((block_idx, store), 1)) {
                        continue;
                    }
                    let Some(destination) = relay_store_destination(s_inst, width, ld.0) else {
                        continue;
                    };
                    if destination == home {
                        continue;
                    }
                    // Unequal SSA IDs are not disjointness. An integer-derived
                    // destination could still designate the private home.
                    let destination_root = roots.get(&destination).copied().or_else(|| {
                        relay_destination_object_root(
                            destination,
                            func,
                            value_defs,
                            roots,
                            allocas,
                            width,
                        )
                    });
                    if write_may_clobber(Value(home), destination_root, roots) {
                        continue;
                    }
                    if let Some(dst) = allocas.get(&destination) {
                        if dst.volatile || dst.semantic_volatile || width > dst.size {
                            continue;
                        }
                        if intrinsic_dest_required_alignment(*op, true, dst.size)
                            .is_none_or(|need| need > dst.align)
                        {
                            continue;
                        }
                    }
                    // The moved pointer use must be dominated by its actual
                    // definition, including ParamRefs and GEPs, not just allocas.
                    let Some(&(db, di)) = value_defs.get(&destination) else {
                        continue;
                    };
                    if db != block_idx || di >= producer {
                        continue;
                    }
                    *forwarded.entry((block_idx, producer)).or_insert(0) += 1;
                    *forwarded.entry((block_idx, reader)).or_insert(0) += 1;
                    dead.push(reader);
                    dead.push(store);
                    HomeForward {
                        block: block_idx,
                        producer,
                        home,
                        kind: HomeBypass::Relay { destination },
                        value: None,
                        arg_rewrites: Vec::new(),
                        load_rewrites: Vec::new(),
                        dead,
                    }
                }
                // Spill: a whole-register store defines the home; every other
                // mention is a whole-register VecStore VALUE operand.
                None => {
                    let Some(stored) = as_whole_vector_store(inst, width, home) else {
                        continue;
                    };
                    *forwarded.entry((block_idx, producer)).or_insert(0) += 2;
                    let mut aborted = false;
                    for (&(bi, ii), &n) in home_uses {
                        if bi == block_idx && ii == producer {
                            continue;
                        }
                        if bi != block_idx || ii == TERMINATOR || ii <= producer {
                            aborted = true;
                            break;
                        }
                        let Some(r_inst) = block.instructions.get(ii) else {
                            aborted = true;
                            break;
                        };
                        let Instruction::Intrinsic {
                            dest: None,
                            op: r_op,
                            dest_ptr: r_dp,
                            args: r_args,
                        } = r_inst
                        else {
                            aborted = true;
                            break;
                        };
                        if r_dp.is_some_and(|p| p.0 == home) {
                            aborted = true;
                            break;
                        }
                        if whole_vector_store_width(*r_op) != Some(width)
                            || vector_register_arg_width(*r_op, 0) != Some(width)
                        {
                            aborted = true;
                            break;
                        }
                        let mentions: Vec<usize> = r_args
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, arg)| {
                                matches!(arg, Operand::Value(v) if v.0 == home).then_some(idx)
                            })
                            .collect();
                        if mentions.as_slice() != [0] || n != 1 {
                            aborted = true;
                            break;
                        }
                        arg_rewrites.push((ii, 0));
                        *forwarded.entry((bi, ii)).or_insert(0) += 1;
                    }
                    if aborted || arg_rewrites.is_empty() {
                        continue;
                    }
                    // Scan the union of spill-to-reader intervals once. The
                    // final reader's destination write is irrelevant (the home
                    // is dead); earlier reader writes must be proven disjoint.
                    arg_rewrites.sort_unstable_by_key(|(idx, _)| *idx);
                    let last_reader = arg_rewrites.last().map(|(idx, _)| *idx).unwrap_or(producer);
                    let readers: FxHashSet<usize> =
                        arg_rewrites.iter().map(|(idx, _)| *idx).collect();
                    for idx in producer + 1..=last_reader {
                        let between = &block.instructions[idx];
                        if readers.contains(&idx) {
                            if idx == last_reader {
                                continue;
                            }
                            let Instruction::Intrinsic {
                                dest_ptr: Some(reader_dest),
                                ..
                            } = between
                            else {
                                aborted = true;
                                break;
                            };
                            if write_may_clobber(
                                Value(home),
                                roots.get(&reader_dest.0).copied(),
                                roots,
                            ) {
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                        if spill_home_may_be_clobbered(between, home, roots) {
                            aborted = true;
                            break;
                        }
                    }
                    if aborted {
                        continue;
                    }
                    dead.push(producer);
                    HomeForward {
                        block: block_idx,
                        producer,
                        home,
                        kind: HomeBypass::Spill,
                        value: Some(stored),
                        arg_rewrites,
                        load_rewrites: Vec::new(),
                        dead,
                    }
                }
            };
            if home_uses != &forwarded {
                continue;
            }
            plans.push(plan);
        }
    }
    plans
}

/// Plan the register-result shape for one home.
///
/// Preconditions, each a correctness condition:
///
/// * the producing intrinsic both writes the home (`dest_ptr`) and produces a
///   register result (`dest`), and the write covers the whole object with a
///   non-accumulating op (checked by the caller: `width == home size`,
///   `intrinsic_overwrites_full_result`);
/// * the producer's single mention of the home is its `dest_ptr`, and the sole
///   mention at the producer site is that one — a producer that also reads the
///   home as an address operand is a read-modify-write and is refused;
/// * every other mention of the home in the FUNCTION is a whole-vector load of
///   the home's base at offset zero, of exactly the home's width, with no
///   destination pointer of its own.  Any other use (an escaping pointer, a
///   `Memcpy`, a scalar load, a store, a call argument) makes the bytes
///   observable somewhere the substitution cannot follow, so it is refused;
/// * the producer dominates every load, and in the producing block it precedes
///   it.  A load before its definition would be uninitialized memory, and
///   rewriting it to a value that does not dominate its uses would produce
///   invalid SSA.
///
/// The `device` of the rewrite is the load's *result*: replacing the loads and
/// retiring the `dest_ptr` write leaves the intrinsic as the plain register
/// computation it already was, so no new register pressure is introduced and
/// the value the loads read is bit-identical by construction.
fn plan_result_forward(
    block_idx: usize,
    producer: usize,
    home: u32,
    width: usize,
    register: u32,
    home_uses: &FxHashMap<(usize, usize), usize>,
    use_index: &UseIndex,
    cfg: &mut Option<crate::ir::analysis::CfgAnalysis>,
    func: &IrFunction,
) -> Option<HomeForward> {
    let builder = cfg.get_or_insert_with(|| crate::ir::analysis::CfgAnalysis::build(func));
    let dominators = crate::ir::analysis::DominanceChecker::new(builder.num_blocks, &builder.idom);
    let mut load_rewrites: Vec<(usize, usize)> = Vec::new();
    let mut arg_reads: Vec<(usize, usize)> = Vec::new();
    for (&(bi, ii), &mentions) in home_uses {
        if bi == block_idx && ii == producer {
            // Exactly the `dest_ptr` write; the address operands of a
            // read-modify-write producer would show up as extra mentions.
            if mentions != 1 {
                return None;
            }
            continue;
        }
        if ii == TERMINATOR || mentions != 1 {
            return None;
        }
        let r_inst = func.blocks.get(bi)?.instructions.get(ii)?;
        // A direct register READ of the home: the home is a vector-register
        // operand of a consumer that takes register values (see
        // `value_consumer_arg_width`). Same block and after the producer only,
        // because the rewrite list addresses the producer's block.
        if let Instruction::Intrinsic {
            op: r_op,
            args: r_args,
            dest_ptr: r_dp,
            ..
        } = r_inst
        {
            if !whole_vector_load(*r_op) && bi == block_idx && ii > producer {
                let slots: Vec<usize> = r_args
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, a)| {
                        matches!(a, Operand::Value(v) if v.0 == home).then_some(idx)
                    })
                    .collect();
                if slots.len() == 1
                    && value_consumer_arg_width(*r_op, slots[0]) == Some(width)
                    && r_dp.is_none_or(|p| p.0 != home)
                {
                    arg_reads.push((ii, slots[0]));
                    continue;
                }
            }
        }
        let Instruction::Intrinsic {
            dest: Some(ld),
            op: r_op,
            dest_ptr: None,
            args: r_args,
        } = r_inst
        else {
            return None;
        };
        if !whole_vector_load(*r_op)
            || temp_result_width(*r_op) != Some(width)
            || r_args.len() != 2
            || !matches!(&r_args[0], Operand::Value(v) if v.0 == home)
            || !operand_is_const_zero(&r_args[1])
        {
            return None;
        }
        // A load whose single reader is a store-like intrinsic (one with a
        // `dest_ptr`, whatever its operand spelling) is the RELAY's shape:
        // re-pointing the producer at that destination removes both the load
        // and the store, which is strictly less work than a register
        // substitution plus `vector_store_forward`.  Defer to the relay so the
        // two rewrites never fight over one home; when the relay's own
        // preconditions fail, nothing is rewritten (fail closed) -- a
        // malformed store must not become legal merely because a second,
        // broader rewrite exists.
        // A load nobody reads is dead code, not a forwarding opportunity:
        // retiring it here would also have to argue about the home write, and
        // DCE already owns that decision.
        if use_index.uses(ld.0).is_none() {
            return None;
        }
        if let Some(((sbi, sii), 1)) = use_index.single_use_site(ld.0) {
            if let Some(Instruction::Intrinsic {
                dest_ptr: Some(_), ..
            }) = func.blocks.get(sbi).and_then(|b| b.instructions.get(sii))
            {
                return None;
            }
        }
        // The register result must be available where the load's value is
        // used: the producer has to dominate the load, and precede it inside
        // one block.  Dominance then covers every transitive use, because the
        // rest of the function already satisfies SSA dominance for `ld`.
        if !dominators.dominates(block_idx, bi) || (bi == block_idx && ii <= producer) {
            return None;
        }
        load_rewrites.push((bi, ii));
    }
    if load_rewrites.is_empty() && arg_reads.is_empty() {
        return None;
    }
    load_rewrites.sort_unstable();
    arg_reads.sort_unstable();
    Some(HomeForward {
        block: block_idx,
        producer,
        home,
        kind: HomeBypass::Result,
        value: Some(register),
        arg_rewrites: arg_reads,
        load_rewrites,
        dead: Vec::new(),
    })
}

/// Drop plans that would depend on an instruction another plan deletes.
///
/// Every plan is computed against the pre-transform IR, so two homes can
/// interact: a relay that retires `store X` may delete the very instruction a
/// neighbouring spill names as its producer. Applying both would leave the
/// spill's rewritten readers pointing at a value whose definition no longer
/// exists -- exactly the "use of undefined value" an IR verifier catches, and
/// a miscompile if it ever slipped through.
///
/// Deletions are monotone: dropping a plan only ever removes entries from the
/// deleted set, which can never create a new dependency. One filtering round
/// against the full set is therefore already a fixed point.
fn prune_conflicting_plans(
    plans: Vec<HomeForward>,
    value_defs: &FxHashMap<u32, (usize, usize)>,
) -> Vec<HomeForward> {
    if plans.len() < 2 {
        return plans;
    }
    let mut all_dead: FxHashSet<(usize, usize)> = FxHashSet::default();
    let mut retired_spill_homes: FxHashSet<u32> = FxHashSet::default();
    for plan in &plans {
        for &instr in &plan.dead {
            all_dead.insert((plan.block, instr));
        }
        if matches!(plan.kind, HomeBypass::Spill) {
            retired_spill_homes.insert(plan.home);
        }
    }
    plans
        .into_iter()
        .filter(|plan| {
            let own: FxHashSet<(usize, usize)> =
                plan.dead.iter().map(|&i| (plan.block, i)).collect();
            let hazard = |slot: (usize, usize)| all_dead.contains(&slot) && !own.contains(&slot);
            // Our own producer must survive a neighbouring relay's deletion.
            if hazard((plan.block, plan.producer)) {
                return false;
            }
            // A relay cannot replace a home whose defining spill disappears:
            // the spill's rewritten readers would ignore the relay's write.
            if let HomeBypass::Relay { destination } = plan.kind {
                if let Some(&slot) = value_defs.get(&destination) {
                    if hazard(slot) {
                        return false;
                    }
                }
                if retired_spill_homes.contains(&destination) {
                    return false;
                }
            }
            // Readers we rewrite must survive.
            if plan
                .arg_rewrites
                .iter()
                .any(|(i, _)| hazard((plan.block, *i)))
            {
                return false;
            }
            // The forwarded register must still be defined. A relay chain
            // deletes the reload that produced it, so a neighbouring spill
            // handing that same register to its readers would leave them
            // pointing at a definition that no longer exists.
            if let Some(value) = plan.value {
                if let Some(&slot) = value_defs.get(&value) {
                    if all_dead.contains(&slot) {
                        return false;
                    }
                }
            }
            true
        })
        .collect()
}

/// Retire compiler-created vector homes by handing the producer's register
/// value straight to its readers. Returns the number of homes bypassed.
fn forward_vector_home_results_inner(func: &mut IrFunction, allow_result_forward: bool) -> usize {
    let allocas = collect_allocas(func);
    if allocas.is_empty() {
        return 0;
    }
    let mut value_defs: FxHashMap<u32, (usize, usize)> = FxHashMap::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (ii, i) in b.instructions.iter().enumerate() {
            if let Some(def) = i.dest() {
                value_defs.insert(def.0, (bi, ii));
            }
        }
    }
    let PointerRootAnalysis { roots, .. } = pointer_root_analysis(func);
    let plans = prune_conflicting_plans(
        plan_home_forwards(func, &allocas, &value_defs, &roots, allow_result_forward),
        &value_defs,
    );
    if plans.is_empty() {
        return 0;
    }

    let mut dead: Vec<(usize, usize)> = Vec::new();
    let mut applied = 0usize;
    for plan in plans {
        // 1. Rewrite forwarded argument reads to the register value.
        for (instr, idx) in &plan.arg_rewrites {
            if let Instruction::Intrinsic { args, .. } =
                &mut func.blocks[plan.block].instructions[*instr]
            {
                // A relay never performs argument rewrites, so a plan that
                // reaches here always carries the register it forwards.
                if let (Some(slot), Some(value)) = (args.get_mut(*idx), plan.value) {
                    *slot = Operand::Value(Value(value));
                }
            }
        }
        // 2. Substitute the register result for every load of the home, then
        //    retire the load.  The map is built once per plan so each block is
        //    rewritten in a single pass rather than once per load.
        if !plan.load_rewrites.is_empty() {
            let Some(register) = plan.value else {
                debug_assert!(false, "result-forwarding plan without a value");
                continue;
            };
            let mut map: FxHashMap<u32, u32> = FxHashMap::default();
            for &(bi, ii) in &plan.load_rewrites {
                if let Some(Instruction::Intrinsic { dest: Some(ld), .. }) =
                    func.blocks[bi].instructions.get(ii)
                {
                    map.insert(ld.0, register);
                }
            }
            for block in func.blocks.iter_mut() {
                for inst in block.instructions.iter_mut() {
                    replace_values_in_inst_map(inst, &map);
                }
                replace_values_in_terminator_map(&mut block.terminator, &map);
            }
            for &(bi, ii) in &plan.load_rewrites {
                dead.push((bi, ii));
            }
        }
        // 3. Retire the producer's home write.
        match plan.kind {
            HomeBypass::Relay { destination } => {
                if let Instruction::Intrinsic { dest_ptr, .. } =
                    &mut func.blocks[plan.block].instructions[plan.producer]
                {
                    *dest_ptr = Some(Value(destination));
                }
            }
            HomeBypass::Result => {
                // The register result already carries the bytes; the write to
                // the (now dead) home is what kept the value in memory.
                if let Instruction::Intrinsic { dest_ptr, .. } =
                    &mut func.blocks[plan.block].instructions[plan.producer]
                {
                    *dest_ptr = None;
                }
            }
            HomeBypass::Spill => {}
        }
        for instr in &plan.dead {
            dead.push((plan.block, *instr));
        }
        applied += 1;
    }

    // 4. Drop retired instructions, then any alloca left with no remaining
    //    use. `remove_instructions` sorts and de-duplicates per block.
    let mut per_block: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (block, instr) in &dead {
        per_block.entry(*block).or_default().push(*instr);
    }
    for (block_idx, mut removed) in per_block {
        if let Some(block) = func.blocks.get_mut(block_idx) {
            remove_instructions(block, &mut removed);
        }
    }
    if applied > 0 {
        remove_unused_allocas(func);
    }
    applied
}

/// Delete allocas whose results are no longer read anywhere.
fn remove_unused_allocas(func: &mut IrFunction) -> usize {
    let mut used: FxHashSet<u32> = FxHashSet::default();
    for block in &func.blocks {
        for inst in &block.instructions {
            inst.for_each_used_value(|v| {
                used.insert(v);
            });
        }
        block.terminator.for_each_used_value(|v| {
            used.insert(v);
        });
    }
    let mut dead: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (block_idx, block) in func.blocks.iter().enumerate() {
        for (instr_idx, inst) in block.instructions.iter().enumerate() {
            if let Instruction::Alloca {
                dest,
                volatile,
                semantic_volatile,
                ..
            } = inst
            {
                if !*volatile && !*semantic_volatile && !used.contains(&dest.0) {
                    dead.entry(block_idx).or_default().push(instr_idx);
                }
            }
        }
    }
    let mut removed = 0usize;
    for (block_idx, mut indices) in dead {
        if let Some(block) = func.blocks.get_mut(block_idx) {
            let before = block.instructions.len();
            remove_instructions(block, &mut indices);
            removed += before - block.instructions.len();
        }
    }
    removed
}

/// Bypass compiler-created vector homes across the module.
///
/// `allow_result_forward` gates the register-result (`dest_ptr: None`) bypass
/// on targets whose backend supports value-form vector intrinsics (x86-64).
/// Other targets (e.g. i686) reject value-form vector ops in codegen and keep
/// only the memory-relay bypass.
pub(crate) fn forward_vector_homes_for_target(
    module: &mut IrModule,
    allow_result_forward: bool,
) -> usize {
    module
        .functions
        .iter_mut()
        .filter(|func| !func.is_declaration && !func.blocks.is_empty())
        .map(|func| forward_vector_home_results_inner(func, allow_result_forward))
        .sum()
}

#[cfg(test)]
fn forward_vector_home_results(func: &mut IrFunction) -> usize {
    forward_vector_home_results_inner(func, true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerRoot {
    Alloca(u32),
    Global,
    Param { index: usize, noalias: bool },
}

enum RootRule {
    Unary {
        dest: u32,
        source: u32,
    },
    Merge {
        dest: u32,
        sources: Vec<u32>,
    },
    Offset {
        dest: u32,
        lhs: Option<u32>,
        rhs: Option<u32>,
        identity: bool,
    },
}

/// Iterative Kosaraju decomposition used to recognize loop-carried pointer
/// phis without recursion or optimistic alias assumptions.
fn strongly_connected_components(edges: &[Vec<usize>]) -> Vec<usize> {
    let mut visited = vec![false; edges.len()];
    let mut order = Vec::with_capacity(edges.len());
    for start in 0..edges.len() {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut stack = vec![(start, 0usize)];
        while let Some((node, next_edge)) = stack.last_mut() {
            if *next_edge < edges[*node].len() {
                let successor = edges[*node][*next_edge];
                *next_edge += 1;
                if !visited[successor] {
                    visited[successor] = true;
                    stack.push((successor, 0));
                }
            } else {
                order.push(*node);
                stack.pop();
            }
        }
    }

    let mut reverse = vec![Vec::new(); edges.len()];
    for (node, successors) in edges.iter().enumerate() {
        for &successor in successors {
            reverse[successor].push(node);
        }
    }
    let mut component = vec![usize::MAX; edges.len()];
    let mut next_component = 0usize;
    for &start in order.iter().rev() {
        if component[start] != usize::MAX {
            continue;
        }
        component[start] = next_component;
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &predecessor in &reverse[node] {
                if component[predecessor] == usize::MAX {
                    component[predecessor] = next_component;
                    stack.push(predecessor);
                }
            }
        }
        next_component += 1;
    }
    component
}

/// Find SCC seeds only when every rule in the SCC preserves its address.
fn cyclic_root_seeds(
    rules: &[RootRule],
    rule_sources: &[Vec<u32>],
    dense: &FxHashMap<u32, usize>,
    component: &[usize],
) -> Vec<Option<u32>> {
    let count = component.iter().copied().max().unwrap_or(0) + 1;
    let mut external: Vec<FxHashSet<u32>> = (0..count)
        .map(|_| FxHashSet::with_capacity_and_hasher(2, Default::default()))
        .collect();
    let mut opaque = vec![false; count];
    for (rule, sources) in rules.iter().zip(rule_sources) {
        let dest = match rule {
            RootRule::Unary { dest, .. }
            | RootRule::Merge { dest, .. }
            | RootRule::Offset { dest, .. } => *dest,
        };
        let id = component[dense[&dest]];
        if matches!(
            rule,
            RootRule::Offset {
                identity: false,
                ..
            }
        ) {
            opaque[id] = true;
        }
        for &source in sources {
            if component[dense[&source]] != id {
                external[id].insert(source);
            }
        }
    }
    external
        .iter()
        .enumerate()
        .map(|(id, sources)| {
            if sources.len() == 1 && !opaque[id] {
                sources.iter().next().copied()
            } else {
                None
            }
        })
        .collect()
}

pub(crate) struct PointerRootAnalysis {
    roots: FxHashMap<u32, PointerRoot>,
    /// Values whose pointer depends on a loop-carried pointer recurrence.
    recurrence_derived: FxHashSet<u32>,
}

/// Compute object roots with a dependency worklist.  The SCC decomposition is
/// O(V+E) and the worklist fires each rule at most once per known source, so
/// the total cost is O(V + Σ rule arity²) — for the small-arities found in
/// real IR (phi width, select, offset) this is linear in practice and it
/// never degrades into the repeated full-function fixpoint scan.  Loop phis
/// are handled through the single-seed cycle shortcut; multi-seed pointer
/// cycles stay unknown.
impl PointerRootAnalysis {
    /// The object root `value` points into, when the analysis could name one.
    /// `None` means "unknown": a merged pointer, a value loaded from memory,
    /// or a loop-carried recurrence. Callers must fail closed on `None`.
    pub(crate) fn root_of(&self, value: u32) -> Option<PointerRoot> {
        // Copied rather than referenced so callers cannot accidentally rely on
        // the map outliving the analysis.
        self.roots.get(&value).copied()
    }
}

pub(crate) fn pointer_root_analysis(func: &IrFunction) -> PointerRootAnalysis {
    let estimate = map_capacity(func);
    let mut roots = FxHashMap::with_capacity_and_hasher(estimate, Default::default());
    let mut rules = Vec::new();

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Alloca { dest, .. } => {
                    roots.insert(dest.0, PointerRoot::Alloca(dest.0));
                }
                Instruction::GlobalAddr { dest, .. } => {
                    roots.insert(dest.0, PointerRoot::Global);
                }
                Instruction::ParamRef {
                    dest,
                    param_idx,
                    ty: IrType::Ptr,
                } => {
                    roots.insert(
                        dest.0,
                        PointerRoot::Param {
                            index: *param_idx,
                            noalias: func
                                .params
                                .get(*param_idx)
                                .is_some_and(|param| param.noalias),
                        },
                    );
                }
                Instruction::GetElementPtr {
                    dest, base, offset, ..
                } => rules.push(RootRule::Offset {
                    dest: dest.0,
                    lhs: Some(base.0),
                    rhs: match offset {
                        Operand::Value(value) => Some(value.0),
                        Operand::Const(_) => None,
                    },
                    // GEP has no in-bounds flag. Only adding a literal zero
                    // proves the resulting address is still the same one.
                    identity: matches!(offset, Operand::Const(c) if c.to_i128() == Some(0)),
                }),
                Instruction::Copy {
                    dest,
                    src: Operand::Value(source),
                }
                | Instruction::Cast {
                    dest,
                    src: Operand::Value(source),
                    from_ty: IrType::Ptr,
                    to_ty: IrType::Ptr,
                } => rules.push(RootRule::Unary {
                    dest: dest.0,
                    source: source.0,
                }),
                Instruction::BinOp {
                    dest, op, lhs, rhs, ..
                } if matches!(
                    op,
                    crate::ir::reexports::IrBinOp::Add | crate::ir::reexports::IrBinOp::Sub
                ) =>
                {
                    rules.push(RootRule::Offset {
                        dest: dest.0,
                        lhs: match lhs {
                            Operand::Value(value) => Some(value.0),
                            Operand::Const(_) => None,
                        },
                        rhs: match rhs {
                            Operand::Value(value) => Some(value.0),
                            Operand::Const(_) => None,
                        },
                        // Integer arithmetic may reconstruct an arbitrary
                        // address, even when one input has a known root.
                        identity: false,
                    })
                }
                Instruction::Select {
                    dest,
                    true_val: Operand::Value(lhs),
                    false_val: Operand::Value(rhs),
                    ty: IrType::Ptr,
                    ..
                } => rules.push(RootRule::Merge {
                    dest: dest.0,
                    sources: vec![lhs.0, rhs.0],
                }),
                Instruction::Phi {
                    dest,
                    incoming,
                    ty: IrType::Ptr,
                } if incoming
                    .iter()
                    .all(|(op, _)| matches!(op, Operand::Value(_))) =>
                {
                    rules.push(RootRule::Merge {
                        dest: dest.0,
                        sources: incoming
                            .iter()
                            .filter_map(|(op, _)| match op {
                                Operand::Value(value) => Some(value.0),
                                Operand::Const(_) => None,
                            })
                            .collect(),
                    });
                }
                _ => {}
            }
        }
    }

    let rule_sources: Vec<Vec<u32>> = rules
        .iter()
        .map(|rule| match rule {
            RootRule::Unary { source, .. } => vec![*source],
            RootRule::Merge { sources, .. } => sources.clone(),
            RootRule::Offset { lhs, rhs, .. } => [*lhs, *rhs].into_iter().flatten().collect(),
        })
        .collect();
    let rule_dest = |rule: &RootRule| match rule {
        RootRule::Unary { dest, .. }
        | RootRule::Merge { dest, .. }
        | RootRule::Offset { dest, .. } => *dest,
    };

    // Collapse pointer-recurrence SCCs conceptually.  A component with exactly
    // one external dependency and only identity-preserving rules has a
    // unique seed (for example `p = phi(param, copy(p))`) and may use that
    // seed before its backedge root has been materialized. Components with
    // multiple external dependencies or opaque arithmetic remain unknown.
    //
    // Dense renumbering first: `func.max_value_id()` is the MODULE-wide
    // counter, so sizing the adjacency/component arrays by it would allocate
    // per-function arrays proportional to the whole TU (a function late in a
    // large file pays megabytes for a handful of values).  Collect exactly
    // the ids the rules mention and map them to a dense range; only rule
    // dests/sources are ever indexed.
    let mut dense_ids: Vec<u32> = rules
        .iter()
        .flat_map(|rule| {
            let mut ids: Vec<u32> = Vec::new();
            ids.push(rule_dest(rule));
            match rule {
                RootRule::Unary { source, .. } => ids.push(*source),
                RootRule::Merge { sources, .. } => ids.extend(sources.iter().copied()),
                RootRule::Offset { lhs, rhs, .. } => {
                    ids.extend([*lhs, *rhs].into_iter().flatten());
                }
            }
            ids
        })
        .collect();
    dense_ids.sort_unstable();
    dense_ids.dedup();
    let dense: FxHashMap<u32, usize> = dense_ids
        .iter()
        .enumerate()
        .map(|(index, &id)| (id, index))
        .collect();

    let mut edges = vec![Vec::new(); dense_ids.len()];
    for (rule, sources) in rules.iter().zip(&rule_sources) {
        let dest_index = dense[&rule_dest(rule)];
        edges[dest_index].extend(sources.iter().map(|&value| dense[&value]));
    }
    let component = strongly_connected_components(&edges);
    let component_count = component.iter().copied().max().unwrap_or(0) + 1;
    // Opaque arithmetic inside a cycle forbids the optimistic seed shortcut.
    let cyclic_seed = cyclic_root_seeds(&rules, &rule_sources, &dense, &component);

    let mut dependents: FxHashMap<u32, Vec<usize>> =
        FxHashMap::with_capacity_and_hasher(rules.len(), Default::default());
    for (rule_idx, sources) in rule_sources.iter().enumerate() {
        for &source in sources {
            dependents
                .entry(source)
                .or_insert_with(Vec::new)
                .push(rule_idx);
        }
    }

    let mut worklist: Vec<u32> = roots.keys().copied().collect();
    while let Some(known) = worklist.pop() {
        let Some(affected) = dependents.get(&known) else {
            continue;
        };
        for &rule_idx in affected {
            let (dest, derived) = match &rules[rule_idx] {
                RootRule::Unary { dest, source } => (*dest, roots.get(source).copied()),
                RootRule::Merge { dest, sources } => {
                    let dest_component = component[dense[dest]];
                    let seed_is_known = cyclic_seed[dest_component]
                        .and_then(|source| roots.get(&source))
                        .is_some();
                    let mut root: Option<&PointerRoot> = None;
                    let mut valid = true;
                    for source in sources {
                        if let Some(next) = roots.get(source) {
                            if root.is_some_and(|old| old != next) {
                                valid = false;
                                break;
                            }
                            root = Some(next);
                        } else if component[dense[source]] != dest_component || !seed_is_known {
                            valid = false;
                            break;
                        }
                    }
                    (*dest, valid.then(|| root.copied()).flatten())
                }
                RootRule::Offset {
                    dest,
                    lhs,
                    identity,
                    ..
                } => (
                    *dest,
                    if *identity {
                        lhs.and_then(|value| roots.get(&value)).copied()
                    } else {
                        None
                    },
                ),
            };
            if !roots.contains_key(&dest) {
                if let Some(root) = derived {
                    roots.insert(dest, root);
                    worklist.push(dest);
                }
            }
        }
    }

    let mut component_sizes = vec![0usize; component_count];
    for &id in &component {
        component_sizes[id] += 1;
    }
    let mut recurrence_derived =
        FxHashSet::with_capacity_and_hasher(rules.len().min(32), Default::default());
    let mut recurrence_work = Vec::new();
    for (dense_index, successors) in edges.iter().enumerate() {
        let id = component[dense_index];
        if component_sizes[id] > 1 || successors.contains(&dense_index) {
            let value = dense_ids[dense_index];
            if recurrence_derived.insert(value) {
                recurrence_work.push(value);
            }
        }
    }
    while let Some(value) = recurrence_work.pop() {
        if let Some(affected) = dependents.get(&value) {
            for &rule_idx in affected {
                let dest = rule_dest(&rules[rule_idx]);
                if recurrence_derived.insert(dest) {
                    recurrence_work.push(dest);
                }
            }
        }
    }

    PointerRootAnalysis {
        roots,
        recurrence_derived,
    }
}

fn roots_proven_distinct(lhs: PointerRoot, rhs: PointerRoot) -> bool {
    if lhs == rhs {
        return false;
    }
    match (lhs, rhs) {
        (PointerRoot::Alloca(_), _) | (_, PointerRoot::Alloca(_)) => true,
        (PointerRoot::Param { noalias: lhs, .. }, PointerRoot::Param { noalias: rhs, .. }) => {
            lhs || rhs
        }
        (PointerRoot::Param { noalias, .. }, PointerRoot::Global)
        | (PointerRoot::Global, PointerRoot::Param { noalias, .. }) => noalias,
        (PointerRoot::Global, PointerRoot::Global) => false,
    }
}

#[derive(Clone, Copy)]
struct AvailableLoad {
    source: Operand,
    width: usize,
    producer: (usize, usize),
}

/// Unequal values are not a no-alias proof. In particular an unrooted
/// integer-derived pointer may designate any object, including a local alloca;
/// absence from an address-influence graph is not proof that it cannot.
fn write_may_clobber(
    target: Value,
    write_root: Option<PointerRoot>,
    roots: &FxHashMap<u32, PointerRoot>,
) -> bool {
    match (roots.get(&target.0).copied(), write_root) {
        (Some(target_root), Some(write_root)) => !roots_proven_distinct(target_root, write_root),
        _ => true,
    }
}

/// A write through `pointer` kills a pending `(slot, source)` forward when it
/// may clobber EITHER object: the slot a later consumer will read, or the
/// source the load copied.  Checking only the source (or only the slot) is
/// unsound — a reassignment `v = load(p); v = setzero(); use(v)` writes the
/// slot itself, and forwarding `use(v)` to `p` would read stale data.
fn invalidate_for_value_write(
    available: &mut FxHashMap<u32, AvailableLoad>,
    pointer: Value,
    roots: &FxHashMap<u32, PointerRoot>,
) {
    let write_root = roots.get(&pointer.0).copied();
    available.retain(|slot, load| {
        // Slots are allocas, so roots[slot] is always Some; the check still
        // fails closed if that invariant ever breaks.
        if write_may_clobber(Value(*slot), write_root, roots) {
            return false;
        }
        match load.source {
            Operand::Value(source) => !write_may_clobber(source, write_root, roots),
            // A numeric address can designate stack storage too: neither a
            // fixed stack mapping nor an integer-to-pointer conversion makes
            // an alloca disjoint from that address. Without a concrete range
            // proof every write must invalidate an absolute-address source.
            Operand::Const(_) => false,
        }
    });
}

/// Apply ordering and memory-write effects after an instruction's reads have
/// consumed available loads.
fn invalidate_for_memory_effects(
    inst: &Instruction,
    available: &mut FxHashMap<u32, AvailableLoad>,
    roots: &FxHashMap<u32, PointerRoot>,
) {
    match inst {
        Instruction::Store {
            ptr,
            volatile,
            seg_override,
            ..
        } => {
            if *volatile || *seg_override != AddressSpace::Default {
                // An FS/GS base changes the effective address independently
                // of the numeric pointer's object root.
                available.clear();
            } else {
                invalidate_for_value_write(available, *ptr, roots);
            }
        }
        Instruction::Load { volatile: true, .. }
        | Instruction::AtomicLoad { .. }
        | Instruction::Fence { .. }
        | Instruction::InitTrampoline { .. }
        | Instruction::NonlocalGotoSave { .. } => available.clear(),
        Instruction::GetStaticChain { .. }
        | Instruction::SetStaticChain { .. }
        | Instruction::NonlocalGoto { .. } => {}
        Instruction::Memcpy { dest, .. } => invalidate_for_value_write(available, *dest, roots),
        Instruction::VaArg { va_list_ptr, .. }
        | Instruction::VaStart { va_list_ptr }
        | Instruction::VaEnd { va_list_ptr } => {
            invalidate_for_value_write(available, *va_list_ptr, roots)
        }
        Instruction::VaCopy { dest_ptr, .. } => {
            invalidate_for_value_write(available, *dest_ptr, roots)
        }
        Instruction::VaArgStruct {
            dest_ptr,
            va_list_ptr,
            ..
        } => {
            invalidate_for_value_write(available, *dest_ptr, roots);
            invalidate_for_value_write(available, *va_list_ptr, roots);
        }
        Instruction::AtomicRmw { .. }
        | Instruction::AtomicInc { .. }
        | Instruction::AtomicCmpxchg { .. }
        | Instruction::AtomicStore { .. } => available.clear(),
        Instruction::Intrinsic {
            dest_ptr: Some(pointer),
            ..
        } => invalidate_for_value_write(available, *pointer, roots),
        Instruction::Intrinsic {
            op, dest_ptr: None, ..
        } => {
            // Purity is the side-effect contract, not SIMD home shape.
            // Loads may be pure; every args-form vector store is a barrier.
            if !op.is_pure() {
                available.clear();
            }
        }
        Instruction::Call { .. }
        | Instruction::CallIndirect { .. }
        | Instruction::InlineAsm { .. }
        | Instruction::PgoCounterInc { .. }
        | Instruction::StackRestore { .. } => available.clear(),
        Instruction::Alloca { .. }
        | Instruction::DynAlloca { .. }
        | Instruction::Load { .. }
        | Instruction::BinOp { .. }
        | Instruction::UnaryOp { .. }
        | Instruction::Cmp { .. }
        | Instruction::GetElementPtr { .. }
        | Instruction::Cast { .. }
        | Instruction::Copy { .. }
        | Instruction::GlobalAddr { .. }
        | Instruction::Phi { .. }
        | Instruction::LabelAddr { .. }
        | Instruction::GetReturnF64Second { .. }
        | Instruction::SetReturnF64Second { .. }
        | Instruction::GetReturnF32Second { .. }
        | Instruction::SetReturnF32Second { .. }
        | Instruction::GetReturnF128Second { .. }
        | Instruction::SetReturnF128Second { .. }
        | Instruction::Select { .. }
        | Instruction::StackSave { .. }
        | Instruction::ParamRef { .. } => {}
    }
}

#[derive(Clone, Copy)]
struct ReadSites {
    first: (usize, usize),
    multiple: bool,
}

fn single_read_sites(
    func: &IrFunction,
    allocas: &FxHashMap<u32, AllocaInfo>,
) -> FxHashMap<u32, ReadSites> {
    let mut sites = FxHashMap::with_capacity_and_hasher(allocas.len(), Default::default());
    let mut record = |value: u32, site: (usize, usize)| {
        if !allocas.contains_key(&value) {
            return;
        }
        sites
            .entry(value)
            .and_modify(|summary: &mut ReadSites| summary.multiple |= summary.first != site)
            .or_insert(ReadSites {
                first: site,
                multiple: false,
            });
    };

    for (block_idx, block) in func.blocks.iter().enumerate() {
        for (instruction_idx, inst) in block.instructions.iter().enumerate() {
            let site = (block_idx, instruction_idx);
            match inst {
                // Intrinsic arguments read their values.  A normal dest_ptr is
                // a write and does not make an earlier load multi-use; only an
                // audited read-modify-write destination reads old contents.
                Instruction::Intrinsic {
                    op,
                    dest_ptr: Some(destination),
                    args,
                    ..
                } => {
                    if intrinsic_dest_reads_old_value(*op) {
                        record(destination.0, site);
                    }
                    for arg in args {
                        if let Operand::Value(value) = arg {
                            record(value.0, site);
                        }
                    }
                }
                _ => inst.for_each_used_value(|value| record(value, site)),
            }
        }
        let terminator_site = (block_idx, usize::MAX);
        block
            .terminator
            .for_each_used_value(|value| record(value, terminator_site));
    }
    sites
}

#[derive(Clone, Copy)]
struct LoadPatch {
    consumer: usize,
    argument: usize,
    source: Operand,
    producer: (usize, usize),
}

/// Forward direct vector loads into compatible first consumers.
pub(crate) fn fuse_vector_loads(module: &mut IrModule) -> usize {
    module
        .functions
        .iter_mut()
        .filter(|func| !func.is_declaration && !func.blocks.is_empty())
        .map(fuse_in_function)
        .sum()
}

fn fuse_in_function(func: &mut IrFunction) -> usize {
    let allocas = collect_allocas(func);
    if allocas.is_empty() {
        return 0;
    }
    let PointerRootAnalysis {
        roots,
        recurrence_derived,
    } = pointer_root_analysis(func);
    let read_sites = single_read_sites(func, &allocas);
    let mut plans: Vec<Vec<LoadPatch>> = vec![Vec::new(); func.blocks.len()];

    for (block_idx, block) in func.blocks.iter().enumerate() {
        let mut available: FxHashMap<u32, AvailableLoad> =
            FxHashMap::with_capacity_and_hasher(4, Default::default());
        for (instruction_idx, inst) in block.instructions.iter().enumerate() {
            let direct_load = match inst {
                Instruction::Intrinsic {
                    op,
                    dest_ptr: Some(destination),
                    args,
                    ..
                } => direct_vector_load_width(*op).map(|width| (*op, *destination, args, width)),
                _ => None,
            };

            if let Some((op, destination, args, width)) = direct_load {
                let mut effective_source = args.first().copied();
                if args.len() == 1 {
                    if let Operand::Value(value) = args[0] {
                        if let Some(load) = available.get(&value.0).copied() {
                            if pointer_vector_arg_width(op, 0) == Some(load.width)
                                && load.width == width
                                && !operand_is_value(load.source, destination)
                            {
                                plans[block_idx].push(LoadPatch {
                                    consumer: instruction_idx,
                                    argument: 0,
                                    source: load.source,
                                    producer: load.producer,
                                });
                                effective_source = Some(load.source);
                            }
                        }
                    }
                }

                // Every argument is a read, even when it was not forwardable.
                for arg in args {
                    if let Operand::Value(value) = arg {
                        available.remove(&value.0);
                    }
                }
                invalidate_for_value_write(&mut available, destination, &roots);

                if let Some(source) = effective_source {
                    if args.len() == 1
                        && !operand_is_value(source, destination)
                        // The legacy SSE path benefits from forwarding its
                        // first Loaddqu consumer even when a later consumer
                        // keeps the home live (adler32 unpack chains).  Do not
                        // extend that exception to a loop-carried source
                        // pointer: keeping the recurrence address live delayed
                        // its update and added instructions in the multi-def
                        // vector corpus. Single-reader loads remain profitable.
                        && ((op == IntrinsicOp::Loaddqu
                            && !matches!(
                                source,
                                Operand::Value(value)
                                    if recurrence_derived.contains(&value.0)
                            ))
                            || read_sites
                                .get(&destination.0)
                                .is_some_and(|summary| !summary.multiple))
                        && allocas.get(&destination.0).is_some_and(|info| {
                            info.size == width && !info.volatile && !info.semantic_volatile
                        })
                    {
                        available.insert(
                            destination.0,
                            AvailableLoad {
                                source,
                                width,
                                producer: (block_idx, instruction_idx),
                            },
                        );
                    }
                }
                continue;
            }

            match inst {
                Instruction::Intrinsic { op, args, .. } => {
                    for (argument_idx, arg) in args.iter().enumerate() {
                        let Operand::Value(value) = arg else {
                            continue;
                        };
                        let Some(load) = available.get(&value.0).copied() else {
                            continue;
                        };
                        if pointer_vector_arg_width(*op, argument_idx) == Some(load.width) {
                            plans[block_idx].push(LoadPatch {
                                consumer: instruction_idx,
                                argument: argument_idx,
                                source: load.source,
                                producer: load.producer,
                            });
                        }
                    }
                    // A register-valued whole-vector read of the home
                    // (`VecLoad* [home, 0]`, exactly what `emit_vec_load`
                    // produces) copies the bytes the direct load just wrote.
                    // Re-pointing its base at the load's source removes the
                    // stack round trip AND lets the backend fold the read into
                    // the consuming instruction's memory operand.  Before this
                    // arm, `_mm256_fmadd_ps(_mm256_loadu_ps(p), b, c)` paid a
                    // 32-byte frame, a spill and a reload (8-9 instructions)
                    // where GCC emits one `vfmadd132ps (%rdi), ...`.
                    //
                    // `available` is the audited alias/volatility barrier
                    // state: the source may only be re-read here because no
                    // write that may clobber it happened since the load.
                    // Width equality is required by `as_whole_vector_read`.
                    if let Some(Operand::Value(base)) = args.first() {
                        if let Some(load) = available.get(&base.0).copied() {
                            if as_whole_vector_read(inst, load.width, base.0) {
                                plans[block_idx].push(LoadPatch {
                                    consumer: instruction_idx,
                                    argument: 0,
                                    source: load.source,
                                    producer: load.producer,
                                });
                            }
                        }
                    }
                    // The first instruction that reads a slot consumes the
                    // availability.  All compatible occurrences in this one
                    // instruction were considered above.
                    for arg in args {
                        if let Operand::Value(value) = arg {
                            available.remove(&value.0);
                        }
                    }
                }
                _ => inst.for_each_used_value(|value| {
                    available.remove(&value);
                }),
            }
            invalidate_for_memory_effects(inst, &mut available, &roots);
        }
    }

    let patch_count = plans.iter().map(Vec::len).sum();
    if patch_count == 0 {
        return 0;
    }

    let mut forwarded_loads = FxHashSet::with_capacity_and_hasher(patch_count, Default::default());
    for (block, patches) in func.blocks.iter_mut().zip(&plans) {
        for patch in patches {
            let Some(Instruction::Intrinsic { args, .. }) =
                block.instructions.get_mut(patch.consumer)
            else {
                debug_assert!(false, "vector-load consumer changed during planning");
                continue;
            };
            let Some(argument) = args.get_mut(patch.argument) else {
                debug_assert!(false, "vector-load argument changed during planning");
                continue;
            };
            *argument = patch.source;
            forwarded_loads.insert(patch.producer);
        }
    }

    // Remove only loads which actually supplied a forwarded operand and whose
    // destination slot has no remaining reference.  Counting after patching is
    // important; direct-load dest_ptr is a write, not a read.
    let mut forwarded_slots =
        FxHashSet::with_capacity_and_hasher(forwarded_loads.len(), Default::default());
    for &(block_idx, instruction_idx) in &forwarded_loads {
        if let Instruction::Intrinsic {
            dest_ptr: Some(destination),
            ..
        } = &func.blocks[block_idx].instructions[instruction_idx]
        {
            forwarded_slots.insert(destination.0);
        }
    }

    // Also track the load's SSA result (dest), if present, so removal can only
    // fire when that register result has no reader either.  A future lowering
    // that exposes the register result must not be broken by load deletion.
    let mut load_result_slots: FxHashMap<u32, Option<u32>> = FxHashMap::default();
    for &(block_idx, instruction_idx) in &forwarded_loads {
        if let Instruction::Intrinsic {
            dest,
            dest_ptr: Some(destination),
            ..
        } = &func.blocks[block_idx].instructions[instruction_idx]
        {
            if let Some(result) = dest {
                load_result_slots.insert(destination.0, Some(result.0));
            }
        }
    }

    let load_results: FxHashSet<u32> = load_result_slots.values().flatten().copied().collect();
    let mut remaining =
        FxHashMap::with_capacity_and_hasher(forwarded_slots.len(), Default::default());
    let mut remaining_results =
        FxHashMap::with_capacity_and_hasher(load_results.len(), Default::default());
    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Intrinsic {
                    op,
                    dest_ptr: Some(destination),
                    args,
                    ..
                } => {
                    if intrinsic_dest_reads_old_value(*op)
                        && forwarded_slots.contains(&destination.0)
                    {
                        *remaining.entry(destination.0).or_insert(0usize) += 1;
                    }
                    for arg in args {
                        if let Operand::Value(value) = arg {
                            if forwarded_slots.contains(&value.0) {
                                *remaining.entry(value.0).or_insert(0usize) += 1;
                            }
                            if load_results.contains(&value.0) {
                                *remaining_results.entry(value.0).or_insert(0usize) += 1;
                            }
                        }
                    }
                }
                _ => inst.for_each_used_value(|value| {
                    if forwarded_slots.contains(&value) {
                        *remaining.entry(value).or_insert(0usize) += 1;
                    }
                    if load_results.contains(&value) {
                        *remaining_results.entry(value).or_insert(0usize) += 1;
                    }
                }),
            }
        }
        block.terminator.for_each_used_value(|value| {
            if forwarded_slots.contains(&value) {
                *remaining.entry(value).or_insert(0usize) += 1;
            }
            if load_results.contains(&value) {
                *remaining_results.entry(value).or_insert(0usize) += 1;
            }
        });
    }

    let mut removals = vec![Vec::new(); func.blocks.len()];
    for &(block_idx, instruction_idx) in &forwarded_loads {
        let Instruction::Intrinsic {
            op,
            dest,
            dest_ptr: Some(destination),
            args,
            ..
        } = &func.blocks[block_idx].instructions[instruction_idx]
        else {
            continue;
        };
        let result_dead = match (dest, load_result_slots.get(&destination.0)) {
            (Some(reg), Some(Some(_))) => remaining_results.get(&reg.0).copied().unwrap_or(0) == 0,
            _ => true,
        };
        let removable = direct_vector_load_width(*op).is_some()
            && args.len() == 1
            && allocas
                .get(&destination.0)
                .is_some_and(|info| !info.volatile && !info.semantic_volatile)
            && remaining.get(&destination.0).copied().unwrap_or(0) == 0
            && result_dead;
        if removable {
            removals[block_idx].push(instruction_idx);
        }
    }
    let mut deleted_any = false;
    for (block, removed) in func.blocks.iter_mut().zip(&mut removals) {
        deleted_any |= !removed.is_empty();
        remove_instructions(block, removed);
    }
    if deleted_any {
        // A forwarded load's home is usually read nowhere else once its single
        // reader was re-pointed at the source.  Dropping the dead alloca is
        // what removes the frame: `_mm256_fmadd_ps(_mm256_loadu_ps(p), b, c)`
        // needed `subq $72` only because the load's 32-byte scratch home
        // survived the (already deleted) store.
        remove_unused_allocas(func);
    }

    patch_count
}

fn remove_alias_owners(value: u32, owners: &FxHashMap<u32, Vec<u32>>, safe: &mut FxHashSet<u32>) {
    if let Some(roots) = owners.get(&value) {
        for root in roots {
            safe.remove(root);
        }
    }
}

fn remove_operand_owners(
    operand: &Operand,
    owners: &FxHashMap<u32, Vec<u32>>,
    safe: &mut FxHashSet<u32>,
) {
    if let Operand::Value(value) = operand {
        remove_alias_owners(value.0, owners, safe);
    }
}

/// Relax unobservable >16-byte stack alignment to the minimum required by uses.
pub(crate) fn downgrade_nonescaping_vector_align(module: &mut IrModule) -> usize {
    module
        .functions
        .iter_mut()
        .filter(|func| !func.is_declaration && !func.blocks.is_empty())
        .map(downgrade_in_function)
        .sum()
}

fn downgrade_in_function(func: &mut IrFunction) -> usize {
    let mut sizes = FxHashMap::with_capacity_and_hasher(8, Default::default());
    let mut required_align = FxHashMap::with_capacity_and_hasher(8, Default::default());
    let mut safe = FxHashSet::with_capacity_and_hasher(8, Default::default());
    for block in &func.blocks {
        for inst in &block.instructions {
            if let Instruction::Alloca {
                dest,
                size,
                align,
                volatile,
                semantic_volatile,
                ..
            } = inst
            {
                // Keep 64-byte homes cache-line aligned: a full-width store/reload
                // crossing a line can lose store forwarding despite fewer LEAs.
                if matches!(*size, 16 | 32) && *align > 16 && !*volatile && !*semantic_volatile {
                    sizes.insert(dest.0, *size);
                    required_align.insert(dest.0, 0usize);
                    safe.insert(dest.0);
                }
            }
        }
    }
    if safe.is_empty() {
        return 0;
    }

    // Map each exact derived pointer back to every candidate alloca it may
    // select.  A select/phi can therefore carry several owners without making
    // the unsafe single-root assumption used by many lightweight analyses.
    let (exact_graph, _) = build_alias_graphs(func);
    let candidates: Vec<u32> = safe.iter().copied().collect();
    let mut owners: FxHashMap<u32, Vec<u32>> =
        FxHashMap::with_capacity_and_hasher(candidates.len() * 2, Default::default());
    for root in candidates {
        for alias in alias_closure(root, &exact_graph) {
            owners.entry(alias).or_default().push(root);
        }
    }

    for block in &func.blocks {
        for inst in &block.instructions {
            match inst {
                Instruction::Alloca { .. }
                | Instruction::GlobalAddr { .. }
                | Instruction::LabelAddr { .. }
                | Instruction::StackSave { .. }
                | Instruction::Fence { .. }
                | Instruction::GetReturnF64Second { .. }
                | Instruction::GetReturnF32Second { .. }
                | Instruction::GetReturnF128Second { .. }
                | Instruction::ParamRef { .. }
                | Instruction::PgoCounterInc { .. } => {}

                // Dereferencing does not expose the address, but relaxing a
                // 32-byte object to the ordinary stack alignment must still
                // preserve the natural requirement of wide scalar accesses on
                // non-x86 targets.
                Instruction::Load { ptr, ty, .. } => {
                    if let Some(roots) = owners.get(&ptr.0) {
                        for root in roots {
                            if safe.contains(root) && ty.align() > 8 {
                                let current = required_align.entry(*root).or_insert(0);
                                *current = (*current).max(ty.align());
                            }
                        }
                    }
                }
                Instruction::Store { val, ptr, ty, .. } => {
                    // ptr is a dereference; storing the pointer itself as data
                    // is an escape/address observation.
                    remove_operand_owners(val, &owners, &mut safe);
                    if let Some(roots) = owners.get(&ptr.0) {
                        for root in roots {
                            if safe.contains(root) && ty.align() > 8 {
                                let current = required_align.entry(*root).or_insert(0);
                                *current = (*current).max(ty.align());
                            }
                        }
                    }
                }
                Instruction::Memcpy { .. } => {}

                // Exact pointer-preserving derivations are checked at their
                // eventual use rather than rejected at the derivation itself.
                Instruction::GetElementPtr { offset, .. } => {
                    remove_operand_owners(offset, &owners, &mut safe);
                }
                Instruction::Copy { .. } => {}
                Instruction::Cast {
                    src,
                    from_ty: IrType::Ptr,
                    to_ty: IrType::Ptr,
                    ..
                } => {
                    let _ = src;
                }
                Instruction::Phi {
                    ty: IrType::Ptr, ..
                } => {}
                Instruction::Select {
                    cond,
                    ty: IrType::Ptr,
                    ..
                } => remove_operand_owners(cond, &owners, &mut safe),

                Instruction::Intrinsic {
                    dest,
                    op,
                    dest_ptr,
                    args,
                } => {
                    if let Some(pointer) = dest_ptr {
                        if let Some(roots) = owners.get(&pointer.0) {
                            for root in roots {
                                if !safe.contains(root) {
                                    continue;
                                }
                                if let Some(required) = intrinsic_dest_required_alignment(
                                    *op,
                                    dest.is_some(),
                                    sizes[root],
                                ) {
                                    let current = required_align.entry(*root).or_insert(0);
                                    *current = (*current).max(required);
                                } else {
                                    safe.remove(root);
                                }
                            }
                        }
                    }
                    for (index, arg) in args.iter().enumerate() {
                        let Operand::Value(value) = arg else {
                            continue;
                        };
                        if let Some(roots) = owners.get(&value.0) {
                            if let Some(required) = intrinsic_arg_required_alignment(*op, index) {
                                for root in roots {
                                    if safe.contains(root) {
                                        let current = required_align.entry(*root).or_insert(0);
                                        *current = (*current).max(required);
                                    }
                                }
                            } else {
                                for root in roots {
                                    safe.remove(root);
                                }
                            }
                        }
                    }
                }

                // Everything not explicitly proven alignment-insensitive fails
                // closed, including atomics, calls, asm and pointer arithmetic.
                _ => {
                    inst.for_each_used_value(|value| remove_alias_owners(value, &owners, &mut safe))
                }
            }
        }
        block
            .terminator
            .for_each_used_value(|value| remove_alias_owners(value, &owners, &mut safe));
    }

    if safe.is_empty() {
        return 0;
    }
    let mut changed = 0usize;
    for block in &mut func.blocks {
        for inst in &mut block.instructions {
            if let Instruction::Alloca { dest, align, .. } = inst {
                if safe.contains(&dest.0) {
                    let target = required_align.get(&dest.0).copied().unwrap_or(0);
                    if *align != target {
                        *align = target;
                        changed += 1;
                    }
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::source::Span;
    use crate::common::types::AddressSpace;
    use crate::ir::reexports::{AtomicOrdering, BlockId, IrBinOp, IrConst, IrParam, Terminator};

    fn block(label: u32, instructions: Vec<Instruction>) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            source_spans: vec![Span::dummy(); instructions.len()],
            source_inline_ids: Vec::new(),
            instructions,
            terminator: Terminator::Return(None),
        }
    }

    fn function(name: &str, blocks: Vec<BasicBlock>) -> IrFunction {
        let mut function = IrFunction::new(name.into(), IrType::I32, Vec::new(), false);
        function.blocks = blocks;
        function
    }

    fn alloca(dest: u32, size: usize, align: usize) -> Instruction {
        Instruction::Alloca {
            dest: Value(dest),
            ty: IrType::Ptr,
            size,
            align,
            volatile: false,
            semantic_volatile: false,
        }
    }

    fn intrinsic(
        dest: Option<u32>,
        op: IntrinsicOp,
        dest_ptr: Option<u32>,
        args: Vec<Operand>,
    ) -> Instruction {
        Instruction::Intrinsic {
            dest: dest.map(Value),
            op,
            dest_ptr: dest_ptr.map(Value),
            args,
        }
    }

    /// `hoist_block_allocas` must not push an alloca above the block's phis:
    /// phis are required to stay a contiguous prefix.
    #[test]
    fn alloca_hoist_stops_below_the_phi_prefix() {
        let mut b = block(
            0,
            vec![
                Instruction::Phi {
                    dest: Value(1),
                    ty: IrType::I32,
                    incoming: vec![
                        (Operand::Const(IrConst::I32(0)), BlockId(7)),
                        (Operand::Const(IrConst::I32(1)), BlockId(8)),
                    ],
                },
                Instruction::Store {
                    val: Operand::Value(Value(1)),
                    ptr: Value(9),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                alloca(5, 16, 16),
            ],
        );
        hoist_block_allocas(&mut b);
        assert!(
            matches!(b.instructions[0], Instruction::Phi { .. }),
            "the phi must stay first, got {:?}",
            b.instructions[0]
        );
        assert!(
            matches!(b.instructions[1], Instruction::Alloca { .. }),
            "the alloca must sit right below the phi prefix, got {:?}",
            b.instructions[1]
        );
        assert!(matches!(b.instructions[2], Instruction::Store { .. }));
        assert_eq!(b.source_spans.len(), b.instructions.len());
    }

    #[test]
    fn alloca_hoist_keeps_relative_order_and_spans() {
        let mut b = block(
            0,
            vec![
                Instruction::Store {
                    val: Operand::Value(Value(9)),
                    ptr: Value(8),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                alloca(1, 16, 16),
                alloca(2, 32, 32),
            ],
        );
        b.source_spans = vec![Span::dummy(); 3];
        hoist_block_allocas(&mut b);
        assert!(matches!(
            b.instructions[0],
            Instruction::Alloca { dest, .. } if dest == Value(1)
        ));
        assert!(matches!(
            b.instructions[1],
            Instruction::Alloca { dest, .. } if dest == Value(2)
        ));
        assert!(matches!(b.instructions[2], Instruction::Store { .. }));
        assert_eq!(b.source_spans.len(), 3);
    }

    #[test]
    fn conversions_use_exact_input_and_output_widths() {
        use IntrinsicOp::*;
        let contracts = [
            (CvtPs2Ep32_128, 16, 16),
            (CvttPs2Ep32_128, 16, 16),
            (CvtEp32ToPs128, 16, 16),
            (CvtPs2Pd128, 16, 16),
            (CvtEp32ToPd128, 16, 16),
            (CvtPd2Ps128, 16, 16),
            (CvtPd2Ep32_128, 16, 16),
            (CvttPd2Ep32_128, 16, 16),
            (CvtPs2Ep32_256, 32, 32),
            (CvttPs2Ep32_256, 32, 32),
            (CvtEp32ToPs256, 32, 32),
            (CvtPs2Pd256, 16, 32),
            (CvtPh2Ps128, 16, 16),
            (CvtPs2Ph128, 16, 16),
            (CvtPh2Ps256, 16, 32),
            (CvtPs2Ph256, 32, 16),
            (CvtEp32ToPd256, 16, 32),
            (CvtPd2Ps256, 32, 16),
            (CvtPd2Ep32_256, 32, 16),
            (CvttPd2Ep32_256, 32, 16),
            (CvtPs2Ep32_512, 64, 64),
            (CvttPs2Ep32_512, 64, 64),
            (CvtEp32_2Ps512, 64, 64),
            (CvtPs2Pd512, 32, 64),
            (CvtEp32_2Pd512, 32, 64),
            (CvtPd2Ps512, 64, 32),
            (CvtPd2Ep32_512, 64, 32),
            (CvttPd2Ep32_512, 64, 32),
            (Zext128to512, 16, 64),
            (Cast128to512, 16, 64),
            (Cast256to512, 32, 64),
            (Cast512to256, 64, 32),
            (VpermilPd256, 32, 32),
        ];
        for (op, input, output) in contracts {
            assert_eq!(pointer_vector_arg_width(op, 0), Some(input), "{op:?}");
            assert_eq!(pointer_vector_arg_width(op, 1), None, "{op:?}");
            assert_eq!(temp_result_width(op), Some(output), "{op:?}");
            for wrong_size in [false, true] {
                let mut f = function(
                    "conversion_result",
                    vec![block(
                        0,
                        vec![
                            alloca(0, output, 64),
                            alloca(1, output, 64),
                            intrinsic(Some(2), op, Some(0), vec![Operand::Value(Value(10))]),
                            Instruction::Memcpy {
                                dest: Value(1),
                                src: Value(0),
                                size: output - usize::from(wrong_size),
                            },
                        ],
                    )],
                );
                assert_eq!(
                    promote_in_function(&mut f),
                    usize::from(!wrong_size),
                    "{op:?}"
                );
            }
        }
        assert_eq!(temp_result_width(Storeu512), None);
        assert_eq!(pointer_vector_arg_width(MaskLoaduEpi8_512, 0), None);
        assert_eq!(pointer_vector_arg_width(MaskLoaduEpi8_512, 1), None);
    }

    #[test]
    fn wide_conversion_forwarding_rejects_clobbers_and_wrong_widths() {
        for (op, output) in [
            (IntrinsicOp::CvtPd2Ps512, 32),
            (IntrinsicOp::CvttPd2Ep32_512, 32),
            (IntrinsicOp::CvtEp32_2Ps512, 64),
        ] {
            for clobber in [false, true] {
                for input in [32, 64] {
                    let load = if input == 64 {
                        IntrinsicOp::Loadu512
                    } else {
                        IntrinsicOp::Loadu256
                    };
                    let mut instructions = vec![
                        alloca(0, input, input),
                        alloca(1, output, output),
                        intrinsic(Some(2), load, Some(0), vec![Operand::Value(Value(10))]),
                    ];
                    if clobber {
                        instructions.push(Instruction::Store {
                            ptr: Value(10),
                            val: Operand::Const(IrConst::I32(7)),
                            ty: IrType::I32,
                            volatile: false,
                            seg_override: Default::default(),
                        });
                    }
                    instructions.push(intrinsic(
                        Some(3),
                        op,
                        Some(1),
                        vec![Operand::Value(Value(0))],
                    ));
                    let mut f = function("wide_forward", vec![block(0, instructions)]);
                    assert_eq!(
                        fuse_in_function(&mut f),
                        usize::from(input == 64 && !clobber),
                        "{op:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wide_vector_homes_preserve_cache_line_alignment() {
        for observable in [false, true] {
            let mut instructions = vec![
                alloca(0, 64, 64),
                intrinsic(
                    Some(1),
                    IntrinsicOp::CvtEp32_2Pd512,
                    Some(0),
                    vec![Operand::Value(Value(10))],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::Storeu512,
                    Some(20),
                    vec![Operand::Value(Value(0))],
                ),
            ];
            if observable {
                instructions.push(Instruction::Cast {
                    dest: Value(3),
                    src: Operand::Value(Value(0)),
                    from_ty: IrType::Ptr,
                    to_ty: IrType::I64,
                });
            }
            let mut f = function("wide_alignment", vec![block(0, instructions)]);
            assert_eq!(downgrade_in_function(&mut f), 0);
        }
    }

    #[test]
    fn load_classifier_rejects_partial_and_offset_loads() {
        assert_eq!(direct_vector_load_width(IntrinsicOp::Loaddqu), Some(16));
        assert_eq!(direct_vector_load_width(IntrinsicOp::Loadu256), Some(32));
        assert_eq!(direct_vector_load_width(IntrinsicOp::Load256), Some(32));
        assert_eq!(direct_vector_load_width(IntrinsicOp::Loadldi128), None);
        assert_eq!(direct_vector_load_width(IntrinsicOp::LoadF64x4), None);
        assert_eq!(
            direct_vector_load_width(IntrinsicOp::MaskLoaduEpi8_256),
            None
        );
    }

    #[test]
    fn intrinsic_signature_distinguishes_vector_and_scalar_arguments() {
        for op in [
            IntrinsicOp::Phaddsw256,
            IntrinsicOp::Phsubw256,
            IntrinsicOp::Phsubd256,
            IntrinsicOp::Phsubsw256,
        ] {
            for index in 0..3 {
                let expected = (index < 2).then_some(32);
                assert_eq!(
                    pointer_vector_arg_width(op, index),
                    expected,
                    "{op:?} pointer arg {index}"
                );
                assert_eq!(
                    register_operand_arg_width(op, index),
                    expected,
                    "{op:?} register arg {index}"
                );
            }
            assert!(register_result_form_is_self_contained(op), "{op:?}");
        }
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Pcmpeqb256, 0),
            Some(32)
        );
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Pcmpeqb256, 1),
            Some(32)
        );
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Pinsrd128, 0),
            Some(16)
        );
        assert_eq!(pointer_vector_arg_width(IntrinsicOp::Pinsrd128, 1), None);
        assert_eq!(pointer_vector_arg_width(IntrinsicOp::SetEpi32_256, 0), None);
        assert_eq!(pointer_vector_arg_width(IntrinsicOp::FmaF64x4, 0), None);
        assert_eq!(pointer_vector_arg_width(IntrinsicOp::FmaF64x4, 1), Some(32));
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Insert128to256, 0),
            Some(32)
        );
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Insert128to256, 1),
            Some(16)
        );
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Insert128to256, 2),
            None
        );
    }

    #[test]
    fn widening_extension_reads_a_128_bit_source() {
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Pmovzxbw256, 0),
            Some(16)
        );
        assert_eq!(
            pointer_vector_arg_width(IntrinsicOp::Pmovsxwd256, 0),
            Some(16)
        );
        assert_eq!(pointer_vector_arg_width(IntrinsicOp::Pmovzxbw256, 1), None);
    }

    #[test]
    fn compaction_preserves_source_span_lockstep() {
        let mut block = block(
            0,
            vec![
                alloca(0, 32, 32),
                Instruction::Copy {
                    dest: Value(1),
                    src: Operand::Const(IrConst::I32(7)),
                },
                Instruction::Copy {
                    dest: Value(2),
                    src: Operand::Const(IrConst::I32(9)),
                },
            ],
        );
        let mut removed = vec![2, 0, 0];
        remove_instructions(&mut block, &mut removed);
        assert_eq!(block.instructions.len(), 1);
        assert_eq!(block.source_spans.len(), 1);
        assert!(matches!(
            block.instructions[0],
            Instruction::Copy { dest: Value(1), .. }
        ));
    }

    #[test]
    fn promotion_removes_entry_alloca_and_keeps_spans_synchronized() {
        let entry = block(0, vec![alloca(0, 32, 32), alloca(1, 32, 32)]);
        let body = block(
            1,
            vec![
                intrinsic(
                    Some(2),
                    IntrinsicOp::Pcmpeqb256,
                    Some(0),
                    vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                ),
                Instruction::Memcpy {
                    dest: Value(1),
                    src: Value(0),
                    size: 32,
                },
            ],
        );
        let mut function = function("promote", vec![entry, body]);
        assert_eq!(promote_in_function(&mut function), 1);
        assert_eq!(function.blocks[0].instructions.len(), 1);
        assert_eq!(function.blocks[0].source_spans.len(), 1);
        assert_eq!(function.blocks[1].instructions.len(), 1);
        assert_eq!(function.blocks[1].source_spans.len(), 1);
        assert!(matches!(
            function.blocks[1].instructions[0],
            Instruction::Intrinsic {
                dest_ptr: Some(Value(1)),
                ..
            }
        ));
    }

    #[test]
    fn promotion_cannot_cross_a_potentially_aliasing_memory_access() {
        let mut rewrites = Vec::new();
        for write in [false, true] {
            let access = if write {
                Instruction::Store {
                    val: Operand::Const(IrConst::I32(1)),
                    ptr: Value(5),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                }
            } else {
                Instruction::Load {
                    dest: Value(6),
                    ptr: Value(5),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                }
            };
            let mut function = function(
                "unknown_destination_observation",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(1, 32, 32),
                        Instruction::Copy {
                            dest: Value(5),
                            src: Operand::Const(IrConst::I64(4096)),
                        },
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(0),
                            vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                        ),
                        access,
                        Instruction::Memcpy {
                            dest: Value(1),
                            src: Value(0),
                            size: 32,
                        },
                    ],
                )],
            );
            rewrites.push(promote_in_function(&mut function));
        }
        assert_eq!(
            rewrites,
            [0, 0],
            "unknown reads and writes can address the destination"
        );
    }

    #[test]
    fn promotion_allows_only_bounded_direct_distinct_scalar_accesses() {
        for (size, space, volatile, expected) in [
            (4, AddressSpace::Default, false, 1),
            (3, AddressSpace::Default, false, 0),
            (4, AddressSpace::SegFs, false, 0),
            (4, AddressSpace::SegGs, false, 0),
            (4, AddressSpace::Default, true, 0),
        ] {
            let mut function = function(
                "bounded_other_alloca",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(1, 32, 32),
                        alloca(5, size, 4),
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(0),
                            vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                        ),
                        Instruction::Store {
                            val: Operand::Const(IrConst::I32(1)),
                            ptr: Value(5),
                            ty: IrType::I32,
                            seg_override: space,
                            volatile,
                        },
                        Instruction::Memcpy {
                            dest: Value(1),
                            src: Value(0),
                            size: 32,
                        },
                    ],
                )],
            );
            assert_eq!(
                promote_in_function(&mut function),
                expected,
                "{size} {space:?} {volatile}"
            );
        }
    }

    #[test]
    fn promotion_rejects_i686_long_double_access_exceeding_alloca() {
        use crate::common::types::{
            set_target_long_double_is_f128, set_target_ptr_size, target_long_double_is_f128,
            target_ptr_size,
        };
        struct TargetGuard(usize, bool);
        impl Drop for TargetGuard {
            fn drop(&mut self) {
                set_target_ptr_size(self.0);
                set_target_long_double_is_f128(self.1);
            }
        }
        let _guard = TargetGuard(target_ptr_size(), target_long_double_is_f128());
        set_target_ptr_size(4);
        set_target_long_double_is_f128(false);
        assert_eq!(IrType::F128.size(), 12);
        assert_eq!(IrType::F128.access_extent(), Some((10, 16)));
        for (size, expected) in [(12, 0), (16, 1)] {
            let mut f = function(
                "i686_long_double_extent",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(1, 32, 32),
                        alloca(5, size, 4),
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(0),
                            vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                        ),
                        Instruction::Store {
                            ptr: Value(5),
                            val: Operand::Const(IrConst::LongDouble(0.0, [0; 16])),
                            ty: IrType::F128,
                            seg_override: AddressSpace::Default,
                            volatile: false,
                        },
                        Instruction::Memcpy {
                            dest: Value(1),
                            src: Value(0),
                            size: 32,
                        },
                    ],
                )],
            );
            assert_eq!(promote_in_function(&mut f), expected, "alloca size {size}");
        }
    }

    #[test]
    fn promotion_does_not_cross_access_to_semantically_volatile_alloca() {
        for (semantic, expected) in [(true, 0), (false, 1)] {
            let mut other = alloca(5, 4, 4);
            if let Instruction::Alloca {
                volatile,
                semantic_volatile,
                ..
            } = &mut other
            {
                *volatile = true;
                *semantic_volatile = semantic;
            }
            let mut function = function(
                "volatile_other_alloca",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(1, 32, 32),
                        other,
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(0),
                            vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                        ),
                        Instruction::Load {
                            dest: Value(6),
                            ptr: Value(5),
                            ty: IrType::I32,
                            seg_override: AddressSpace::Default,
                            volatile: false,
                        },
                        Instruction::Memcpy {
                            dest: Value(1),
                            src: Value(0),
                            size: 32,
                        },
                    ],
                )],
            );
            assert_eq!(
                promote_in_function(&mut function),
                expected,
                "semantic={semantic}"
            );
        }
    }

    #[test]
    fn read_modify_write_result_is_not_promoted() {
        let mut function = function(
            "rmw_result",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 32, 32),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::FmaF64x4,
                        Some(0),
                        vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                    ),
                    Instruction::Memcpy {
                        dest: Value(1),
                        src: Value(0),
                        size: 32,
                    },
                ],
            )],
        );
        assert_eq!(promote_in_function(&mut function), 0);
    }

    #[test]
    fn derived_destination_access_blocks_promotion() {
        let mut function = function(
            "alias_window",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 32, 32),
                    Instruction::Copy {
                        dest: Value(5),
                        src: Operand::Value(Value(1)),
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(0),
                        vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                    ),
                    Instruction::Load {
                        dest: Value(6),
                        ptr: Value(5),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    Instruction::Memcpy {
                        dest: Value(1),
                        src: Value(0),
                        size: 32,
                    },
                ],
            )],
        );
        assert_eq!(promote_in_function(&mut function), 0);
    }

    #[test]
    fn stored_destination_address_blocks_promotion_even_outside_window() {
        let mut function = function(
            "escaped_destination",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 32, 32),
                    Instruction::Store {
                        val: Operand::Value(Value(1)),
                        ptr: Value(9),
                        ty: IrType::Ptr,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(0),
                        vec![Operand::Value(Value(3)), Operand::Value(Value(4))],
                    ),
                    Instruction::Memcpy {
                        dest: Value(1),
                        src: Value(0),
                        size: 32,
                    },
                ],
            )],
        );
        assert_eq!(promote_in_function(&mut function), 0);
    }

    /// The 256-bit operations whose operands had no row: each reads every
    /// vector operand whole through an unaligned load, so a home it reads may
    /// lose its alignment and a load in front of it may be forwarded -- and
    /// no position past its vector operands is a vector.
    #[test]
    fn wide_consumers_without_a_row_have_one_per_vector_operand() {
        use IntrinsicOp::*;
        for op in [MovemaskPs256, MovemaskPd256] {
            assert_eq!(op.vector_result_width(), None, "{op:?} is scalar");
            assert_eq!(pointer_vector_arg_width(op, 0), Some(32), "{op:?}");
            assert_eq!(pointer_vector_arg_width(op, 1), None, "{op:?}");
            assert_eq!(intrinsic_arg_required_alignment(op, 0), Some(0), "{op:?}");
        }
        assert_eq!(TestzPs256.vector_result_width(), None);
        for index in 0..4 {
            assert_eq!(
                pointer_vector_arg_width(TestzPs256, index),
                (index < 2).then_some(32),
                "TestzPs256 arg {index}"
            );
        }
        for op in [
            BlendvPs256,
            BlendvPd256,
            FmaPs132v256,
            FmaPs213v256,
            FmaPs231v256,
            FmaPd132v256,
            FmaPd213v256,
            FmaPd231v256,
            FmsubPs132v256,
            FmsubPd132v256,
            FnmaddPs132v256,
            FnmaddPd132v256,
            FnmsubPs132v256,
            FnmsubPd132v256,
            FmaddsubPs132v256,
            FmaddsubPd132v256,
            FmsubaddPs132v256,
            FmsubaddPd132v256,
            Dpbusd256,
            Dpbusds256,
            Dpwusd256,
            Dpwusds256,
            Dpbssd256,
            Dpbssds256,
            Dpbsud256,
            Dpbsuds256,
            Dpbuud256,
            Dpbuuds256,
            Dpwuud256,
            Dpwuuds256,
            Dpwssd256,
            Dpwssds256,
        ] {
            assert_eq!(op.vector_result_width(), Some(32), "{op:?}");
            assert_eq!(
                intrinsic_dest_required_alignment(op, true, 32),
                Some(0),
                "{op:?}"
            );
            for index in 0..5 {
                assert_eq!(
                    pointer_vector_arg_width(op, index),
                    (index < 3).then_some(32),
                    "{op:?} arg {index}"
                );
            }
            assert!(!op.writes_memory_via_args(), "{op:?}");
        }
    }

    /// `_mm256_movemask_ps(_mm256_cmp_ps(a, b, 1))`: the compare's result
    /// lives in a home the mask reads. With the mask's row the home is no
    /// longer aligned to 32, so it is a direct slot the store forwarder sees.
    #[test]
    fn a_home_read_by_a_float_sign_mask_loses_its_alignment() {
        for mask in [IntrinsicOp::MovemaskPs256, IntrinsicOp::MovemaskPd256] {
            let mut f = function(
                "signs",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        intrinsic(
                            Some(1),
                            IntrinsicOp::CmpPs256,
                            Some(0),
                            vec![
                                Operand::Value(Value(10)),
                                Operand::Value(Value(11)),
                                Operand::Const(IrConst::I32(1)),
                            ],
                        ),
                        intrinsic(Some(2), mask, None, vec![Operand::Value(Value(0))]),
                    ],
                )],
            );
            assert_eq!(downgrade_in_function(&mut f), 1, "{mask:?}");
        }
    }

    #[test]
    fn legacy_store_folds_source_read_before_its_destination_write() {
        for op in [IntrinsicOp::StoreuPs256, IntrinsicOp::StoreuPd256] {
            assert_eq!(pointer_vector_arg_width(op, 0), Some(32));
            assert_eq!(pointer_vector_arg_width(op, 1), None);
            // Even an overlapping destination is written AFTER this source
            // read. Do not lose safe forwarding by treating the entire op as
            // args-writing; do not treat it as pure either.
            for destination in [10, 20] {
                let mut f = function(
                    "legacy_source_fold",
                    vec![block(
                        0,
                        vec![
                            alloca(0, 32, 32),
                            alloca(10, 32, 32),
                            alloca(20, 32, 32),
                            intrinsic(
                                Some(1),
                                IntrinsicOp::Loadu256,
                                Some(0),
                                vec![Operand::Value(Value(10))],
                            ),
                            intrinsic(None, op, Some(destination), vec![Operand::Value(Value(0))]),
                        ],
                    )],
                );
                f.return_type = IrType::Void;
                f.next_value_id = 21;
                assert_eq!(fuse_in_function(&mut f), 1, "{op:?}, dst={destination}");
                let Instruction::Intrinsic {
                    dest,
                    dest_ptr,
                    args,
                    ..
                } = f.blocks[0].instructions.last().unwrap()
                else {
                    panic!("expected legacy store");
                };
                assert_eq!(*dest, None);
                assert_eq!(*dest_ptr, Some(Value(destination)));
                assert!(matches!(args[0], Operand::Value(Value(10))));
            }
        }
    }

    #[test]
    fn legacy_store_destination_write_blocks_later_source_forwarding() {
        for op in [IntrinsicOp::StoreuPs256, IntrinsicOp::StoreuPd256] {
            let mut f = function(
                "legacy_source_clobber",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(10, 32, 32),
                        alloca(20, 32, 32),
                        alloca(30, 32, 32),
                        intrinsic(
                            Some(1),
                            IntrinsicOp::Loadu256,
                            Some(0),
                            vec![Operand::Value(Value(10))],
                        ),
                        intrinsic(None, op, Some(10), vec![Operand::Value(Value(30))]),
                        intrinsic(None, op, Some(20), vec![Operand::Value(Value(0))]),
                    ],
                )],
            );
            f.return_type = IrType::Void;
            f.next_value_id = 31;
            assert_eq!(fuse_in_function(&mut f), 0, "{op:?}");
            let Instruction::Intrinsic { dest_ptr, args, .. } =
                f.blocks[0].instructions.last().unwrap()
            else {
                panic!("expected legacy store");
            };
            assert_eq!(*dest_ptr, Some(Value(20)));
            assert!(matches!(args[0], Operand::Value(Value(0))));
        }
    }

    #[test]
    fn load_forwarding_rejects_aliasing_source_write() {
        let mut function = function(
            "clobber",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(10),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
        assert_eq!(function.blocks[0].instructions.len(), 4);
    }

    /// The `emit_vec_load` shape `VecLoad* [home, 0]` is the *register* reader
    /// of a vector home: forwarding the direct load's source into it removes
    /// the stack round trip and lets the consumer take a memory operand.
    #[test]
    fn register_read_of_a_direct_load_home_is_forwarded() {
        let mut function = function(
            "register_read",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    // _mm256_loadu_ps(p)
                    intrinsic(
                        Some(1),
                        IntrinsicOp::LoaduPs256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    // %2 = VecLoadF32x8 [%0, 0]
                    intrinsic(
                        Some(2),
                        IntrinsicOp::VecLoadF32x8,
                        None,
                        vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 1);
        // The read now addresses the load's source, and both the staged load
        // and its scratch home are gone: no `vmovdqu`+`vmovdqu`+`vmovups`
        // relay, and no frame for the 32-byte slot.
        assert_eq!(function.blocks[0].instructions.len(), 1);
        let Instruction::Intrinsic { op, args, .. } = &function.blocks[0].instructions[0] else {
            panic!("expected the surviving register read");
        };
        assert_eq!(*op, IntrinsicOp::VecLoadF32x8);
        assert_eq!(args[0], Operand::Value(Value(10)));
        assert_eq!(args[1], Operand::Const(IrConst::I64(0)));
    }

    /// Only an exact whole-register read at offset 0 copies the same bytes the
    /// direct load wrote.  A narrower read, or one at a non-zero offset, reads
    /// a subrange and must keep the home.
    #[test]
    fn register_read_forwarding_requires_matching_width_and_zero_offset() {
        for (op, offset) in [
            (IntrinsicOp::VecLoadF32x4, 0i64),
            (IntrinsicOp::VecLoadF32x8, 16),
            (IntrinsicOp::VecLoadF32x8, 4),
        ] {
            let mut function = function(
                "register_read_shape",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        intrinsic(
                            Some(1),
                            IntrinsicOp::LoaduPs256,
                            Some(0),
                            vec![Operand::Value(Value(10))],
                        ),
                        intrinsic(
                            Some(2),
                            op,
                            None,
                            vec![
                                Operand::Value(Value(0)),
                                Operand::Const(IrConst::I64(offset)),
                            ],
                        ),
                    ],
                )],
            );
            assert_eq!(
                fuse_in_function(&mut function),
                0,
                "{op:?} at offset {offset} is not a whole-register copy"
            );
        }
    }

    /// The register-read forward is an *address* rewrite, so it carries the
    /// same alias obligation as every other forward: a write that may clobber
    /// the source between the load and the read must stop it.
    #[test]
    fn register_read_forwarding_respects_aliasing_writes() {
        let mut function = function(
            "register_read_clobber",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::LoaduPs256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(10),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::VecLoadF32x8,
                        None,
                        vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
        assert_eq!(function.blocks[0].instructions.len(), 4);
    }

    /// A second reader of the home keeps the staged load observable, so the
    /// pass must not rewrite anything (the forward is single-reader only).
    #[test]
    fn register_read_forwarding_requires_a_single_reader() {
        let mut function = function(
            "register_read_two_readers",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::LoaduPs256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::VecLoadF32x8,
                        None,
                        vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
                    ),
                    // A second, pointer-form reader of the same home.
                    intrinsic(
                        Some(3),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
    }

    #[test]
    fn fixed_address_source_is_invalidated_by_unknown_write() {
        let mut function = function(
            "constant_source_clobber",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Const(IrConst::I64(0x1000))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(10),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
    }

    #[test]
    fn segment_relative_writes_may_alias_either_vector_object() {
        let mut rewrites = Vec::new();
        for space in [AddressSpace::SegFs, AddressSpace::SegGs] {
            let mut function = function(
                "segment_clobber",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(10, 32, 32),
                        alloca(11, 4, 4),
                        intrinsic(
                            Some(1),
                            IntrinsicOp::Loadu256,
                            Some(0),
                            vec![Operand::Value(Value(10))],
                        ),
                        Instruction::Store {
                            val: Operand::Const(IrConst::I32(1)),
                            ptr: Value(11),
                            ty: IrType::I32,
                            seg_override: space,
                            volatile: false,
                        },
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(20),
                            vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                        ),
                    ],
                )],
            );
            rewrites.push(fuse_in_function(&mut function));
        }
        assert_eq!(
            rewrites,
            [0, 0],
            "segment bases can change the effective address"
        );
    }

    #[test]
    fn load_forwarding_keeps_candidates_across_proven_distinct_writes() {
        let mut function = function(
            "distinct",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(10, 32, 16),
                    alloca(11, 4, 4),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(11),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 1);
        // The forwarded load is retired together with its now-unread home, so
        // the block keeps the two live allocas, the (proven distinct) store
        // and the consumer.
        assert_eq!(function.blocks[0].instructions.len(), 4);
        let Instruction::Intrinsic { args, .. } = &function.blocks[0].instructions[3] else {
            panic!("expected consumer");
        };
        assert!(matches!(args[0], Operand::Value(Value(10))));
    }

    #[test]
    fn constant_address_source_rejects_plain_parameter_write() {
        // A load whose source is an absolute (constant) address must NOT
        // survive a write through a plain parameter: the caller may pass
        // exactly that address, so the write can hit the source and a
        // promoted consumer would re-read post-store memory.
        let param = IrParam {
            ty: IrType::Ptr,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        };
        let mut function =
            IrFunction::new("const_src_param".into(), IrType::I32, vec![param], false);
        function.blocks = vec![block(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(30),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                alloca(0, 32, 32),
                intrinsic(
                    Some(1),
                    IntrinsicOp::Loadu256,
                    Some(0),
                    vec![Operand::Const(IrConst::I64(4096))],
                ),
                Instruction::Store {
                    val: Operand::Const(IrConst::I32(1)),
                    ptr: Value(30),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                intrinsic(
                    Some(2),
                    IntrinsicOp::Pcmpeqb256,
                    Some(20),
                    vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                ),
            ],
        )];
        assert_eq!(fuse_in_function(&mut function), 0);
        let Instruction::Intrinsic { args, .. } = function.blocks[0].instructions.last().unwrap()
        else {
            panic!("expected consumer");
        };
        assert!(
            matches!(args[0], Operand::Value(Value(0))),
            "param write must invalidate a constant-address forward"
        );
    }

    #[test]
    fn constant_address_source_may_alias_an_alloca_write() {
        // A fixed address can denote stack storage (for example on a target
        // with a fixed stack mapping). An alloca is not disjoint merely
        // because its address is computed dynamically.
        let mut function = function(
            "const_src_alloca",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(50, 4, 4),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Const(IrConst::I64(4096))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(50),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
        let Instruction::Intrinsic { args, .. } = function.blocks[0].instructions.last().unwrap()
        else {
            panic!("expected consumer");
        };
        assert!(
            matches!(args[0], Operand::Value(Value(0))),
            "an absolute address can alias stack storage"
        );
    }

    #[test]
    fn intrinsic_write_to_slot_invalidates_pending_load() {
        // v = load(p); v = setzero(); use(v)  — the reassignment writes the
        // slot itself.  Forwarding use(v) to p would read stale data; the
        // slot-vs-write check must kill the forward.
        let mut function = function(
            "slot_reassign",
            vec![block(
                0,
                vec![
                    alloca(1, 32, 32), // load slot / variable
                    alloca(6, 32, 32), // consumer result slot
                    intrinsic(
                        Some(3),
                        IntrinsicOp::Loadu256,
                        Some(1),
                        vec![Operand::Value(Value(2))],
                    ),
                    intrinsic(Some(4), IntrinsicOp::Setzero256, Some(1), vec![]),
                    intrinsic(
                        Some(5),
                        IntrinsicOp::Paddb256,
                        Some(6),
                        vec![Operand::Value(Value(1)), Operand::Value(Value(8))],
                    ),
                ],
            )],
        );
        fuse_in_function(&mut function);
        let Instruction::Intrinsic { args, .. } = function.blocks[0].instructions.last().unwrap()
        else {
            panic!("expected consumer");
        };
        assert!(
            matches!(args[0], Operand::Value(Value(1))),
            "forward after slot reassignment must not reach the stale source"
        );
    }

    #[test]
    fn store_effect_contract_temp_forwarding_barrier() {
        // Test all args-form writers, including the half-wide pair store.
        for op in crate::ir::intrinsics::VECTOR_STORES {
            let mut function = function(
                "vec_store",
                vec![block(
                    0,
                    vec![
                        alloca(1, 32, 32),
                        alloca(6, 32, 32),
                        intrinsic(
                            Some(3),
                            IntrinsicOp::Loadu256,
                            Some(1),
                            vec![Operand::Value(Value(2))],
                        ),
                        intrinsic(
                            None,
                            op,
                            None,
                            vec![
                                Operand::Value(Value(7)),
                                Operand::Value(Value(2)),
                                Operand::Value(Value(8)),
                            ],
                        ),
                        intrinsic(
                            Some(5),
                            IntrinsicOp::Paddb256,
                            Some(6),
                            vec![Operand::Value(Value(1)), Operand::Value(Value(9))],
                        ),
                    ],
                )],
            );
            fuse_in_function(&mut function);
            let Instruction::Intrinsic { args, .. } =
                function.blocks[0].instructions.last().unwrap()
            else {
                panic!("expected consumer");
            };
            // The VecStore wrote through Value(2), the load's source: the forward
            // must have been killed.
            assert!(matches!(args[0], Operand::Value(Value(1))));
        }
    }

    #[test]
    fn load_with_multiple_consumer_sites_is_not_partially_forwarded() {
        let mut function = function(
            "multi_consumer",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 0),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::LoaduPs256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::AddPs256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                    intrinsic(
                        Some(3),
                        IntrinsicOp::MulPs256,
                        Some(22),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(23))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
        assert!(matches!(
            function.blocks[0].instructions[2],
            Instruction::Intrinsic { ref args, .. }
                if matches!(args[0], Operand::Value(Value(0)))
        ));
    }

    #[test]
    fn pointer_arithmetic_source_cannot_be_assumed_alloca_confined() {
        let mut function = function(
            "address_arithmetic",
            vec![block(
                0,
                vec![
                    alloca(14, 32, 0),
                    alloca(28, 32, 0),
                    alloca(4, 32, 0),
                    Instruction::Copy {
                        dest: Value(17),
                        src: Operand::Const(IrConst::I64(4)),
                    },
                    Instruction::BinOp {
                        dest: Value(18),
                        op: IrBinOp::Add,
                        lhs: Operand::Value(Value(4)),
                        rhs: Operand::Value(Value(17)),
                        ty: IrType::I64,
                    },
                    intrinsic(
                        Some(20),
                        IntrinsicOp::Loadu256,
                        Some(14),
                        vec![Operand::Value(Value(18))],
                    ),
                    Instruction::BinOp {
                        dest: Value(25),
                        op: IrBinOp::Add,
                        lhs: Operand::Value(Value(4)),
                        rhs: Operand::Value(Value(17)),
                        ty: IrType::I64,
                    },
                    intrinsic(Some(26), IntrinsicOp::Setzero256, Some(28), vec![]),
                    intrinsic(
                        Some(30),
                        IntrinsicOp::Pcmpeqb256,
                        Some(28),
                        vec![Operand::Value(Value(14)), Operand::Value(Value(25))],
                    ),
                ],
            )],
        );
        // Even a source formed by integer arithmetic from an alloca is not
        // proven disjoint from the result-slot write between load and use.
        assert_eq!(fuse_in_function(&mut function), 0);
        let Instruction::Intrinsic { args, .. } = function.blocks[0].instructions.last().unwrap()
        else {
            panic!("expected consumer");
        };
        assert!(matches!(args[0], Operand::Value(Value(14))));
    }

    #[test]
    fn fence_and_atomic_load_are_forwarding_barriers() {
        for barrier in [
            Instruction::Fence {
                ordering: AtomicOrdering::SeqCst,
            },
            Instruction::AtomicLoad {
                dest: Value(30),
                ptr: Operand::Value(Value(31)),
                ty: IrType::I32,
                ordering: AtomicOrdering::Acquire,
            },
        ] {
            let mut function = function(
                "barrier",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        intrinsic(
                            Some(1),
                            IntrinsicOp::Loadu256,
                            Some(0),
                            vec![Operand::Value(Value(10))],
                        ),
                        barrier,
                        intrinsic(
                            Some(2),
                            IntrinsicOp::Pcmpeqb256,
                            Some(20),
                            vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                        ),
                    ],
                )],
            );
            assert_eq!(fuse_in_function(&mut function), 0);
        }
    }

    #[test]
    fn aligned_load_source_is_not_a_forwarding_consumer() {
        let mut function = function(
            "aligned_chain",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 32, 32),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    intrinsic(
                        Some(3),
                        IntrinsicOp::Load256,
                        Some(1),
                        vec![Operand::Value(Value(0))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
        assert!(matches!(
            &function.blocks[0].instructions[3],
            Instruction::Intrinsic { args, .. }
                if matches!(args[0], Operand::Value(Value(0)))
        ));
    }

    #[test]
    fn write_only_destinations_do_not_keep_a_forwarded_load_alive() {
        let mut function = function(
            "write_only_home",
            vec![block(
                0,
                vec![
                    alloca(0, 16, 16),
                    intrinsic(Some(1), IntrinsicOp::Setzero128, Some(0), vec![]),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Loaddqu,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    intrinsic(
                        Some(3),
                        IntrinsicOp::Paddw128,
                        Some(11),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(12))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 1);
        assert_eq!(function.blocks[0].instructions.len(), 3);
        assert!(!function.blocks[0].instructions.iter().any(|inst| matches!(
            inst,
            Instruction::Intrinsic {
                op: IntrinsicOp::Loaddqu,
                ..
            }
        )));
        assert!(matches!(
            &function.blocks[0].instructions[2],
            Instruction::Intrinsic { args, .. }
                if matches!(args[0], Operand::Value(Value(10)))
        ));
    }

    #[test]
    fn scalar_intrinsic_argument_is_never_forwarded() {
        let mut function = function(
            "scalar_arg",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::SetEpi32_256,
                        Some(20),
                        vec![Operand::Value(Value(0))],
                    ),
                ],
            )],
        );
        assert_eq!(fuse_in_function(&mut function), 0);
    }

    #[test]
    fn raw_avx_fp_widths_and_pointer_positions_are_exact() {
        use IntrinsicOp::*;
        for (op, vectors) in [
            (DivPs256, 2),
            (MinPs256, 2),
            (MaxPs256, 2),
            (CmpPs256, 2),
            (ShufPs256, 2),
            (DivPd256, 2),
            (MinPd256, 2),
            (MaxPd256, 2),
            (CmpPd256, 2),
            (ShufPd256, 2),
            (UnpcklPs256, 2),
            (UnpckhPs256, 2),
            (UnpcklPd256, 2),
            (UnpckhPd256, 2),
            (HaddPs256, 2),
            (HsubPs256, 2),
            (AddsubPs256, 2),
            (AddsubPd256, 2),
            (DpPs256, 2),
            (VpermilvarPs256, 2),
            (VpermilvarPd256, 2),
            (BlendPs256, 2),
            (BlendPd256, 2),
            (SqrtPs256, 1),
            (RcpPs256, 1),
            (RsqrtPs256, 1),
            (SqrtPd256, 1),
            (RoundPs256, 1),
            (RoundPd256, 1),
            (VpermilPs256, 1),
            (VpermilPd256, 1),
        ] {
            assert_eq!(op.vector_home_width(), Some(32), "{op:?}");
            assert_eq!(op.vector_result_width(), Some(32), "{op:?}");
            assert_eq!(intrinsic_dest_required_alignment(op, true, 32), Some(0));
            for index in 0..4 {
                assert_eq!(
                    pointer_vector_arg_width(op, index),
                    (index < vectors).then_some(32),
                    "{op:?} arg {index}"
                );
            }
        }
        // 128-bit variable permutes are 16-byte values, not 32-byte ones.
        for (op, vectors) in [(VpermilvarPs128, 2), (VpermilvarPd128, 2)] {
            assert_eq!(op.vector_home_width(), Some(16), "{op:?}");
            assert_eq!(op.vector_result_width(), Some(16), "{op:?}");
            for index in 0..4 {
                assert_eq!(
                    pointer_vector_arg_width(op, index),
                    (index < vectors).then_some(16),
                    "{op:?} arg {index}"
                );
            }
        }
    }

    #[test]
    fn raw_avx_fp_private_homes_can_relax_alignment() {
        for op in [
            IntrinsicOp::MinPs256,
            IntrinsicOp::MaxPs256,
            IntrinsicOp::CmpPs256,
            IntrinsicOp::MinPd256,
            IntrinsicOp::MaxPd256,
            IntrinsicOp::CmpPd256,
        ] {
            let mut f = function(
                "raw_fp",
                vec![block(
                    0,
                    vec![
                        alloca(0, 32, 32),
                        alloca(1, 32, 32),
                        alloca(2, 32, 32),
                        intrinsic(
                            Some(3),
                            op,
                            Some(2),
                            vec![
                                Operand::Value(Value(0)),
                                Operand::Value(Value(1)),
                                Operand::Const(IrConst::I32(14)),
                            ],
                        ),
                    ],
                )],
            );
            assert_eq!(downgrade_in_function(&mut f), 3, "{op:?}");
            for inst in &f.blocks[0].instructions[..3] {
                assert!(matches!(inst, Instruction::Alloca { align: 0, .. }));
            }
        }
    }

    #[test]
    fn alignment_relaxation_tracks_safe_gep_aliases() {
        let mut function = function(
            "align_gep",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::GetElementPtr {
                        dest: Value(1),
                        base: Value(0),
                        offset: Operand::Const(IrConst::I64(8)),
                        ty: IrType::I8,
                    },
                    Instruction::Load {
                        dest: Value(2),
                        ptr: Value(1),
                        ty: IrType::I64,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 1);
        assert!(matches!(
            function.blocks[0].instructions[0],
            Instruction::Alloca { align: 0, .. }
        ));
    }

    #[test]
    fn wide_scalar_access_retains_natural_alignment() {
        let mut function = function(
            "wide_scalar_alignment",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::Load {
                        dest: Value(1),
                        ptr: Value(0),
                        ty: IrType::I128,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 1);
        assert!(matches!(
            function.blocks[0].instructions[0],
            Instruction::Alloca { align: 16, .. }
        ));
    }

    #[test]
    fn alignment_observed_as_integer_is_not_relaxed() {
        let mut function = function(
            "align_integer",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::BinOp {
                        dest: Value(1),
                        op: IrBinOp::And,
                        lhs: Operand::Value(Value(0)),
                        rhs: Operand::Const(IrConst::I64(31)),
                        ty: IrType::I64,
                    },
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 0);
    }

    #[test]
    fn vectorizer_offset_cannot_hide_an_address_observation() {
        let mut function = function(
            "offset_address",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(
                        Some(2),
                        IntrinsicOp::LoadF64x4,
                        Some(3),
                        vec![Operand::Value(Value(4)), Operand::Value(Value(0))],
                    ),
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 0);
    }

    #[test]
    fn whole_vector_store_family_allows_alignment_relaxation() {
        // The SIMD vector lowering's merge/result temporary: written whole by
        // `VecStore<fam>` (`args = [value, ptr, 0]`, `dest_ptr = ptr`), read
        // whole by `VecLoad<fam>`.  Both are unaligned forms: align 32 -> 0.
        let mut function = function(
            "vecstore",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    intrinsic(Some(9), IntrinsicOp::VecZeroF32x8, None, vec![]),
                    intrinsic(
                        None,
                        IntrinsicOp::VecStoreF32x8,
                        Some(0),
                        vec![
                            Operand::Value(Value(9)),
                            Operand::Value(Value(0)),
                            Operand::Const(IrConst::I64(0)),
                        ],
                    ),
                    intrinsic(
                        Some(10),
                        IntrinsicOp::VecLoadI32x8,
                        None,
                        vec![Operand::Value(Value(0)), Operand::Const(IrConst::I64(0))],
                    ),
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 1);
        assert!(matches!(
            function.blocks[0].instructions[0],
            Instruction::Alloca { align: 0, .. }
        ));
        // A 16-byte store into a 32-byte object is a partial write: the
        // exact-width gate keeps the object's alignment.
        let mut partial = function.clone();
        partial.blocks[0].instructions[0] = alloca(0, 32, 32);
        partial.blocks[0].instructions[2] = intrinsic(
            None,
            IntrinsicOp::VecStoreF32x4,
            Some(0),
            vec![
                Operand::Value(Value(9)),
                Operand::Value(Value(0)),
                Operand::Const(IrConst::I64(0)),
            ],
        );
        assert_eq!(downgrade_in_function(&mut partial), 0);
        // The alloca in the VALUE position of a store is an address escape.
        let mut escaped = function.clone();
        escaped.blocks[0].instructions[0] = alloca(0, 32, 32);
        escaped.blocks[0].instructions[2] = intrinsic(
            None,
            IntrinsicOp::VecStoreF32x8,
            Some(1),
            vec![
                Operand::Value(Value(0)),
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(0)),
            ],
        );
        assert_eq!(downgrade_in_function(&mut escaped), 0);
    }

    #[test]
    fn unaligned_store_destination_allows_alignment_relaxation() {
        let mut function = function(
            "storeu",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 32, 16),
                    intrinsic(
                        None,
                        IntrinsicOp::Storeu256,
                        Some(0),
                        vec![Operand::Value(Value(1))],
                    ),
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 1);
        assert!(matches!(
            function.blocks[0].instructions[0],
            Instruction::Alloca { align: 0, .. }
        ));
    }

    #[test]
    fn aligned_avx_load_and_store_retain_align32() {
        for (name, inst) in [
            (
                "aligned_load",
                intrinsic(
                    Some(2),
                    IntrinsicOp::Load256,
                    Some(1),
                    vec![Operand::Value(Value(0))],
                ),
            ),
            (
                "aligned_store",
                intrinsic(
                    None,
                    IntrinsicOp::Store256,
                    Some(0),
                    vec![Operand::Value(Value(1))],
                ),
            ),
        ] {
            let mut function = function(
                name,
                vec![block(0, vec![alloca(0, 32, 32), alloca(1, 32, 16), inst])],
            );
            assert_eq!(downgrade_in_function(&mut function), 0, "{name}");
            assert!(matches!(
                function.blocks[0].instructions[0],
                Instruction::Alloca { align: 32, .. }
            ));
        }
    }

    #[test]
    fn non_temporal_store_retains_required_align16() {
        let mut function = function(
            "movnt",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(1, 16, 16),
                    intrinsic(
                        None,
                        IntrinsicOp::Movntdq,
                        Some(0),
                        vec![Operand::Value(Value(1))],
                    ),
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut function), 1);
        assert!(matches!(
            function.blocks[0].instructions[0],
            Instruction::Alloca { align: 16, .. }
        ));
    }

    #[test]
    fn volatile_and_atomic_allocas_are_not_relaxed() {
        let mut volatile = function(
            "volatile",
            vec![block(
                0,
                vec![Instruction::Alloca {
                    dest: Value(0),
                    ty: IrType::Ptr,
                    size: 32,
                    align: 32,
                    volatile: false,
                    semantic_volatile: true,
                }],
            )],
        );
        assert_eq!(downgrade_in_function(&mut volatile), 0);

        let mut atomic = function(
            "atomic",
            vec![block(
                0,
                vec![
                    alloca(0, 16, 32),
                    Instruction::AtomicLoad {
                        dest: Value(1),
                        ptr: Operand::Value(Value(0)),
                        ty: IrType::I128,
                        ordering: AtomicOrdering::SeqCst,
                    },
                ],
            )],
        );
        assert_eq!(downgrade_in_function(&mut atomic), 0);
    }

    #[test]
    fn integer_address_arithmetic_may_reach_another_alloca() {
        // Integer arithmetic can reconstruct B from A + (B - A).  The
        // frontend sometimes erases pointer/integer casts, so the integer
        // subtraction need not retain explicit casts in IR.
        let mut rewrites = Vec::new();
        for use_gep in [false, true] {
            let mut instructions = vec![
                alloca(0, 32, 32),
                alloca(10, 32, 32),
                alloca(50, 32, 32),
                Instruction::BinOp {
                    dest: Value(51),
                    op: IrBinOp::Sub,
                    lhs: Operand::Value(Value(10)),
                    rhs: Operand::Value(Value(50)),
                    ty: IrType::U64,
                },
            ];
            instructions.push(if use_gep {
                Instruction::GetElementPtr {
                    dest: Value(52),
                    base: Value(50),
                    offset: Operand::Value(Value(51)),
                    ty: IrType::Ptr,
                }
            } else {
                Instruction::BinOp {
                    dest: Value(52),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(50)),
                    rhs: Operand::Value(Value(51)),
                    ty: IrType::U64,
                }
            });
            instructions.extend([
                intrinsic(
                    Some(1),
                    IntrinsicOp::Loadu256,
                    Some(0),
                    vec![Operand::Value(Value(10))],
                ),
                Instruction::Store {
                    val: Operand::Const(IrConst::I32(1)),
                    ptr: Value(52),
                    ty: IrType::I32,
                    seg_override: AddressSpace::Default,
                    volatile: false,
                },
                intrinsic(
                    Some(2),
                    IntrinsicOp::Pcmpeqb256,
                    Some(20),
                    vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                ),
            ]);
            let mut function = function("integer_address_alias", vec![block(0, instructions)]);
            rewrites.push(fuse_in_function(&mut function));
        }
        assert_eq!(
            rewrites,
            [0, 0],
            "integer add and GEP must not prove disjointness"
        );
    }

    #[test]
    fn pointer_root_rejects_lowered_integer_width_offset_arithmetic() {
        let param = IrParam {
            ty: IrType::Ptr,
            noalias: false,
            struct_size: None,
            struct_align: None,
            param_align: None,
            struct_eightbyte_classes: Vec::new(),
            is_f128_sse: false,
            fp_agg_class: None,
        };
        let mut function = IrFunction::new("pointer_add".into(), IrType::I32, vec![param], false);
        function.blocks.push(block(
            0,
            vec![
                Instruction::ParamRef {
                    dest: Value(1),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                Instruction::Cast {
                    dest: Value(2),
                    src: Operand::Const(IrConst::I32(4)),
                    from_ty: IrType::I32,
                    to_ty: IrType::I64,
                },
                Instruction::BinOp {
                    dest: Value(3),
                    op: IrBinOp::Add,
                    lhs: Operand::Value(Value(1)),
                    rhs: Operand::Value(Value(2)),
                    ty: IrType::I64,
                },
            ],
        ));
        assert!(!pointer_root_analysis(&function).roots.contains_key(&3));
    }

    #[test]
    fn pointer_root_gep_only_preserves_a_literal_zero_offset() {
        let function = function(
            "gep_roots",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::GetElementPtr {
                        dest: Value(1),
                        base: Value(0),
                        offset: Operand::Const(IrConst::I64(0)),
                        ty: IrType::Ptr,
                    },
                    Instruction::GetElementPtr {
                        dest: Value(2),
                        base: Value(0),
                        offset: Operand::Const(IrConst::I64(1)),
                        ty: IrType::Ptr,
                    },
                    Instruction::GetElementPtr {
                        dest: Value(3),
                        base: Value(0),
                        offset: Operand::Value(Value(4)),
                        ty: IrType::Ptr,
                    },
                    Instruction::GetElementPtr {
                        dest: Value(5),
                        base: Value(0),
                        offset: Operand::Const(IrConst::I128(1_i128 << 64)),
                        ty: IrType::Ptr,
                    },
                ],
            )],
        );
        let roots = pointer_root_analysis(&function).roots;
        assert_eq!(roots.get(&1), Some(&PointerRoot::Alloca(0)));
        assert!(!roots.contains_key(&2));
        assert!(!roots.contains_key(&3));
        assert!(!roots.contains_key(&5));
    }

    #[test]
    fn pointer_root_casts_require_pointer_preserving_types() {
        for (from_ty, to_ty, keeps_root) in [
            (IrType::Ptr, IrType::Ptr, true),
            (IrType::Ptr, IrType::U32, false),
            (IrType::Ptr, IrType::U64, false),
            (IrType::U32, IrType::Ptr, false),
            (IrType::U64, IrType::Ptr, false),
        ] {
            let function = function(
                "cast_root",
                vec![block(
                    0,
                    vec![
                        alloca(50, 4, 4),
                        Instruction::Cast {
                            dest: Value(51),
                            src: Operand::Value(Value(50)),
                            from_ty,
                            to_ty,
                        },
                    ],
                )],
            );
            assert_eq!(
                pointer_root_analysis(&function).roots.get(&51).copied(),
                keeps_root.then_some(PointerRoot::Alloca(50)),
                "{from_ty:?} -> {to_ty:?}"
            );
        }
    }

    #[test]
    fn narrowing_pointer_cast_does_not_prove_an_alloca_root() {
        let mut function = function(
            "truncated_pointer_clobber",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(50, 4, 4),
                    Instruction::Cast {
                        dest: Value(51),
                        src: Operand::Value(Value(50)),
                        from_ty: IrType::Ptr,
                        to_ty: IrType::U32,
                    },
                    Instruction::Cast {
                        dest: Value(52),
                        src: Operand::Value(Value(51)),
                        from_ty: IrType::U32,
                        to_ty: IrType::Ptr,
                    },
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Const(IrConst::I64(4096))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(52),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        let roots = pointer_root_analysis(&function).roots;
        assert_eq!(
            fuse_in_function(&mut function),
            0,
            "unknown write must block forwarding"
        );
        assert!(
            !roots.contains_key(&51),
            "narrow integer cast is not pointer-preserving"
        );
        assert!(
            !roots.contains_key(&52),
            "integer-to-pointer cast may alias anything"
        );
    }

    #[test]
    fn unknown_integer_pointer_write_may_alias_local_vector_source() {
        let mut function = function(
            "integer_pointer_clobber",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(10, 32, 32),
                    alloca(50, 4, 4),
                    Instruction::Cast {
                        dest: Value(51),
                        src: Operand::Value(Value(50)),
                        from_ty: IrType::Ptr,
                        to_ty: IrType::U32,
                    },
                    Instruction::Cast {
                        dest: Value(52),
                        src: Operand::Value(Value(51)),
                        from_ty: IrType::U32,
                        to_ty: IrType::Ptr,
                    },
                    intrinsic(
                        Some(1),
                        IntrinsicOp::Loadu256,
                        Some(0),
                        vec![Operand::Value(Value(10))],
                    ),
                    Instruction::Store {
                        val: Operand::Const(IrConst::I32(1)),
                        ptr: Value(52),
                        ty: IrType::I32,
                        seg_override: AddressSpace::Default,
                        volatile: false,
                    },
                    intrinsic(
                        Some(2),
                        IntrinsicOp::Pcmpeqb256,
                        Some(20),
                        vec![Operand::Value(Value(0)), Operand::Value(Value(21))],
                    ),
                ],
            )],
        );
        assert_eq!(
            fuse_in_function(&mut function),
            0,
            "unknown write must block forwarding"
        );
    }

    #[test]
    fn pointer_root_rejects_arithmetic_single_seed_loop_phi() {
        let function = function(
            "single_seed_phi",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::Phi {
                        dest: Value(1),
                        ty: IrType::Ptr,
                        incoming: vec![
                            (Operand::Value(Value(0)), BlockId(0)),
                            (Operand::Value(Value(2)), BlockId(1)),
                        ],
                    },
                    Instruction::BinOp {
                        dest: Value(2),
                        op: IrBinOp::Add,
                        lhs: Operand::Value(Value(1)),
                        rhs: Operand::Const(IrConst::I64(32)),
                        ty: IrType::I64,
                    },
                ],
            )],
        );
        let analysis = pointer_root_analysis(&function);
        assert!(!analysis.roots.contains_key(&1));
        assert!(!analysis.roots.contains_key(&2));
        assert!(analysis.recurrence_derived.contains(&1));
        assert!(analysis.recurrence_derived.contains(&2));
    }

    #[test]
    fn pointer_root_solves_identity_single_seed_loop_phi() {
        let function = function(
            "identity_seed_phi",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    Instruction::Phi {
                        dest: Value(1),
                        ty: IrType::Ptr,
                        incoming: vec![
                            (Operand::Value(Value(0)), BlockId(0)),
                            (Operand::Value(Value(2)), BlockId(1)),
                        ],
                    },
                    Instruction::GetElementPtr {
                        dest: Value(2),
                        base: Value(1),
                        offset: Operand::Const(IrConst::I64(0)),
                        ty: IrType::Ptr,
                    },
                ],
            )],
        );
        let analysis = pointer_root_analysis(&function);
        assert_eq!(analysis.roots.get(&1), Some(&PointerRoot::Alloca(0)));
        assert_eq!(analysis.roots.get(&2), Some(&PointerRoot::Alloca(0)));
        assert!(analysis.recurrence_derived.contains(&1));
        assert!(analysis.recurrence_derived.contains(&2));
    }

    #[test]
    fn pointer_root_rejects_multi_seed_pointer_cycle() {
        let function = function(
            "multi_seed_phi",
            vec![block(
                0,
                vec![
                    alloca(0, 32, 32),
                    alloca(3, 32, 32),
                    Instruction::Phi {
                        dest: Value(1),
                        ty: IrType::Ptr,
                        incoming: vec![
                            (Operand::Value(Value(0)), BlockId(0)),
                            (Operand::Value(Value(2)), BlockId(1)),
                        ],
                    },
                    Instruction::Phi {
                        dest: Value(2),
                        ty: IrType::Ptr,
                        incoming: vec![
                            (Operand::Value(Value(3)), BlockId(0)),
                            (Operand::Value(Value(1)), BlockId(1)),
                        ],
                    },
                ],
            )],
        );
        let analysis = pointer_root_analysis(&function);
        assert!(!analysis.roots.contains_key(&1));
        assert!(!analysis.roots.contains_key(&2));
    }

    /// The two-rounding twin of the x86 two-wide group op must be classified
    /// exactly like the fused one, in every table this pass consults.  The
    /// tables are separate `match` arms, so a new member is silently
    /// unclassified unless something forces the comparison: an unclassified
    /// group op leaves the A pointer un-promoted (losing the hoisted
    /// broadcast) or, worse, is treated as overwriting its full destination,
    /// which is a read-modify-write accumulator, not a write-only result.
    // ------------------------------------------------------------------
    // `forward_vector_home_results` (pass gate: `vechomefwd`).
    //
    // The two bypass forms both STOP the write that defined a home, so the
    // tests below are dominated by the refusal paths: every one of them must
    // leave the IR byte-for-byte unchanged. A refusal that silently forwarded
    // would hand the backend a use of memory nobody writes.
    // ------------------------------------------------------------------

    /// Build `fn` with one entry block containing `insts`.
    fn single_block(name: &str, insts: Vec<Instruction>) -> IrFunction {
        function(name, vec![block(0, insts)])
    }

    /// Number of `Intrinsic` instructions in block 0.
    fn intrinsic_count(func: &IrFunction) -> usize {
        func.blocks[0]
            .instructions
            .iter()
            .filter(|i| matches!(i, Instruction::Intrinsic { .. }))
            .count()
    }

    #[test]
    fn relay_bypasses_the_home_and_writes_straight_to_the_destination() {
        // %1 = alloca 32 (home)  ;  %2 = out (another alloca)
        // MinPs256 dest=%3 dest_ptr=%1 args=[%0]
        // VecLoadF32x8 dest=%4 args=[%1, 0]
        // VecStoreF32x8 dest_ptr=%2 args=[%4, %2, 0]
        // -> MinPs256 dest_ptr=%2, and the load/store pair disappears.
        let mut func = single_block(
            "relay",
            vec![
                alloca(1, 32, 32),
                alloca(2, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(1),
                    vec![Operand::Value(Value(0))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadF32x8,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(2),
                    vec![
                        Operand::Value(Value(4)),
                        Operand::Value(Value(2)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 1);
        // Three intrinsics before, one after.
        assert_eq!(intrinsic_count(&func), 1);
        let surviving = func.blocks[0]
            .instructions
            .iter()
            .find_map(|i| match i {
                Instruction::Intrinsic { dest_ptr, op, .. } if *op == IntrinsicOp::MinPs256 => {
                    Some(dest_ptr.map(|v| v.0))
                }
                _ => None,
            })
            .expect("the MinPs256 producer must survive");
        // The producer now targets the real destination, not the home.
        assert_eq!(surviving, Some(2));
        // The retired home's alloca is gone.
        assert!(
            !func.blocks[0]
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Alloca { dest, .. } if dest.0 == 1)),
            "the bypassed home must be deleted"
        );
    }

    /// A position the backend may dereference must keep an address.
    ///
    /// `MinPs256`/`MaxPs256` are `pointer_vector_arg_width` entries: the x86
    /// emitter (`sse_load_arg`, `intrinsics.rs`) uses the operand as a
    /// register only when it is already XMM-resident, and otherwise
    /// reinterprets its low bits as an ADDRESS -- documented there as the
    /// cause of a `simd_movnt` SIGSEGV. Forwarding a spilled register into
    /// such a slot is therefore unsound: it happens to work under low
    /// register pressure on x86-64 and faults on i686, where
    /// `sse_cvt_si64_rounding_i686` dereferenced 0x4b000000 (the 8388608.0f
    /// round-trip constant). The pass must refuse.
    #[test]
    fn spill_refuses_to_forward_into_an_address_operand() {
        // %1 = alloca 32 ; VecZeroF32x8 dest=%2 ; VecStoreF32x8 dest_ptr=%1
        // MinPs256 args=[%0, %1] (address-capable read) -- must stay %1.
        let mut func = single_block(
            "spill_addr",
            vec![
                alloca(1, 32, 32),
                intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(2)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(9),
                    vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
            ],
        );
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "an address-capable operand must never receive a forwarded register"
        );
        assert!(
            func.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: IntrinsicOp::VecStoreF32x8,
                    ..
                }
            )),
            "the spill store must be kept: the home is still read through its address"
        );
    }

    #[test]
    fn spill_forwards_the_stored_register_to_a_register_operand() {
        // The forwardable case: `VecStore*` args[0] is the stored REGISTER
        // (args[1] is the address), so the home's bytes can be handed to a
        // later store without ever becoming an address.
        // %1 = alloca 32 ; VecZeroF32x8 dest=%2 ; VecStoreF32x8 dest_ptr=%1 [%2,%1,0]
        // VecStoreF32x8 dest_ptr=%9 [%1, %9, 0]  -> takes %2 instead.
        let mut func = single_block(
            "spill",
            vec![
                alloca(1, 32, 32),
                intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(2)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(9),
                    vec![
                        Operand::Value(Value(1)),
                        Operand::Value(Value(9)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 1);
        let stores: Vec<_> = func.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Intrinsic {
                    op: IntrinsicOp::VecStoreF32x8,
                    args,
                    ..
                } => Some(args.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            stores.len(),
            1,
            "the dead spill store must be deleted, leaving the reader's own store"
        );
        assert_eq!(
            stores[0][0],
            Operand::Value(Value(2)),
            "the surviving store must take the register, not the retired home"
        );
    }

    #[test]
    fn a_second_write_to_the_home_refuses_the_bypass() {
        let insts = vec![
            alloca(1, 32, 32),
            intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
            intrinsic(
                None,
                IntrinsicOp::VecStoreF32x8,
                Some(1),
                vec![
                    Operand::Value(Value(2)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(0)),
                ],
            ),
            intrinsic(
                Some(3),
                IntrinsicOp::MinPs256,
                Some(9),
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
            ),
            // A second writer to %1: everything after it sees a different value.
            intrinsic(
                Some(5),
                IntrinsicOp::MaxPs256,
                Some(1),
                vec![Operand::Value(Value(0)), Operand::Value(Value(0))],
            ),
        ];
        let before = insts.len();
        let mut func = single_block("two_writers", insts);
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a second write must abort the home"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    #[test]
    fn a_narrow_read_of_the_home_refuses_the_bypass() {
        // The reader classifies only one of its operands as 32-byte vector
        // data, so one use stays unaccounted for and the home must abort.
        let insts = vec![
            alloca(1, 32, 32),
            intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
            intrinsic(
                None,
                IntrinsicOp::VecStoreF32x8,
                Some(1),
                vec![
                    Operand::Value(Value(2)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(0)),
                ],
            ),
            // A 16-byte consumer reading a 32-byte home: width mismatch.
            intrinsic(
                Some(3),
                IntrinsicOp::MinPs256,
                Some(9),
                vec![Operand::Value(Value(1)), Operand::Value(Value(0))],
            ),
            intrinsic(
                Some(4),
                IntrinsicOp::SqrtPs128,
                Some(9),
                vec![Operand::Value(Value(1))],
            ),
        ];
        let before = insts.len();
        let mut func = single_block("narrow_read", insts);
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "an unclassified read must abort the home"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    #[test]
    fn a_partial_width_write_refuses_the_bypass() {
        // A 16-byte store into a 32-byte home leaves bytes only memory can
        // observe, so retiring the home would drop them.
        let insts = vec![
            alloca(1, 32, 32),
            intrinsic(Some(2), IntrinsicOp::VecZeroF64x2, None, vec![]),
            intrinsic(
                None,
                IntrinsicOp::VecStoreF64x2,
                Some(1),
                vec![
                    Operand::Value(Value(2)),
                    Operand::Value(Value(1)),
                    Operand::Const(IrConst::I64(0)),
                ],
            ),
            intrinsic(
                Some(3),
                IntrinsicOp::MinPs256,
                Some(9),
                vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
            ),
        ];
        let before = insts.len();
        let mut func = single_block("partial_write", insts);
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a narrower-than-object write must abort the home"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    #[test]
    fn a_home_used_by_the_block_terminator_is_never_bypassed() {
        // The terminator use shares the block id with real instructions; the
        // sentinel index must be rejected instead of indexing the list.
        let mut func = function(
            "terminator_use",
            vec![
                block(
                    0,
                    vec![
                        alloca(1, 32, 32),
                        intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                        intrinsic(
                            None,
                            IntrinsicOp::VecStoreF32x8,
                            Some(1),
                            vec![
                                Operand::Value(Value(2)),
                                Operand::Value(Value(1)),
                                Operand::Const(IrConst::I64(0)),
                            ],
                        ),
                        intrinsic(
                            Some(3),
                            IntrinsicOp::MinPs256,
                            Some(9),
                            vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                        ),
                    ],
                ),
                block(1, Vec::new()),
            ],
        );
        func.blocks[0].terminator = Terminator::CondBranch {
            cond: Operand::Value(Value(1)),
            true_label: BlockId(1),
            false_label: BlockId(1),
        };
        let before = func.blocks[0].instructions.len();
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a terminator reader must abort the home"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    /// The counting discipline is the pass's entire safety argument: a
    /// reader the plan cannot classify still lands in `uses`, and the plan is
    /// discarded because `forwarded` cannot account for it. This pins the
    /// non-intrinsic reader case -- a `Memcpy` source is a read of the home
    /// that no `arg_rewrites` entry can ever rewrite.
    #[test]
    fn a_non_intrinsic_reader_of_the_home_refuses_the_bypass() {
        let mut func = single_block(
            "memcpy_reader",
            vec![
                alloca(1, 32, 32),
                intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(2)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                Instruction::Memcpy {
                    dest: Value(9),
                    src: Value(1),
                    size: 32,
                },
            ],
        );
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a read the plan cannot rewrite must refuse the home"
        );
        assert!(
            func.blocks[0].instructions.iter().any(|i| matches!(
                i,
                Instruction::Intrinsic {
                    op: IntrinsicOp::VecStoreF32x8,
                    ..
                }
            )),
            "the spill store must be kept: the memcpy still reads the home"
        );
    }

    /// A reader earlier in the block than the producer is counted in `uses`
    /// but can never be in `forwarded`, so the counts differ and the home is
    /// refused. Retiring the write would leave that reader observing whatever
    /// the slot held before.
    #[test]
    fn a_use_before_the_producer_refuses_the_bypass() {
        let mut func = single_block(
            "use_before_producer",
            vec![
                alloca(1, 32, 32),
                // Reads %1 before the store that defines it in this block.
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(9),
                    vec![Operand::Value(Value(0)), Operand::Value(Value(1))],
                ),
                intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(2)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a use preceding the producer must refuse the home"
        );
    }

    /// A volatile home can be observed by something the IR does not name, so
    /// neither bypass form may retire it.
    #[test]
    fn a_volatile_home_is_never_bypassed() {
        let mut func = single_block(
            "volatile_home",
            vec![
                Instruction::Alloca {
                    dest: Value(1),
                    ty: IrType::Ptr,
                    size: 32,
                    align: 32,
                    volatile: true,
                    semantic_volatile: false,
                },
                intrinsic(Some(2), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(2)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(9),
                    vec![
                        Operand::Value(Value(1)),
                        Operand::Value(Value(9)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a volatile home must never be bypassed"
        );
    }

    #[test]
    fn a_relay_whose_destination_alloca_follows_the_producer_is_refused() {
        // Dominance: the rewrite MOVES the destination's use up to the
        // producer, so an Alloca defined after it cannot be the target.
        let insts = vec![
            alloca(1, 32, 32),
            intrinsic(
                Some(3),
                IntrinsicOp::MinPs256,
                Some(1),
                vec![Operand::Value(Value(0))],
            ),
            // The DESTINATION's alloca sits AFTER the producer, so re-pointing
            // the producer at %2 would use it before it is defined.
            alloca(2, 32, 32),
            intrinsic(
                Some(4),
                IntrinsicOp::VecLoadF32x8,
                None,
                vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
            ),
            intrinsic(
                None,
                IntrinsicOp::VecStoreF32x8,
                Some(2),
                vec![
                    Operand::Value(Value(4)),
                    Operand::Value(Value(2)),
                    Operand::Const(IrConst::I64(0)),
                ],
            ),
        ];
        let before = insts.len();
        let mut func = single_block("dest_after_producer", insts);
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a destination defined after the producer must be refused"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    #[test]
    fn a_relay_destination_narrower_than_the_result_is_refused() {
        // The producer is re-pointed at the relay store's destination, so
        // that object -- not the home -- has to hold the whole result. A
        // 16-byte destination cannot take the 32-byte `MinPs256` result.
        let insts = vec![
            alloca(1, 32, 32),
            intrinsic(
                Some(3),
                IntrinsicOp::MinPs256,
                Some(1),
                vec![Operand::Value(Value(0))],
            ),
            // Destination declared up front and dominating, but too small.
            alloca(2, 16, 16),
            intrinsic(
                Some(4),
                IntrinsicOp::VecLoadF32x8,
                None,
                vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
            ),
            intrinsic(
                None,
                IntrinsicOp::VecStoreF32x8,
                Some(2),
                vec![
                    Operand::Value(Value(4)),
                    Operand::Value(Value(2)),
                    Operand::Const(IrConst::I64(0)),
                ],
            ),
        ];
        let before = insts.len();
        let mut func = single_block("dest_too_small", insts);
        assert_eq!(
            forward_vector_home_results(&mut func),
            0,
            "a destination narrower than the result must be refused"
        );
        assert_eq!(func.blocks[0].instructions.len(), before);
    }

    #[test]
    fn a_relay_destination_that_is_not_a_home_needs_no_size_check() {
        // A parameter or GEP destination is not a stack home, so there is no
        // object to measure. The relay store already writes exactly `width`
        // bytes through that pointer, so the producer writes the same bytes
        // to the same place under the same contract. This is the
        // `vmovdqu %ymm0,(%rdi)` epilogue store in `avx_fp_private` and is
        // the whole point of the relay: gating it on `allocas` would cost
        // the entire measured win (41 vs 57 instructions).
        let mut func = single_block(
            "dest_is_parameter",
            vec![
                Instruction::ParamRef {
                    dest: Value(7),
                    param_idx: 0,
                    ty: IrType::Ptr,
                },
                alloca(1, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(1),
                    vec![Operand::Value(Value(0))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadF32x8,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                // %7 is never declared as an alloca: a parameter.
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(7),
                    vec![
                        Operand::Value(Value(4)),
                        Operand::Value(Value(7)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        assert_eq!(
            forward_vector_home_results(&mut func),
            1,
            "a non-home destination must not block the relay"
        );
        let producer = func.blocks[0]
            .instructions
            .iter()
            .find_map(|i| match i {
                Instruction::Intrinsic {
                    op: IntrinsicOp::MinPs256,
                    dest_ptr,
                    ..
                } => dest_ptr.clone(),
                _ => None,
            })
            .expect("the MinPs256 producer must survive");
        assert_eq!(
            producer,
            Value(7),
            "the producer must write straight to the parameter"
        );
    }

    #[test]
    fn conflicting_plans_are_pruned_rather_than_dangling_a_definition() {
        // Two relays over the SAME store: the second names instruction 3 as
        // its producer while the first retires it. Dropping one keeps the
        // survivor's forwarded value defined.
        let mut func = single_block(
            "conflict",
            vec![
                alloca(1, 32, 32),
                alloca(2, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(1),
                    vec![Operand::Value(Value(0))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadF32x8,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(2),
                    vec![
                        Operand::Value(Value(4)),
                        Operand::Value(Value(2)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        );
        let _ = forward_vector_home_results(&mut func);
        // The invariant that matters: every value still used is still defined.
        let mut defined = std::collections::HashSet::new();
        for b in &func.blocks {
            for i in &b.instructions {
                if let Some(d) = i.dest() {
                    defined.insert(d.0);
                }
            }
        }
        for b in &func.blocks {
            for i in &b.instructions {
                i.for_each_used_value(|v| {
                    // Parameters/allocas below 3 are the fixture's roots.
                    assert!(
                        defined.contains(&v) || v < 3,
                        "value v{v} is used but no longer defined"
                    );
                });
            }
        }
    }

    fn home_relay_fixture(destination: u32) -> IrFunction {
        single_block(
            "relay_audit",
            vec![
                alloca(1, 32, 32),
                alloca(destination, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::MinPs256,
                    Some(1),
                    vec![Operand::Value(Value(0)), Operand::Value(Value(0))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadF32x8,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(destination),
                    vec![
                        Operand::Value(Value(4)),
                        Operand::Value(Value(destination)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        )
    }

    fn home_spill_fixture(barrier: Instruction, destination: u32) -> IrFunction {
        single_block(
            "spill_audit",
            vec![
                alloca(1, 32, 32),
                alloca(2, 32, 32),
                alloca(destination, 32, 32),
                intrinsic(Some(3), IntrinsicOp::VecZeroF32x8, None, vec![]),
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(1),
                    vec![
                        Operand::Value(Value(3)),
                        Operand::Value(Value(1)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                barrier,
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(destination),
                    vec![
                        Operand::Value(Value(1)),
                        Operand::Value(Value(destination)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
            ],
        )
    }

    #[test]
    fn relay_refuses_intervening_clobbers_in_either_gap() {
        let barriers = [
            Instruction::Store {
                val: Operand::Const(IrConst::I32(7)),
                ptr: Value(2),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::Load {
                dest: Value(8),
                ptr: Value(2),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::Memcpy {
                dest: Value(2),
                src: Value(0),
                size: 32,
            },
            Instruction::Fence {
                ordering: AtomicOrdering::SeqCst,
            },
            Instruction::InlineAsm {
                template: String::new(),
                outputs: Vec::new(),
                inputs: Vec::new(),
                clobbers: vec!["memory".into()],
                operand_types: Vec::new(),
                goto_labels: Vec::new(),
                input_symbols: Vec::new(),
                seg_overrides: Vec::new(),
            },
        ];
        for barrier in barriers {
            for gap in [3, 4] {
                let mut func = home_relay_fixture(9);
                func.blocks[0].instructions.insert(gap, barrier.clone());
                let before = func.blocks[0].instructions.clone();
                assert_eq!(
                    forward_vector_home_results(&mut func),
                    0,
                    "gap {gap}: {barrier:?}"
                );
                assert_eq!(
                    format!("{:?}", func.blocks[0].instructions),
                    format!("{before:?}")
                );
            }
        }
    }

    #[test]
    fn relay_refuses_read_modify_write_producers() {
        for op in [
            IntrinsicOp::FmaF64x4,
            IntrinsicOp::FmaF64x4Hoisted,
            IntrinsicOp::FmaF64x4SIB,
            IntrinsicOp::FmaF64x4HoistedSIB,
            IntrinsicOp::MulAddF64x4HoistedSIB,
        ] {
            let mut func = home_relay_fixture(9);
            let Instruction::Intrinsic { op: slot, args, .. } = &mut func.blocks[0].instructions[2]
            else {
                unreachable!()
            };
            *slot = op;
            args.resize(5, Operand::Value(Value(0)));
            let before = func.blocks[0].instructions.clone();
            assert_eq!(forward_vector_home_results(&mut func), 0, "{op:?}");
            assert_eq!(
                format!("{:?}", func.blocks[0].instructions),
                format!("{before:?}")
            );
        }
    }

    /// The register-result shape: an intrinsic that both writes a home and
    /// produces a register value, read back by a whole-vector load that feeds
    /// arithmetic.  The load's result is replaced by the register and the home
    /// write is retired, so the loop-invariant constant stops round-tripping
    /// through the frame (measured on `_mm256_set1_epi64x` in a loop:
    /// 23 -> 22 instructions for the whole function, with the 2 reloads gone).
    #[test]
    fn register_result_home_is_forwarded() {
        let mut func = single_block(
            "result_forward",
            vec![
                alloca(1, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::SetEpi64x256,
                    Some(1),
                    vec![Operand::Const(IrConst::I64(3))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadI64x4,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    Some(5),
                    IntrinsicOp::VecAddI64x4,
                    None,
                    vec![Operand::Value(Value(4)), Operand::Value(Value(9))],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 1);
        let ops: Vec<_> = func.blocks[0]
            .instructions
            .iter()
            .filter_map(|i| match i {
                Instruction::Intrinsic {
                    dest,
                    op,
                    dest_ptr,
                    args,
                } => Some((
                    dest.map(|d| d.0),
                    *op,
                    dest_ptr.map(|d| d.0),
                    format!("{args:?}"),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(ops.len(), 2, "{ops:?}");
        assert_eq!(ops[0].0, Some(3));
        assert_eq!(ops[0].2, None, "the home write must be retired");
        assert_eq!(ops[1].1, IntrinsicOp::VecAddI64x4);
        assert!(
            ops[1].3.contains("Value(3)"),
            "the add must read the register result: {ops:?}"
        );
    }

    /// A reader whose single consumer is store-like (it has a `dest_ptr`) is
    /// the relay's business, and a malformed one must not become legal just
    /// because this pass could also rewrite it.
    #[test]
    fn register_result_defers_store_readers_to_the_relay() {
        let mut func = home_relay_fixture(2);
        // Break the relay's contract: the store grows a register result.
        if let Instruction::Intrinsic { dest, .. } = &mut func.blocks[0].instructions[4] {
            *dest = Some(Value(8));
        }
        let before = func.blocks[0].instructions.clone();
        assert_eq!(forward_vector_home_results(&mut func), 0);
        assert_eq!(
            format!("{:?}", func.blocks[0].instructions),
            format!("{before:?}")
        );
    }

    /// The producer must cover the whole object: a narrower write leaves part
    /// of the home defined by something else, so the register cannot stand in
    /// for the load.
    #[test]
    fn register_result_requires_a_full_width_producer() {
        let mut func = single_block(
            "result_narrow",
            vec![
                alloca(1, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::VecZeroI64x2,
                    Some(1),
                    vec![Operand::Const(IrConst::I64(3))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadI64x4,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    Some(5),
                    IntrinsicOp::VecAddI64x4,
                    None,
                    vec![Operand::Value(Value(4)), Operand::Value(Value(9))],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 0);
    }

    /// Any use of the home that is not a whole-vector load makes the bytes
    /// observable elsewhere; the whole plan is refused.
    #[test]
    fn register_result_refuses_an_escaping_use() {
        let mut func = single_block(
            "result_escape",
            vec![
                alloca(1, 16, 16),
                intrinsic(
                    Some(3),
                    IntrinsicOp::VecZeroI64x2,
                    Some(1),
                    vec![Operand::Const(IrConst::I64(3))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadI64x2,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    Some(5),
                    IntrinsicOp::VecAddI64x2,
                    None,
                    vec![Operand::Value(Value(4)), Operand::Value(Value(9))],
                ),
                Instruction::Load {
                    dest: Value(6),
                    ty: IrType::Ptr,
                    ptr: Value(1),
                    volatile: false,
                    seg_override: AddressSpace::Default,
                },
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 0);
    }

    /// A producer that is itself a direct full-width load has a foldable
    /// memory form; forwarding its register would replace a memory operand
    /// with a separate load (measured as a 4 -> 8 instruction regression).
    #[test]
    fn register_result_leaves_direct_loads_to_the_load_canonicalizer() {
        let mut func = single_block(
            "result_load",
            vec![
                alloca(1, 32, 32),
                intrinsic(
                    Some(3),
                    IntrinsicOp::LoaduPs256,
                    Some(1),
                    vec![Operand::Value(Value(0))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadF32x8,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
                intrinsic(
                    Some(5),
                    IntrinsicOp::VecAddF32x8,
                    None,
                    vec![Operand::Value(Value(4)), Operand::Value(Value(9))],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 0);
    }

    /// A load with no readers is dead code, not a forwarding opportunity.
    #[test]
    fn register_result_refuses_a_dead_load() {
        let mut func = single_block(
            "result_dead",
            vec![
                alloca(1, 16, 16),
                intrinsic(
                    Some(3),
                    IntrinsicOp::VecZeroI64x2,
                    Some(1),
                    vec![Operand::Const(IrConst::I64(3))],
                ),
                intrinsic(
                    Some(4),
                    IntrinsicOp::VecLoadI64x2,
                    None,
                    vec![Operand::Value(Value(1)), Operand::Const(IrConst::I64(0))],
                ),
            ],
        );
        assert_eq!(forward_vector_home_results(&mut func), 0);
    }

    #[test]
    fn relay_refuses_malformed_reader_and_store_shapes() {
        // Each mutation changes exactly one part of the load/store contract.
        for case in 0..10 {
            let mut func = home_relay_fixture(9);
            {
                let Instruction::Intrinsic {
                    op, dest_ptr, args, ..
                } = &mut func.blocks[0].instructions[3]
                else {
                    unreachable!()
                };
                match case {
                    0 => *op = IntrinsicOp::VecLoadF64x2,
                    1 => *dest_ptr = Some(Value(1)),
                    2 => args[0] = Operand::Value(Value(0)),
                    3 => args[1] = Operand::Const(IrConst::I64(1)),
                    4 => args.push(Operand::Const(IrConst::I64(0))),
                    _ => {}
                }
            }
            if case >= 5 {
                let Instruction::Intrinsic {
                    dest,
                    dest_ptr,
                    args,
                    ..
                } = &mut func.blocks[0].instructions[4]
                else {
                    unreachable!()
                };
                match case {
                    5 => *dest = Some(Value(8)),
                    6 => args[0] = Operand::Value(Value(3)),
                    7 => args[1] = Operand::Value(Value(0)),
                    8 => args[2] = Operand::Const(IrConst::I64(1)),
                    9 => *dest_ptr = Some(Value(0)),
                    _ => unreachable!(),
                }
            }
            let before = func.blocks[0].instructions.clone();
            assert_eq!(forward_vector_home_results(&mut func), 0, "case {case}");
            assert_eq!(
                format!("{:?}", func.blocks[0].instructions),
                format!("{before:?}")
            );
        }
    }

    #[test]
    fn relay_refuses_unrooted_and_out_of_object_destination() {
        for case in 0..5 {
            let mut func = home_relay_fixture(2);
            let offset = match case {
                0 => Operand::Const(IrConst::I64(1)), // 32-byte write exceeds object
                1 => Operand::Const(IrConst::I64(-1)),
                2 => Operand::Value(Value(0)),
                3 => Operand::Const(IrConst::I128(-1)),
                _ => Operand::Const(IrConst::I128(1_i128 << 64)),
            };
            func.blocks[0].instructions.insert(
                2,
                Instruction::GetElementPtr {
                    dest: Value(9),
                    base: Value(2),
                    offset,
                    ty: IrType::Ptr,
                },
            );
            let Instruction::Intrinsic { dest_ptr, args, .. } = &mut func.blocks[0].instructions[5]
            else {
                unreachable!()
            };
            *dest_ptr = Some(Value(9));
            args[1] = Operand::Value(Value(9));
            let before = func.blocks[0].instructions.clone();
            assert_eq!(forward_vector_home_results(&mut func), 0, "case {case}");
            assert_eq!(
                format!("{:?}", func.blocks[0].instructions),
                format!("{before:?}")
            );
        }
    }

    #[test]
    fn relay_destination_object_root_follows_only_bounded_constant_geps() {
        let mut func = home_relay_fixture(2);
        if let Instruction::Alloca { size, .. } = &mut func.blocks[0].instructions[1] {
            *size = 128;
        }
        // Parameter <- GEP(32) <- GEP(32): a bounded object-root walk.
        func.blocks[0].instructions.insert(
            0,
            Instruction::ParamRef {
                dest: Value(20),
                param_idx: 0,
                ty: IrType::Ptr,
            },
        );
        for (dest, base, offset) in [
            (21, 20, Operand::Const(IrConst::I64(32))),
            (22, 21, Operand::Const(IrConst::I64(32))),
            (23, 2, Operand::Const(IrConst::I64(32))),
            (24, 2, Operand::Value(Value(0))),
            (25, 2, Operand::Const(IrConst::I64(-1))),
            (26, 2, Operand::Const(IrConst::I64(97))),
        ] {
            func.blocks[0].instructions.insert(
                2,
                Instruction::GetElementPtr {
                    dest: Value(dest),
                    base: Value(base),
                    offset,
                    ty: IrType::Ptr,
                },
            );
        }
        let allocas = collect_allocas(&func);
        let mut defs = FxHashMap::default();
        for (bi, block) in func.blocks.iter().enumerate() {
            for (ii, inst) in block.instructions.iter().enumerate() {
                if let Some(dest) = inst.dest() {
                    defs.insert(dest.0, (bi, ii));
                }
            }
        }
        let roots = pointer_root_analysis(&func).roots;
        for value in [21, 22] {
            assert_eq!(
                relay_destination_object_root(value, &func, &defs, &roots, &allocas, 32),
                Some(PointerRoot::Param {
                    index: 0,
                    noalias: false
                })
            );
        }
        assert_eq!(
            relay_destination_object_root(23, &func, &defs, &roots, &allocas, 32),
            Some(PointerRoot::Alloca(2))
        );
        for value in [24, 25, 26] {
            assert_eq!(
                relay_destination_object_root(value, &func, &defs, &roots, &allocas, 32),
                None
            );
        }
    }

    #[test]
    fn spill_refuses_unknown_root_clobbers_but_keeps_distinct_alloca_access() {
        let distinct = Instruction::Store {
            val: Operand::Const(IrConst::I32(7)),
            ptr: Value(2),
            ty: IrType::I32,
            seg_override: AddressSpace::Default,
            volatile: false,
        };
        let mut func = home_spill_fixture(distinct.clone(), 9);
        assert_eq!(forward_vector_home_results(&mut func), 1);
        let barriers = [
            Instruction::Store {
                val: Operand::Const(IrConst::I32(7)),
                ptr: Value(8),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::Load {
                dest: Value(7),
                ptr: Value(8),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: false,
            },
            Instruction::Store {
                val: Operand::Const(IrConst::I32(7)),
                ptr: Value(2),
                ty: IrType::I32,
                seg_override: AddressSpace::SegGs,
                volatile: false,
            },
            Instruction::Load {
                dest: Value(7),
                ptr: Value(2),
                ty: IrType::I32,
                seg_override: AddressSpace::Default,
                volatile: true,
            },
            Instruction::Memcpy {
                dest: Value(8),
                src: Value(0),
                size: 32,
            },
            Instruction::Fence {
                ordering: AtomicOrdering::SeqCst,
            },
            Instruction::AtomicLoad {
                dest: Value(7),
                ptr: Operand::Value(Value(2)),
                ty: IrType::I32,
                ordering: AtomicOrdering::SeqCst,
            },
            Instruction::StackRestore { ptr: Value(8) },
            intrinsic(
                Some(7),
                IntrinsicOp::Loadu256,
                None,
                vec![Operand::Value(Value(8))],
            ),
            intrinsic(
                Some(7),
                IntrinsicOp::Loadu256,
                None,
                vec![Operand::Const(IrConst::I64(4096))],
            ),
        ];
        for barrier in barriers {
            let mut func = home_spill_fixture(barrier.clone(), 9);
            let before = func.blocks[0].instructions.clone();
            assert_eq!(forward_vector_home_results(&mut func), 0, "{barrier:?}");
            assert_eq!(
                format!("{:?}", func.blocks[0].instructions),
                format!("{before:?}")
            );
        }
    }

    #[test]
    fn spill_earlier_reader_write_must_be_disjoint_from_home() {
        for (destination, expected) in [(1, 0), (9, 1)] {
            let mut func = home_spill_fixture(
                intrinsic(
                    None,
                    IntrinsicOp::VecStoreF32x8,
                    Some(destination),
                    vec![
                        Operand::Value(Value(1)),
                        Operand::Value(Value(destination)),
                        Operand::Const(IrConst::I64(0)),
                    ],
                ),
                9,
            );
            // The barrier is an earlier reader of home %1. Its destination
            // write is inside the union interval ending at the final reader.
            assert_eq!(forward_vector_home_results(&mut func), expected);
        }
    }

    #[test]
    fn relay_cannot_target_a_home_whose_defining_spill_is_retired() {
        // Construct independent plans directly: the current planner already
        // refuses a home with a second write, but pruning is a separate
        // safety layer for future plan producers and must not rely on that
        // incidental rejection. A retired spill's register readers ignore a
        // relay's new memory write into the same home.
        let spill = HomeForward {
            block: 0,
            producer: 3,
            home: 2,
            kind: HomeBypass::Spill,
            value: Some(3),
            arg_rewrites: vec![(4, 0)],
            load_rewrites: Vec::new(),
            dead: vec![3],
        };
        let relay = HomeForward {
            block: 0,
            producer: 5,
            home: 1,
            kind: HomeBypass::Relay { destination: 2 },
            value: None,
            arg_rewrites: Vec::new(),
            load_rewrites: Vec::new(),
            dead: vec![6, 7],
        };
        let mut defs = FxHashMap::default();
        defs.insert(2, (0, 3));
        defs.insert(3, (0, 2));
        let kept = prune_conflicting_plans(vec![spill, relay], &defs);
        assert_eq!(kept.len(), 1);
        assert!(matches!(kept[0].kind, HomeBypass::Spill));
        assert_eq!(kept[0].home, 2);
    }

    #[test]
    fn semantic_volatile_unused_alloca_is_not_deleted() {
        let mut func = single_block(
            "semantic_volatile",
            vec![Instruction::Alloca {
                dest: Value(1),
                ty: IrType::Ptr,
                size: 32,
                align: 32,
                volatile: false,
                semantic_volatile: true,
            }],
        );
        assert_eq!(remove_unused_allocas(&mut func), 0);
        assert_eq!(func.blocks[0].instructions.len(), 1);
    }

    #[test]
    fn the_two_rounding_twin_matches_the_fused_group_op() {
        use crate::ir::intrinsics::IntrinsicOp as O;
        for index in 0..4 {
            assert_eq!(
                pointer_vector_arg_width(O::FmaF64x2Hoisted, index),
                pointer_vector_arg_width(O::MulAddF64x2Hoisted, index),
                "pointer-vector arg width disagrees at arg {index}"
            );
            assert_eq!(
                intrinsic_arg_required_alignment(O::FmaF64x2Hoisted, index),
                intrinsic_arg_required_alignment(O::MulAddF64x2Hoisted, index),
                "argument alignment disagrees at arg {index}"
            );
        }
        for op in [O::FmaF64x2Hoisted, O::MulAddF64x2Hoisted] {
            assert_eq!(intrinsic_arg_required_alignment(op, 0), Some(0));
            assert_eq!(intrinsic_arg_required_alignment(op, 1), None);
            assert_eq!(intrinsic_dest_required_alignment(op, false, 16), Some(0));
            assert!(
                !intrinsic_overwrites_full_result(op),
                "{op:?} reads its destination"
            );
            assert!(intrinsic_dest_reads_old_value(op), "{op:?} accumulates");
            assert_eq!(whole_vector_store_width(op), None, "{op:?}");
        }
    }

    #[test]
    fn restrict_roots_are_distinct_but_plain_parameters_are_not() {
        let restricted = PointerRoot::Param {
            index: 0,
            noalias: true,
        };
        let plain = PointerRoot::Param {
            index: 1,
            noalias: false,
        };
        assert!(roots_proven_distinct(restricted, plain));
        assert!(!roots_proven_distinct(
            plain,
            PointerRoot::Param {
                index: 2,
                noalias: false,
            },
        ));
    }
}

#[cfg(test)]
mod mask_compare_forwarding_tests {
    use super::*;

    /// The forwarding table is the load-bearing piece of the roundtrip fix:
    /// args[0]/args[1] must be classified as vector bytes at the EXACT EVEX
    /// width, while args[2] is a scalar predicate immediate.  Forwarding a
    /// load into args[2] would replace `$imm` with an address and miscompile
    /// every `_mm_cmp_epi*_mask`.
    #[test]
    fn mask_compare_operands_are_width_classified_but_the_predicate_is_not() {
        for (op, w) in [
            (IntrinsicOp::CmpEpi8Mask128, 16),
            (IntrinsicOp::CmpeqEpu8Mask128, 16),
            (IntrinsicOp::CmpEpi64Mask128, 16),
            (IntrinsicOp::CmpEpu16Mask256, 32),
            (IntrinsicOp::CmpEpi32Mask256, 32),
            (IntrinsicOp::CmpeqEpu8Mask256, 32),
            (IntrinsicOp::CmpEpi8Mask512, 64),
            (IntrinsicOp::CmpeqEpu16Mask512, 64),
            (IntrinsicOp::CmpEpu64Mask512, 64),
        ] {
            assert_eq!(pointer_vector_arg_width(op, 0), Some(w), "{op:?} arg0");
            assert_eq!(pointer_vector_arg_width(op, 1), Some(w), "{op:?} arg1");
            for index in [2, 3, 8] {
                assert_eq!(
                    pointer_vector_arg_width(op, index),
                    None,
                    "{op:?} arg{index} is not a vector byte window"
                );
            }
        }
    }

    /// A lookalike intrinsic (name contains `Mask`) must NOT inherit the
    /// mask-compare classification: masked loads/stores have a mask operand
    /// and a pointer, not two symmetric vector byte windows.
    #[test]
    fn mask_lookalikes_are_not_classified_as_mask_compares() {
        for op in [
            IntrinsicOp::MaskzLoaduEpi8_128,
            IntrinsicOp::MaskStoreuEpi8_256,
            IntrinsicOp::MaskzSet1Epi16_512,
            IntrinsicOp::Pdep32,
            IntrinsicOp::VecLoadI64x2,
        ] {
            assert_eq!(op.mask_compare_vector_width(), None, "{op:?}");
        }
    }
}

/// Alignment and partial-write contract of the AVX non-temporal and
/// sign-bit-masked memory ops.  A wrong row here is silent: a 256-bit stream
/// store with a 16-byte requirement would be promoted to a stack slot that the
/// hardware then faults on, and a masked store classified as a full overwrite
/// would let promotion drop the unselected lanes.
#[cfg(test)]
mod masked_nontemporal_contract_tests {
    use super::*;

    #[test]
    fn non_temporal_store_destinations_are_aligned_to_their_width() {
        for (op, align) in [
            (IntrinsicOp::Movntdq, 16),
            (IntrinsicOp::Movntpd, 16),
            (IntrinsicOp::Movntps, 16),
            (IntrinsicOp::Movntdq256, 32),
            (IntrinsicOp::Movntpd256, 32),
            (IntrinsicOp::Movntps256, 32),
        ] {
            assert_eq!(
                intrinsic_dest_required_alignment(op, false, 64),
                Some(align),
                "{op:?} destination alignment"
            );
        }
    }

    #[test]
    fn streaming_load_source_is_aligned_to_its_width() {
        assert_eq!(
            intrinsic_arg_required_alignment(IntrinsicOp::Movntdqa128, 0),
            Some(16)
        );
        assert_eq!(
            intrinsic_arg_required_alignment(IntrinsicOp::Movntdqa256, 0),
            Some(32)
        );
        // Only the source (arg 0) carries the alignment contract.
        assert_eq!(
            intrinsic_arg_required_alignment(IntrinsicOp::Movntdqa256, 1),
            None
        );
    }

    #[test]
    fn masked_stores_are_partial_writes_and_never_full_overwrites() {
        for op in [
            IntrinsicOp::MaskStorePs128,
            IntrinsicOp::MaskStorePd128,
            IntrinsicOp::MaskStoreD128,
            IntrinsicOp::MaskStoreQ128,
            IntrinsicOp::MaskStorePs256,
            IntrinsicOp::MaskStorePd256,
            IntrinsicOp::MaskStoreD256,
            IntrinsicOp::MaskStoreQ256,
        ] {
            assert!(
                !intrinsic_overwrites_full_result(op),
                "{op:?} is a partial write"
            );
        }
    }
}
