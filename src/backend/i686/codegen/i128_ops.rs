//! I686Codegen: 128-bit (i128) and 64-bit pair operations.
//!
//! On i686, "i128" operations actually operate on 64-bit values using eax:edx pairs.
//! This module also contains the i64 bit-manipulation helpers and the
//! mul-accumulate chain fusion (`res = res*base + val`, the kstrtoull/
//! simple_strtoull parser hot shape).

use super::emit::{I686Codegen, phys_reg_name};
use crate::backend::regalloc::compute_i686_mulacc_chains_with_config;
use crate::backend::state::StackSlot;
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::emit;
use crate::ir::reexports::{IrBinOp, IrCmpOp, IrConst, Operand, Value};

/// A 128-bit operand reached i686 codegen in a form lowering never produces:
/// C has no 128-bit integer type on i686 (the frontend rejects `__int128`, as
/// GCC does), and the `_Float128`/`_Decimal128` carriers live in 16-byte stack
/// slots and convert only through helper calls. Every such site shares this
/// one cold, caller-tracked exit rather than emitting wrong code.
#[cold]
#[track_caller]
fn i128_lowering_invariant(what: std::fmt::Arguments<'_>) -> ! {
    panic!("i686: {what}")
}

/// A FUSED mul-acc chain, with every operand reference resolved against the
/// FINAL register allocation (homes + slots). Produced by
/// `resolve_mulacc_plans` after the RA; consumed by `emit_mulacc_chain_head`.
///
/// References are stored as Slot/Reg/Imm TOKENS, never pre-formatted
/// strings: `slot_ref()` is only valid once the prologue has established
/// `frame_base_offset` (at plan time it is still zero/stale), and formatting
/// at emission time keeps every ref correct by construction.
pub(super) struct MulAccPlan {
    /// The tail (Add) dest t2 — the fused store target.
    pub tail_dest: u32,
    /// The Mul's lhs (res) — loaded into %eax:%edx by emit_load_acc_pair.
    pub lhs: Operand,
    /// Low-half reference of the rhs (base).
    pub rhs_lo: MulRef,
    /// The addend (val) low-half reference.
    pub addend_lo: MulRef,
    /// How the addend's high half is produced.
    pub addend_hi: AddendHi,
    /// The lhs (`res`) has a **provably zero high word** — it is a
    /// zero-extending cast from a 32-bit-or-narrower unsigned type
    /// (`zext_wide_values`). For a 64-bit product `(ahi:alo) * blo` only the
    /// low 64 bits are wanted, so the `ahi*blo` cross term is exactly zero and
    /// the whole three-instruction staging (`movl %edx,%ecx` /
    /// `imull …, %ecx` / `addl %ecx,%edx`) disappears, leaving the single
    /// `mull` — GCC's own shape for `(u64)a * b`. Sound by construction: the
    /// shape `movl %edx,%ecx; mull …` already banks on `%ecx` being dead
    /// after the cross-term add, so removing the block cannot add a live
    /// range.
    pub lhs_hi_zero: bool,
}

/// Resolved operand reference for the fused chain emission.
#[derive(Debug, Clone)]
pub(super) enum MulRef {
    /// 32-bit immediate.
    Imm(i32),
    /// Safe register home (∉ {eax,edx,ecx}).
    Reg(crate::backend::regalloc::PhysReg),
    /// 32-bit slot (narrow value) or a wide slot's low half.
    Slot(StackSlot),
    /// A wide slot's high half.
    SlotHi(StackSlot),
}

/// Addend high-half production for the fused accumulate.
#[derive(Debug, Clone)]
pub(super) enum AddendHi {
    /// The high half is this immediate (zext → 0, sext-const → hi bits).
    Imm(i32),
    /// High half = sign replication of the low source (sext feeder):
    /// `movl src,%ecx; sarl $31,%ecx` before the add.
    Sext,
    /// The low source is `bytes` (1 or 2) wide and its 32-bit home holds
    /// those bytes and nothing certain above them: narrow arithmetic is not
    /// cut back in its home (`unsigned short n = 0; n--` leaves `0xffffffff`
    /// there), the casts that read it do the cutting, and the feeder cast of
    /// a fused chain emits nothing. The fused add therefore extends the
    /// source itself, through %ecx, by sign if `signed`.
    Narrow { bytes: u8, signed: bool },
    /// High half readable from this reference (materialized slot's high
    /// word).
    Ref(MulRef),
}

impl I686Codegen {
    /// Resolve mul-acc chain plans AFTER register allocation (homes/slots
    /// final) — called at the end of calculate_stack_space_impl. A chain
    /// fuses only when every operand reference is resolvable and safe:
    ///
    /// - tail dest t2 must have a slot pair (wide values are slot-based; a
    ///   slotless dest cannot take the fused dual store).
    /// - a VIRTUAL feeder (cast emits nothing) requires its 32-bit source to
    ///   be directly referenceable: register home ∉ {eax,edx,ecx} (the fused
    ///   sequence clobbers all three BEFORE the addend read), or a slot, or
    ///   an immediate. Otherwise the feeder MATERIALIZES (cast emits its
    ///   stores) and the head reads the cast dest's slot pair — except
    ///   when the cast sits between head and tail (slot not yet written).
    /// - the rhs (base) must be zext-provable (3-term product shape) or a
    ///   zero-high constant; the addend may be ANY materialized-before-head
    ///   wide value (both halves readable from its slot pair), a constant
    ///   (lo+hi immediates), or a feeder.
    /// - a feeder whose source is 8 or 16 bits wide is not read as 32: the
    ///   home of a narrow value holds its own bits and nothing certain
    ///   above them, and a virtual cast extends nothing. A narrow addend is
    ///   extended by the fused add itself ([`AddendHi::Narrow`]); a narrow
    ///   base keeps its cast and is read from the slot the cast writes.
    pub(super) fn resolve_mulacc_plans(&mut self, func: &crate::ir::reexports::IrFunction) {
        self.mulacc_plans.clear();
        self.mulacc_head_of.clear();
        self.mulacc_fused_tails.clear();
        self.mulacc_virtual_casts.clear();
        if self.state.ra_config.no_mulacc {
            return;
        }
        let table = compute_i686_mulacc_chains_with_config(func, &self.state.ra_config);
        if table.chains.is_empty() {
            return;
        }

        // Widening cast dest -> (source operand, from_ty).
        let mut feeder_src: crate::common::fx_hash::FxHashMap<u32, (Operand, IrType)> =
            crate::common::fx_hash::FxHashMap::default();
        for block in &func.blocks {
            for inst in &block.instructions {
                if let crate::ir::reexports::Instruction::Cast {
                    dest,
                    src,
                    from_ty,
                    to_ty,
                } = inst
                {
                    let widening = matches!(
                        (from_ty, to_ty),
                        (
                            IrType::U8
                                | IrType::U16
                                | IrType::U32
                                | IrType::Ptr
                                | IrType::I8
                                | IrType::I16
                                | IrType::I32,
                            IrType::I64 | IrType::U64
                        )
                    );
                    if widening {
                        feeder_src.insert(dest.0, (src.clone(), *from_ty));
                    }
                }
            }
        }

        for chain in &table.chains {
            // ---- Shared reference helpers (final RA; TOKENS, not strings). ----
            // A type whose values do not fill a 32-bit home.
            fn sub_word(ty: IrType) -> bool {
                matches!(ty, IrType::U8 | IrType::I8 | IrType::U16 | IrType::I16)
            }
            // NARROW (32-bit) source reference: safe register home
            // (∉ {eax,edx,ecx} — the fused sequence's scratch set), or slot.
            fn narrow_ref_of(cg: &I686Codegen, v: &Value) -> Option<MulRef> {
                if cg.state.wide_values.contains(&v.0) {
                    return None;
                }
                if let Some(&phys) = cg.reg_assignments.get(&v.0) {
                    if matches!(phys.0, 4 | 5 | 6) {
                        return None;
                    }
                    return Some(MulRef::Reg(phys));
                }
                cg.state.get_slot(v.0).map(MulRef::Slot)
            }
            // WIDE value slot-pair references (low, high).
            fn wide_pair_refs(cg: &I686Codegen, v: &Value) -> Option<(MulRef, MulRef)> {
                let slot = cg.state.get_slot(v.0)?;
                Some((MulRef::Slot(slot), MulRef::SlotHi(slot)))
            }
            // RHS (base) low-half reference: zext-provable only.
            fn resolve_rhs_lo(
                cg: &I686Codegen,
                op: &Operand,
                feeder: Option<u32>,
                feeder_src: &crate::common::fx_hash::FxHashMap<u32, (Operand, IrType)>,
            ) -> Option<MulRef> {
                match op {
                    Operand::Const(c) => {
                        let v = c.to_i64()?;
                        if (v as u128) >> 32 != 0 {
                            return None;
                        }
                        Some(MulRef::Imm(v as i32))
                    }
                    Operand::Value(v) => {
                        if let Some(fdest) = feeder {
                            let Some((src, from_ty)) = feeder_src.get(&fdest) else {
                                return None;
                            };
                            if from_ty.is_signed() {
                                return None; // sext base: bhi unprovable
                            }
                            match src {
                                Operand::Const(c) => {
                                    let v = c.to_i64()?;
                                    if (v as u128) >> 32 != 0 {
                                        return None;
                                    }
                                    Some(MulRef::Imm(v as i32))
                                }
                                Operand::Value(sv) => {
                                    // The multiply reads all 32 bits of its
                                    // operand, twice, with no register left
                                    // to extend an 8- or 16-bit source into
                                    // (see `AddendHi::Narrow`): such a base
                                    // is read from the slot its cast wrote.
                                    if !sub_word(*from_ty) {
                                        if let Some(r) = narrow_ref_of(cg, sv) {
                                            return Some(r);
                                        }
                                    }
                                    // Materialized fallback: zext slot low half.
                                    if !cg.zext_wide_values.contains(&v.0) {
                                        return None;
                                    }
                                    wide_pair_refs(cg, v).map(|(lo, _)| lo)
                                }
                            }
                        } else {
                            // Materialized / cross-block zext dest.
                            if !cg.zext_wide_values.contains(&v.0) {
                                return None;
                            }
                            wide_pair_refs(cg, v).map(|(lo, _)| lo)
                        }
                    }
                }
            }
            // ADDEND (lo, hi) references.
            fn resolve_addend_ref(
                cg: &I686Codegen,
                op: &Operand,
                feeder: Option<u32>,
                after_head: bool,
                feeder_src: &crate::common::fx_hash::FxHashMap<u32, (Operand, IrType)>,
            ) -> Option<(MulRef, AddendHi)> {
                match op {
                    Operand::Const(c) => {
                        let v = c.to_i64()?;
                        let lo = (v & 0xFFFF_FFFF) as i32;
                        let hi = ((v as u128 >> 32) & 0xFFFF_FFFF) as i32;
                        Some((MulRef::Imm(lo), AddendHi::Imm(hi)))
                    }
                    Operand::Value(v) => {
                        if let Some(fdest) = feeder {
                            let Some((src, from_ty)) = feeder_src.get(&fdest) else {
                                return None;
                            };
                            match src {
                                Operand::Const(c) => resolve_addend_ref(
                                    cg,
                                    &Operand::Const(c.clone()),
                                    None,
                                    false,
                                    feeder_src,
                                ),
                                Operand::Value(sv) => {
                                    if let Some(r) = narrow_ref_of(cg, sv) {
                                        let hi = match from_ty {
                                            IrType::U8 | IrType::I8 => AddendHi::Narrow {
                                                bytes: 1,
                                                signed: from_ty.is_signed(),
                                            },
                                            IrType::U16 | IrType::I16 => AddendHi::Narrow {
                                                bytes: 2,
                                                signed: from_ty.is_signed(),
                                            },
                                            _ if from_ty.is_signed() => AddendHi::Sext,
                                            _ => AddendHi::Imm(0),
                                        };
                                        return Some((r, hi));
                                    }
                                    if after_head {
                                        return None; // slot not yet written
                                    }
                                    // Materialized fallback: slot pair.
                                    let (lo, hi) = wide_pair_refs(cg, v)?;
                                    Some((lo, AddendHi::Ref(hi)))
                                }
                            }
                        } else {
                            // Materialized / cross-block value: slot pair.
                            if after_head {
                                return None;
                            }
                            let (lo, hi) = wide_pair_refs(cg, v)?;
                            Some((lo, AddendHi::Ref(hi)))
                        }
                    }
                }
            }

            let Some(rhs_lo) = resolve_rhs_lo(self, &chain.rhs, chain.rhs_feeder, &feeder_src)
            else {
                if std::env::var_os("CCC_DEBUG_MULACC").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[MULACC] chain head={} tail={} REJECTED (rhs unresolved)",
                        chain.head_dest, chain.tail_dest
                    ));
                }
                continue;
            };
            let Some((addend_lo, addend_hi)) = resolve_addend_ref(
                self,
                &chain.addend,
                chain.addend_feeder,
                chain.addend_cast_after_head,
                &feeder_src,
            ) else {
                if std::env::var_os("CCC_DEBUG_MULACC").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[MULACC] chain head={} tail={} REJECTED (addend unresolved)",
                        chain.head_dest, chain.tail_dest
                    ));
                }
                continue;
            };
            // t2 must take the fused dual store.
            if self.state.get_slot(chain.tail_dest).is_none() {
                if std::env::var_os("CCC_DEBUG_MULACC").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[MULACC] chain head={} tail={} REJECTED (tail dest slotless)",
                        chain.head_dest, chain.tail_dest
                    ));
                }
                continue;
            }
            // Virtualize the feeders whose source ref was taken directly
            // (exactly the narrow_ref_of outcome: safe register home or slot).
            for f in chain.feeders() {
                let src_direct = match feeder_src.get(&f) {
                    // The base of 8 or 16 bits was not taken directly: its
                    // cast has to write the slot the multiply reads.
                    Some((Operand::Value(_), from_ty))
                        if chain.rhs_feeder == Some(f) && sub_word(*from_ty) =>
                    {
                        false
                    }
                    Some((Operand::Value(sv), _)) => narrow_ref_of(self, sv).is_some(),
                    Some((Operand::Const(_), _)) => true,
                    _ => false,
                };
                if src_direct {
                    self.mulacc_virtual_casts.insert(f);
                }
            }
            // Crossed single-use no-op casts are dead: their only reader
            // (the chain) now emits nothing. Suppress their slot-pair
            // copies via the same virtual set (checked in the I64<->U64
            // same-size cast branch). Sound only for FUSED chains — this
            // code path is reached exclusively after acceptance.
            for d in &chain.dead_nop_casts {
                self.mulacc_virtual_casts.insert(*d);
            }
            let lhs_hi_zero = matches!(
                &chain.lhs,
                Operand::Value(v) if self.zext_wide_values.contains(&v.0)
            );
            if std::env::var_os("CCC_DEBUG_MULACC").is_some() {
                lccc::cli::stderr_line(format_args!(
                    "[MULACC] chain head={} tail={} FUSED (rhs_lo={:?} addend_lo={:?} addend_hi={:?} rhs_feeder={:?} addend_feeder={:?} lhs_hi_zero={})",
                    chain.head_dest,
                    chain.tail_dest,
                    rhs_lo,
                    addend_lo,
                    addend_hi,
                    chain.rhs_feeder,
                    chain.addend_feeder,
                    lhs_hi_zero,
                ));
            }
            let plan = MulAccPlan {
                tail_dest: chain.tail_dest,
                lhs: chain.lhs.clone(),
                rhs_lo,
                addend_lo,
                addend_hi,
                lhs_hi_zero,
            };
            self.mulacc_head_of
                .insert(chain.head_dest, self.mulacc_plans.len());
            self.mulacc_fused_tails.insert(chain.tail_dest);
            self.mulacc_plans.push(plan);
        }
    }

    /// Format a resolved reference token AT EMISSION TIME — `slot_ref()` is
    /// only valid once the prologue has established `frame_base_offset`
    /// (zero/stale at plan time).
    fn mulref_str(&self, r: &MulRef) -> String {
        match r {
            MulRef::Imm(v) => format!("${}", v),
            MulRef::Reg(p) => format!("%{}", phys_reg_name(*p)),
            MulRef::Slot(s) => self.slot_ref(*s),
            MulRef::SlotHi(s) => self.slot_ref_offset(*s, 4),
        }
    }

    /// `%ecx` = the low `bytes` (1 or 2) of `src`, extended to 32 bits: the
    /// extension the virtual feeder cast of an [`AddendHi::Narrow`] addend
    /// would have made.
    fn emit_narrow_addend_into_ecx(&mut self, src: &MulRef, bytes: u8, signed: bool) {
        let extend = match (bytes, signed) {
            (1, false) => "movzbl",
            (1, true) => "movsbl",
            (_, false) => "movzwl",
            (_, true) => "movswl",
        };
        match src {
            MulRef::Reg(p) => {
                let reg = phys_reg_name(*p);
                if bytes == 2 {
                    let word = crate::backend::x86_common::reg_to_16(reg);
                    emit!(self.state, "    {} %{}, %ecx", extend, word);
                } else if reg == "ebx" {
                    emit!(self.state, "    {} %bl, %ecx", extend);
                } else {
                    // %esi, %edi and %ebp have no byte register here.
                    emit!(self.state, "    movl %{}, %ecx", reg);
                    emit!(self.state, "    {} %cl, %ecx", extend);
                }
            }
            // A slot holds the value's own bytes first, whatever follows.
            MulRef::Slot(_) => {
                let slot = self.mulref_str(src);
                emit!(self.state, "    {} {}, %ecx", extend, slot);
            }
            // Never the reference of a narrow source (`narrow_ref_of` gives
            // a register or a slot); read whole, which is what they are.
            MulRef::Imm(_) | MulRef::SlotHi(_) => {
                let whole = self.mulref_str(src);
                emit!(self.state, "    movl {}, %ecx", whole);
            }
        }
    }

    /// Emit the FUSED mul-acc chain head: the whole `res*base + val`
    /// expression in GCC's shape — product through the 3-term zero-high-half
    /// form, addend added in place, single dual store to the tail dest.
    /// The product temp is never stored (single use, consumed here).
    pub(super) fn emit_mulacc_chain_head(&mut self, plan_idx: usize) {
        // Clone the plan out first: emission needs &mut self throughout.
        let (lhs, rhs_lo_t, addend_lo_t, addend_hi, tail_dest, lhs_hi_zero) = {
            let plan = &self.mulacc_plans[plan_idx];
            (
                plan.lhs.clone(),
                plan.rhs_lo.clone(),
                plan.addend_lo.clone(),
                plan.addend_hi.clone(),
                plan.tail_dest,
                plan.lhs_hi_zero,
            )
        };
        // `rhs_lo` is formatted per-branch below: the zero-high path uses it
        // as a `movl` source into `%edx`, the general path as a `mull`/`imull`
        // memory operand, and formatting it once up front would only format it
        // on paths that never use the general form.
        let addend_lo = self.mulref_str(&addend_lo_t);
        let addend_hi_is_zero = matches!(&addend_hi, AddendHi::Imm(0));
        let addend_lo_zero = matches!(&addend_lo_t, MulRef::Imm(0));
        let tail = Value(tail_dest);

        // res pair -> %eax:%edx
        self.emit_load_acc_pair(&lhs);
        if lhs_hi_zero {
            // The lhs high word is provably zero (a zero-extending cast), so
            // the `ahi*blo` cross term of `(ahi:alo) * blo` is exactly zero
            // and only the low 64 bits are wanted. Two consequences:
            //
            //   * nothing needs `%edx`'s pre-`mull` value, so `%ecx` is NOT
            //     live across the multiply and no `movl %edx, %ecx` lifeline
            //     is needed -- `%edx` can carry the low factor straight into
            //     the implicit-operand multiply;
            //   * the cross term never has to be added, so `addl %ecx, %edx`
            //     goes away too.
            //
            // That is the difference between lccc's
            //     movl %edx, %ecx; movl $blo, %edx; mull %edx; addl %ecx, %edx
            // and GCC's single `mull`. `%edx` holds the loaded high half and
            // is dead here for this shape, which is exactly why the general
            // path below can afford to spend it on the lifeline instead.
            match rhs_lo_t {
                // `mull` has no immediate form: `%edx` is the free scratch.
                MulRef::Imm(blo) => emit!(self.state, "    movl ${}, %edx", blo),
                ref other => {
                    let rhs_lo = self.mulref_str(other);
                    emit!(self.state, "    movl {}, %edx", rhs_lo);
                }
            }
            self.state.emit("    mull %edx"); // eax:edx = alo*blo
        } else if let MulRef::Imm(blo) = rhs_lo_t {
            // mull has no immediate form: stage the low factor through %edx.
            self.state.emit("    movl %edx, %ecx");
            emit!(self.state, "    imull ${}, %ecx", blo); // ahi*blo
            emit!(self.state, "    movl ${}, %edx", blo);
            self.state.emit("    mull %edx"); // eax:edx = alo*blo
            self.state.emit("    addl %ecx, %edx");
        } else {
            let rhs_lo = self.mulref_str(&rhs_lo_t);
            self.state.emit("    movl %edx, %ecx");
            emit!(self.state, "    imull {}, %ecx", rhs_lo); // ahi*blo
            emit!(self.state, "    mull {}", rhs_lo); // eax:edx = alo*blo
            self.state.emit("    addl %ecx, %edx");
        }
        // Fused accumulate.
        if !(addend_hi_is_zero && addend_lo_zero) {
            match &addend_hi {
                AddendHi::Imm(hi) => {
                    emit!(self.state, "    addl {}, %eax", addend_lo);
                    emit!(self.state, "    adcl ${}, %edx", hi);
                }
                AddendHi::Sext => {
                    // hi = sign replication of the source: stage through
                    // %ecx (dead after the cross-term add above).
                    emit!(self.state, "    movl {}, %ecx", addend_lo);
                    self.state.emit("    sarl $31, %ecx");
                    emit!(self.state, "    addl {}, %eax", addend_lo);
                    self.state.emit("    adcl %ecx, %edx");
                }
                AddendHi::Ref(hi_ref) => {
                    let hi = self.mulref_str(hi_ref);
                    emit!(self.state, "    addl {}, %eax", addend_lo);
                    emit!(self.state, "    adcl {}, %edx", hi);
                }
                AddendHi::Narrow { bytes, signed } => {
                    // %ecx is dead after the cross-term add above.
                    self.emit_narrow_addend_into_ecx(&addend_lo_t, *bytes, *signed);
                    self.state.emit("    addl %ecx, %eax");
                    self.state.emit("    adcl $0, %edx");
                    if *signed {
                        // A negative addend is its unsigned reading less
                        // 2^32: -1 into the high half, 0 for the others.
                        self.state.emit("    sarl $31, %ecx");
                        self.state.emit("    addl %ecx, %edx");
                    }
                }
            }
        }
        // Single dual store: ONLY the tail dest (the product is dead).
        self.emit_store_acc_pair(&tail);
        self.state.reg_cache.invalidate_all();
    }

    /// Direct 64-bit RHS reference for the i64 fast paths: a constant pair
    /// (immediates) or a wide value's slot pair (memory operands). This is
    /// what lets `res & mask`, `res * base` and 64-bit compares avoid the
    /// i128 stack-staging dance (`pushl` both halves, operate through
    /// `(%esp)`, `addl $8`) — the boot corpus' number parsers paid ~25
    /// extra bytes per 64-bit ALU site for it.
    fn i64_rhs_ref(&self, rhs: &Operand) -> Option<(String, String)> {
        match rhs {
            Operand::Const(c) => {
                let v: u128 = match c {
                    IrConst::I64(v) => *v as u128,
                    IrConst::I128(v) => (*v as u128) & 0xFFFF_FFFF_FFFF_FFFF,
                    IrConst::F64(f) => f.to_bits() as u128,
                    IrConst::Zero => 0,
                    other => other.to_i64()? as u128,
                };
                let lo = (v & 0xFFFF_FFFF) as i32;
                let hi = ((v >> 32) & 0xFFFF_FFFF) as i32;
                Some((format!("${}", lo), format!("${}", hi)))
            }
            Operand::Value(v) => {
                if !self.state.wide_values.contains(&v.0) {
                    return None;
                }
                let slot = self.state.get_slot(v.0)?;
                Some((self.slot_ref(slot), self.slot_ref_offset(slot, 4)))
            }
        }
    }

    /// i64 ALU fast path (i686): load the LHS pair into %eax:%edx, then
    /// apply the RHS through immediates or direct memory operands — GCC's
    /// shape — instead of staging both operands through the stack. Handles
    /// Add/Sub/And/Or/Xor/Mul. Returns false (caller falls back to the i128
    /// path) for shapes it cannot express: `mull` has no immediate form, so
    /// a constant RHS multiplies through %ecx.
    /// Load 64-bit `lhs` into `%eax:%edx` and shift/rotate count `rhs` into
    /// `%ecx` without clobbering either operand when one is register-homed or
    /// parked in the other's target register (`%ecx` vs `%eax`/`%edx`).
    fn stage_i64_pair_and_ecx(&mut self, lhs: &Operand, rhs: &Operand) {
        // Match the pair loader's register-home preference exactly. A wide
        // value with a proven zero high half is just as vulnerable to an
        // ECX overwrite as a narrow value in that register.
        let lhs_in_ecx = matches!(
            lhs,
            Operand::Value(v)
                if self.pair_can_use_gpr_home(v.0)
                    && self.reg_assignments.get(&v.0).copied()
                        == Some(crate::backend::regalloc::PhysReg(4))
        );
        let lhs_in_acc_no_home = matches!(
            lhs,
            Operand::Value(v)
                if !self.state.wide_values.contains(&v.0)
                    && !self.reg_assignments.contains_key(&v.0)
                    && self.state.get_slot(v.0).is_none()
        );
        if !lhs_in_ecx && !lhs_in_acc_no_home {
            self.operand_to_ecx(rhs);
            self.emit_load_acc_pair(lhs);
            return;
        }
        // operand_to_ecx reads a register home first, regardless of width;
        // preserve that count before using EDX as the lhs staging register.
        let rhs_in_edx = matches!(
            rhs,
            Operand::Value(v)
                if self.reg_assignments.get(&v.0).copied()
                    == Some(crate::backend::regalloc::PhysReg(5))
        );
        if lhs_in_acc_no_home {
            if rhs_in_edx {
                self.state.emit("    movl %edx, %ecx");
                self.state.emit("    xorl %edx, %edx");
            } else {
                self.state.emit("    movl %eax, %edx");
                self.operand_to_ecx(rhs);
                self.state.emit("    movl %edx, %eax");
                self.state.emit("    xorl %edx, %edx");
            }
            return;
        }
        if rhs_in_edx {
            self.state.emit("    movl %ecx, %eax");
            self.state.emit("    movl %edx, %ecx");
            self.state.emit("    xorl %edx, %edx");
        } else {
            self.state.emit("    movl %ecx, %edx");
            self.operand_to_ecx(rhs);
            self.state.emit("    movl %edx, %eax");
            self.state.emit("    xorl %edx, %edx");
        }
    }

    /// i64 shift/rotate helpers (i686): stage variable shift counts directly
    /// into `%ecx` and 64-bit value into `%eax:%edx`, avoiding 8-byte stack staging.
    pub(super) fn emit_i64_rotate(
        &mut self,
        dest: &Value,
        is_left: bool,
        lhs: &Operand,
        rhs: &Operand,
    ) {
        if let Some(raw) = crate::backend::traits::get_const_i128_shift_amount(rhs) {
            let k = if is_left {
                raw & 63
            } else {
                (64 - (raw & 63)) & 63
            };
            self.emit_load_acc_pair(lhs);
            if k == 32 {
                self.state.emit("    xchgl %eax, %edx");
            } else if k > 0 && k < 32 {
                self.state.emit("    movl %edx, %ecx");
                emit!(self.state, "    shldl ${}, %eax, %edx", k);
                emit!(self.state, "    shldl ${}, %ecx, %eax", k);
            } else if k > 32 {
                let r = 64 - k;
                self.state.emit("    movl %eax, %ecx");
                emit!(self.state, "    shrdl ${}, %edx, %eax", r);
                emit!(self.state, "    shrdl ${}, %ecx, %edx", r);
            }
            self.emit_store_acc_pair(dest);
            self.state.reg_cache.invalidate_all();
            return;
        }
        let label_id = self.state.next_label_id();
        let noswap = format!(".Lrot64_noswap_{}", label_id);
        self.stage_i64_pair_and_ecx(lhs, rhs);
        self.state.emit("    testb $32, %cl");
        emit!(self.state, "    je {}", noswap);
        self.state.emit("    xchgl %eax, %edx");
        emit!(self.state, "{}:", noswap);
        self.state.emit("    pushl %edx");
        if is_left {
            self.state.emit("    shldl %cl, %eax, (%esp)");
            self.state.emit("    shldl %cl, %edx, %eax");
        } else {
            self.state.emit("    shrdl %cl, %eax, (%esp)");
            self.state.emit("    shrdl %cl, %edx, %eax");
        }
        self.state.emit("    popl %edx");
        self.emit_store_acc_pair(dest);
        self.state.reg_cache.invalidate_all();
    }

    fn try_emit_i64_shift_fast(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
    ) -> bool {
        if crate::backend::traits::get_const_i128_shift_amount(rhs).is_some() {
            return false;
        }
        let label_id = self.state.next_label_id();
        let done = format!(".Lshift64_fast_{}", label_id);
        self.stage_i64_pair_and_ecx(lhs, rhs);
        match op {
            IrBinOp::Shl => {
                self.state.emit("    shldl %cl, %eax, %edx");
                self.state.emit("    shll %cl, %eax");
                self.state.emit("    testb $32, %cl");
                emit!(self.state, "    je {}", done);
                self.state.emit("    movl %eax, %edx");
                self.state.emit("    xorl %eax, %eax");
            }
            IrBinOp::LShr => {
                self.state.emit("    shrdl %cl, %edx, %eax");
                self.state.emit("    shrl %cl, %edx");
                self.state.emit("    testb $32, %cl");
                emit!(self.state, "    je {}", done);
                self.state.emit("    movl %edx, %eax");
                self.state.emit("    xorl %edx, %edx");
            }
            IrBinOp::AShr => {
                self.state.emit("    shrdl %cl, %edx, %eax");
                self.state.emit("    sarl %cl, %edx");
                self.state.emit("    testb $32, %cl");
                emit!(self.state, "    je {}", done);
                self.state.emit("    movl %edx, %eax");
                self.state.emit("    sarl $31, %edx");
            }
            _ => return false,
        }
        emit!(self.state, "{}:", done);
        self.emit_store_acc_pair(dest);
        self.state.reg_cache.invalidate_all();
        true
    }

    pub(super) fn try_emit_i64_binop_fast(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
    ) -> bool {
        if std::env::var_os("CCC_NO_I64_FAST").is_some() {
            return false;
        }
        if matches!(op, IrBinOp::Shl | IrBinOp::LShr | IrBinOp::AShr) {
            return self.try_emit_i64_shift_fast(dest, op, lhs, rhs);
        }
        if !matches!(
            op,
            IrBinOp::Add | IrBinOp::Sub | IrBinOp::And | IrBinOp::Or | IrBinOp::Xor | IrBinOp::Mul
        ) {
            return false;
        }
        let Some((rlo, rhi)) = self.i64_rhs_ref(rhs) else {
            return false;
        };
        let rlo_imm = rlo.starts_with('$');
        let rhi_imm = rhi.starts_with('$');
        // Zero-extended RHS (a u8/u16/u32/ptr value widened to 64 bits): the
        // high half is provably zero at the IR level, regardless of what the
        // widening cast's slot machinery wrote there. This is the parser hot
        // shape `res = res * base + val`: the alo*bhi cross product vanishes
        // and the carry becomes an immediate 0 (GCC's imull/mull/addl/adcl
        // $0 chain).
        let rhs_zero_hi = rhi_imm && rhi == "$0"
            || matches!(rhs, Operand::Value(v) if self.zext_wide_values.contains(&v.0));
        // The mirror image, needed by the standalone multiply: a lhs whose high
        // word is provably zero (a zero-extending cast recorded in
        // `zext_wide_values`) makes the `ahi*blo` cross term exactly zero. The
        // whole `movl %edx,%ecx` / `imull …,%ecx` / `addl %ecx,%edx` staging
        // then vanishes, leaving one `mull` -- GCC's shape for `(u64)a * b`.
        // Sound for the same reason as the fused-chain case: nothing else
        // reads `%ecx` here, and `%edx` (the loaded high half) is dead for
        // this shape, so spending it on the low factor adds no live range.
        let lhs_zero_hi = matches!(lhs, Operand::Value(v) if self.zext_wide_values.contains(&v.0));

        match op {
            IrBinOp::Mul => {
                self.emit_load_acc_pair(lhs);
                if lhs_zero_hi && !rhs_zero_hi {
                    // ahi = 0: the cross term is exactly zero, so only the low
                    // 64 bits of alo*blo are wanted. `%edx` carried the loaded
                    // high half and is dead here, so it can hold the low factor
                    // for the implicit-operand `mull` -- no lifeline needed.
                    if !rlo_imm {
                        emit!(self.state, "    movl {}, %edx", rlo);
                        self.state.emit("    mull %edx"); // eax:edx = alo*blo
                    } else {
                        let blo = rlo.trim_start_matches('$');
                        emit!(self.state, "    movl ${}, %edx", blo);
                        self.state.emit("    mull %edx"); // eax:edx = alo*blo
                    }
                } else if lhs_zero_hi && rhs_zero_hi {
                    // Both high words are zero: the full 64-bit product is
                    // exactly alo*blo (32x32 -> 64), no cross term at all.
                    if !rlo_imm {
                        emit!(self.state, "    mull {}", rlo); // eax:edx = alo*blo
                    } else {
                        let blo = rlo.trim_start_matches('$');
                        emit!(self.state, "    movl ${}, %edx", blo);
                        self.state.emit("    mull %edx"); // eax:edx = alo*blo
                    }
                } else if rhs_zero_hi {
                    // bhi = 0: alo*bhi and its accumulation vanish.
                    if !rlo_imm {
                        self.state.emit("    movl %edx, %ecx");
                        emit!(self.state, "    imull {}, %ecx", rlo); // ahi*blo
                        emit!(self.state, "    mull {}", rlo); // eax:edx = alo*blo
                        self.state.emit("    addl %ecx, %edx");
                    } else {
                        let blo = rlo.trim_start_matches('$');
                        self.state.emit("    movl %edx, %ecx");
                        emit!(self.state, "    imull ${}, %ecx", blo); // ahi*blo
                        emit!(self.state, "    movl ${}, %edx", blo);
                        self.state.emit("    mull %edx"); // eax:edx = alo*blo
                        self.state.emit("    addl %ecx, %edx");
                    }
                } else if !rlo_imm {
                    // Memory RHS: every product reads its operand directly —
                    // no stack staging at all.
                    self.state.emit("    movl %edx, %ecx");
                    emit!(self.state, "    imull {}, %ecx", rlo); // ahi*blo
                    self.state.emit("    movl %eax, %edx");
                    emit!(self.state, "    imull {}, %edx", rhi); // alo*bhi
                    self.state.emit("    addl %edx, %ecx");
                    emit!(self.state, "    mull {}", rlo); // eax:edx = alo*blo
                    self.state.emit("    addl %ecx, %edx");
                } else {
                    // Constant RHS: `mull` has no immediate form, so the low
                    // factor stages through %edx after the cross terms.
                    let blo = rlo.trim_start_matches('$');
                    let bhi = rhi.trim_start_matches('$');
                    self.state.emit("    movl %edx, %ecx");
                    emit!(self.state, "    imull ${}, %ecx", blo); // ahi*blo
                    self.state.emit("    movl %eax, %edx");
                    emit!(self.state, "    imull ${}, %edx", bhi); // alo*bhi
                    self.state.emit("    addl %edx, %ecx");
                    emit!(self.state, "    movl ${}, %edx", blo);
                    self.state.emit("    mull %edx"); // eax:edx = alo*blo
                    self.state.emit("    addl %ecx, %edx");
                }
            }
            IrBinOp::Add | IrBinOp::Sub => {
                self.emit_load_acc_pair(lhs);
                let (mn, mn_carry) = if op == IrBinOp::Add {
                    ("addl", "adcl")
                } else {
                    ("subl", "sbbl")
                };
                emit!(self.state, "    {} {}, %eax", mn, rlo);
                if rhs_zero_hi {
                    // High half of the RHS is provably 0: carry with the
                    // 3-byte immediate form instead of a memory operand.
                    emit!(self.state, "    {} $0, %edx", mn_carry);
                } else {
                    emit!(self.state, "    {} {}, %edx", mn_carry, rhi);
                }
            }
            IrBinOp::And | IrBinOp::Or | IrBinOp::Xor => {
                self.emit_load_acc_pair(lhs);
                // Identity folding: x&0 / x|0 / x^0 = skip (zero-AND writes
                // zero, so emit `xorl reg,reg` for the 2-byte form); x&-1 /
                // x|-1 / x^-1 likewise reduce. A zero-extended VALUE RHS has
                // the same $0 high half by construction.
                let zero_lo = rlo_imm && rlo == "$0";
                let zero_hi = (rhi_imm && rhi == "$0") || rhs_zero_hi;
                let m1_lo = rlo_imm && rlo == "$-1";
                let m1_hi = rhi_imm && rhi == "$-1";
                if op == IrBinOp::And {
                    if zero_lo {
                        self.state.emit("    xorl %eax, %eax");
                    } else if !m1_lo {
                        emit!(self.state, "    andl {}, %eax", rlo);
                    }
                    if zero_hi {
                        self.state.emit("    xorl %edx, %edx");
                    } else if !m1_hi {
                        emit!(self.state, "    andl {}, %edx", rhi);
                    }
                } else if op == IrBinOp::Or {
                    if !zero_lo && !m1_lo {
                        emit!(self.state, "    orl {}, %eax", rlo);
                    } else if m1_lo {
                        self.state.emit("    movl $-1, %eax");
                    }
                    if !zero_hi && !m1_hi {
                        emit!(self.state, "    orl {}, %edx", rhi);
                    } else if m1_hi {
                        self.state.emit("    movl $-1, %edx");
                    }
                } else {
                    if !zero_lo {
                        emit!(self.state, "    xorl {}, %eax", rlo);
                    }
                    if !zero_hi {
                        emit!(self.state, "    xorl {}, %edx", rhi);
                    }
                }
            }
            _ => return false,
        }
        self.emit_store_acc_pair(dest);
        self.state.reg_cache.invalidate_all();
        true
    }

    /// i64 compare fast path (i686): LHS pair in %eax:%edx, RHS applied
    /// through immediates or memory. Eq/Ne collapse to the branchless
    /// xor-normalize-or-test sequence (5 instructions); ordered compares
    /// keep the hi-then-lo label shape but read the RHS directly.
    pub(super) fn try_emit_i64_cmp_fast(
        &mut self,
        dest: &Value,
        op: IrCmpOp,
        lhs: &Operand,
        rhs: &Operand,
    ) -> bool {
        if std::env::var_os("CCC_NO_I64_FAST").is_some() {
            return false;
        }
        let Some((rlo, rhi)) = self.i64_rhs_ref(rhs) else {
            return false;
        };
        match op {
            IrCmpOp::Eq | IrCmpOp::Ne => {
                self.emit_load_acc_pair(lhs);
                // Identity-fold zero XORs: `x ^ 0` is the archetypal
                // `res & mask != 0` gate's constant — emitting literal
                // `xorl $0, %reg` NOPs wasted 2 instructions per gate.
                // Skipping only the zero arms keeps every combination
                // sound: `orl %eax, %edx` folds whatever halves survive.
                if rlo != "$0" {
                    emit!(self.state, "    xorl {}, %eax", rlo);
                }
                if rhi != "$0" {
                    emit!(self.state, "    xorl {}, %edx", rhi);
                }
                self.state.emit("    orl %eax, %edx");
                let set = if op == IrCmpOp::Eq { "sete" } else { "setne" };
                emit!(self.state, "    {} %al", set);
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                true
            }
            IrCmpOp::Slt | IrCmpOp::Sle | IrCmpOp::Sgt | IrCmpOp::Sge => {
                // Two-word signed compare: when the high words differ they
                // decide in the signed domain; otherwise the low words
                // decide in the unsigned domain. The hi-decided branch keeps
                // the signed setcc, the equal-hi fallthrough takes the
                // unsigned low setcc — the classic i386 sequence, minus the
                // stack staging of the i128 form.
                let label_id = self.state.next_label_id();
                let label_hi = format!(".Li64hidec_{}", label_id);
                let label_done = format!(".Li64done_{}", label_id);
                self.emit_load_acc_pair(lhs);
                emit!(self.state, "    cmpl {}, %edx", rhi);
                emit!(self.state, "    jne {}", label_hi);
                emit!(self.state, "    cmpl {}, %eax", rlo);
                let low_set = match op {
                    IrCmpOp::Slt => "setb",
                    IrCmpOp::Sle => "setbe",
                    IrCmpOp::Sgt => "seta",
                    IrCmpOp::Sge => "setae",
                    _ => unreachable!("signed i64 low-word cmp: {:?}", op),
                };
                emit!(self.state, "    {} %al", low_set);
                emit!(self.state, "    jmp {}", label_done);
                emit!(self.state, "{}:", label_hi);
                let high_set = match op {
                    IrCmpOp::Slt | IrCmpOp::Sle => "setl",
                    IrCmpOp::Sgt | IrCmpOp::Sge => "setg",
                    _ => unreachable!("signed i64 high-word cmp: {:?}", op),
                };
                emit!(self.state, "    {} %al", high_set);
                emit!(self.state, "{}:", label_done);
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                true
            }
            IrCmpOp::Ult | IrCmpOp::Ule | IrCmpOp::Ugt | IrCmpOp::Uge => {
                let label_id = self.state.next_label_id();
                let label_hi = format!(".Li64u_{}", label_id);
                self.emit_load_acc_pair(lhs);
                emit!(self.state, "    cmpl {}, %edx", rhi);
                emit!(self.state, "    jne {}", label_hi);
                emit!(self.state, "    cmpl {}, %eax", rlo);
                emit!(self.state, "{}:", label_hi);
                // Unsigned: the SAME setcc serves both words (both compares
                // are in the unsigned domain), so the flags at the label
                // decide directly.
                let set = match op {
                    IrCmpOp::Ult => "setb",
                    IrCmpOp::Ule => "setbe",
                    IrCmpOp::Ugt => "seta",
                    IrCmpOp::Uge => "setae",
                    _ => unreachable!(),
                };
                emit!(self.state, "    {} %al", set);
                self.state.emit("    movzbl %al, %eax");
                self.state.reg_cache.invalidate_acc();
                self.store_eax_to(dest);
                true
            }
        }
    }

    pub(super) fn emit_sign_extend_acc_high_impl(&mut self) {
        self.state.emit("    cltd");
    }

    pub(super) fn emit_zero_acc_high_impl(&mut self) {
        self.state.emit("    xorl %edx, %edx");
    }

    fn pair_can_use_gpr_home(&self, value_id: u32) -> bool {
        !self.state.wide_values.contains(&value_id) || self.zext_wide_values.contains(&value_id)
    }

    pub(super) fn emit_load_acc_pair_impl(&mut self, op: &Operand) {
        match op {
            Operand::Value(v) => {
                // A single 32-bit home can only stand for a 64-bit value when
                // the high half is provably zero (`zext_wide_values`); every
                // other wide value is a slot pair or the `%eax:%edx` park.
                let is_wide = self.state.wide_values.contains(&v.0);
                let single_home = self.pair_can_use_gpr_home(v.0);
                let phys = self.reg_assignments.get(&v.0).copied();
                if let Some(phys) = phys.filter(|_| single_home) {
                    if phys.0 != 6 {
                        let reg = super::emit::phys_reg_name(phys);
                        emit!(self.state, "    movl %{}, %eax", reg);
                    }
                    self.state.emit("    xorl %edx, %edx");
                } else if let Some(slot) = self.state.get_slot(v.0) {
                    let sr0 = self.slot_ref(slot);
                    emit!(self.state, "    movl {}, %eax", sr0);
                    if is_wide {
                        let sr4 = self.slot_ref_offset(slot, 4);
                        emit!(self.state, "    movl {}, %edx", sr4);
                    } else {
                        self.state.emit("    xorl %edx, %edx");
                    }
                } else if single_home {
                    // Narrow no-home value: the accumulator cache parks it in
                    // `%eax`, so only the high half needs clearing.  A
                    // zero-extended wide value gets the same treatment -- its
                    // high half is zero by construction, wherever the low
                    // half is.
                    self.state.emit("    xorl %edx, %edx");
                }
                // Any other wide no-home value lives in the `%eax:%edx` park:
                // its producer left the pair there (`emit_copy_value`'s
                // slot-less branch, or `emit_store_acc_pair_impl`, which
                // stores nothing without a slot).  Clobbering `%edx` here
                // would drop the high half of the value being loaded.
            }
            Operand::Const(IrConst::Zero) => {
                self.state.emit("    xorl %eax, %eax");
                self.state.emit("    xorl %edx, %edx");
            }
            // Every constant with a high word of its own (a `_Decimal64`
            // BID pattern included: zero-extending its low half stored
            // 1.5DD as 0x...0000000f) loads both halves exactly.
            Operand::Const(c) => match super::emit::pair_const_bits(c) {
                Some(bits) => {
                    emit!(self.state, "    movl ${}, %eax", bits as u32 as i32);
                    emit!(self.state, "    movl ${}, %edx", (bits >> 32) as u32 as i32);
                }
                None => {
                    self.operand_to_eax(op);
                    self.state.emit("    xorl %edx, %edx");
                }
            },
        }
    }

    pub(super) fn emit_store_acc_pair_impl(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            let sr0 = self.slot_ref(slot);
            let sr4 = self.slot_ref_offset(slot, 4);
            emit!(self.state, "    movl %eax, {}", sr0);
            emit!(self.state, "    movl %edx, {}", sr4);
        }
    }

    pub(super) fn emit_store_pair_to_slot_impl(&mut self, slot: StackSlot) {
        let sr0 = self.slot_ref(slot);
        let sr4 = self.slot_ref_offset(slot, 4);
        emit!(self.state, "    movl %eax, {}", sr0);
        emit!(self.state, "    movl %edx, {}", sr4);
    }

    pub(super) fn emit_load_pair_from_slot_impl(&mut self, slot: StackSlot) {
        let sr0 = self.slot_ref(slot);
        let sr4 = self.slot_ref_offset(slot, 4);
        emit!(self.state, "    movl {}, %eax", sr0);
        emit!(self.state, "    movl {}, %edx", sr4);
    }

    pub(super) fn emit_save_acc_pair_impl(&mut self) {
        self.state.emit("    movl %eax, %esi");
        self.state.emit("    movl %edx, %edi");
    }

    pub(super) fn emit_store_pair_indirect_impl(&mut self) {
        self.state.emit("    movl %esi, (%ecx)");
        self.state.emit("    movl %edi, 4(%ecx)");
    }

    pub(super) fn emit_load_pair_indirect_impl(&mut self) {
        self.state.emit("    movl (%ecx), %eax");
        self.state.emit("    movl 4(%ecx), %edx");
    }

    pub(super) fn emit_i128_neg_impl(&mut self) {
        self.state.emit("    notl %eax");
        self.state.emit("    notl %edx");
        self.state.emit("    addl $1, %eax");
        self.state.emit("    adcl $0, %edx");
    }

    pub(super) fn emit_i128_not_impl(&mut self) {
        self.state.emit("    notl %eax");
        self.state.emit("    notl %edx");
    }

    pub(super) fn emit_i128_to_float_call_impl(
        &mut self,
        _src: &Operand,
        _from_signed: bool,
        to_ty: IrType,
    ) {
        // C has no 128-bit integer types on i686 (the frontend rejects
        // __int128, as GCC does), and lowering converts the 128-bit
        // _Float128/_Decimal128 carriers through soft-float and libbid
        // helpers, never with an IR integer-to-float cast. libgcc has no
        // i386 __floattidf to call, and the former x87 sequence converted
        // only the low 64 bits and returned a double's low dword: fail
        // loudly instead of miscompiling if a lowering bug ever emits one.
        i128_lowering_invariant(format_args!(
            "a 128-bit integer to {to_ty:?} conversion has no lowering"
        ));
    }

    pub(super) fn emit_float_to_i128_call_impl(
        &mut self,
        src: &Operand,
        _to_signed: bool,
        from_ty: IrType,
    ) {
        // Float -> i128 truncation (result low 64 bits in edx:eax; the
        // caller widens). F32 sources travel in a GP register (4 bytes,
        // flds); F64 sources are 8 bytes and MUST be loaded with fldl -
        // the historical flds path read only half the double and produced
        // garbage (GLM audit BUG-3). Unsigned sources beyond i64 range
        // still saturate per the 64-bit truncating store; the i686 frontend rejects
        // __int128 so this path is only reachable from internal IR.
        if from_ty == IrType::F64 {
            self.state.emit("    subl $8, %esp");
            match src {
                Operand::Const(c) => {
                    let bits = match c {
                        IrConst::F64(f) => f.to_bits(),
                        IrConst::F32(f) => (*f as f64).to_bits(),
                        _ => 0,
                    };
                    self.state
                        .emit(&format!("    movl ${}, (%esp)", bits as u32));
                    self.state
                        .emit(&format!("    movl ${}, 4(%esp)", (bits >> 32) as u32));
                }
                _ => {
                    // 64-bit value pair: low half -> eax, high half -> edx
                    self.emit_load_acc_pair(src);
                    self.state.emit("    movl %eax, (%esp)");
                    self.state.emit("    movl %edx, 4(%esp)");
                }
            }
            self.state.emit("    fldl (%esp)");
            self.emit_x87_truncating_store('q');
            self.state.emit("    movl (%esp), %eax");
            self.state.emit("    movl 4(%esp), %edx");
            self.state.emit("    addl $8, %esp");
        } else {
            self.operand_to_eax(src);
            self.state.emit("    subl $8, %esp");
            self.state.emit("    movl %eax, (%esp)");
            self.state.emit("    flds (%esp)");
            self.emit_x87_truncating_store('q');
            self.state.emit("    movl (%esp), %eax");
            self.state.emit("    movl 4(%esp), %edx");
            self.state.emit("    addl $8, %esp");
        }
    }

    pub(super) fn emit_i128_prep_binop_impl(&mut self, lhs: &Operand, rhs: &Operand) {
        self.emit_load_acc_pair(rhs);
        self.state.emit("    pushl %edx");
        self.esp_adjust += 4;
        self.state.emit("    pushl %eax");
        self.esp_adjust += 4;
        self.emit_load_acc_pair(lhs);
    }

    pub(super) fn emit_i128_prep_shift_lhs_impl(&mut self, lhs: &Operand) {
        self.emit_load_acc_pair(lhs);
    }

    pub(super) fn emit_i128_add_impl(&mut self) {
        self.state.emit("    addl (%esp), %eax");
        self.state.emit("    adcl 4(%esp), %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_sub_impl(&mut self) {
        self.state.emit("    subl (%esp), %eax");
        self.state.emit("    sbbl 4(%esp), %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_mul_impl(&mut self) {
        self.state.emit("    movl %edx, %ecx");
        self.state.emit("    imull (%esp), %ecx");
        self.state.emit("    movl %eax, %edx");
        self.state.emit("    imull 4(%esp), %edx");
        self.state.emit("    addl %edx, %ecx");
        self.state.emit("    mull (%esp)");
        self.state.emit("    addl %ecx, %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_and_impl(&mut self) {
        self.state.emit("    andl (%esp), %eax");
        self.state.emit("    andl 4(%esp), %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_or_impl(&mut self) {
        self.state.emit("    orl (%esp), %eax");
        self.state.emit("    orl 4(%esp), %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_xor_impl(&mut self) {
        self.state.emit("    xorl (%esp), %eax");
        self.state.emit("    xorl 4(%esp), %edx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_shl_impl(&mut self) {
        let label_id = self.state.next_label_id();
        let done_label = format!(".Lshl64_done_{}", label_id);
        self.state.emit("    movl (%esp), %ecx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
        self.state.emit("    shldl %cl, %eax, %edx");
        self.state.emit("    shll %cl, %eax");
        self.state.emit("    testb $32, %cl");
        emit!(self.state, "    je {}", done_label);
        self.state.emit("    movl %eax, %edx");
        self.state.emit("    xorl %eax, %eax");
        emit!(self.state, "{}:", done_label);
    }

    pub(super) fn emit_i128_lshr_impl(&mut self) {
        let label_id = self.state.next_label_id();
        let done_label = format!(".Llshr64_done_{}", label_id);
        self.state.emit("    movl (%esp), %ecx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
        self.state.emit("    shrdl %cl, %edx, %eax");
        self.state.emit("    shrl %cl, %edx");
        self.state.emit("    testb $32, %cl");
        emit!(self.state, "    je {}", done_label);
        self.state.emit("    movl %edx, %eax");
        self.state.emit("    xorl %edx, %edx");
        emit!(self.state, "{}:", done_label);
    }

    pub(super) fn emit_i128_ashr_impl(&mut self) {
        let label_id = self.state.next_label_id();
        let done_label = format!(".Lashr64_done_{}", label_id);
        self.state.emit("    movl (%esp), %ecx");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
        self.state.emit("    shrdl %cl, %edx, %eax");
        self.state.emit("    sarl %cl, %edx");
        self.state.emit("    testb $32, %cl");
        emit!(self.state, "    je {}", done_label);
        self.state.emit("    movl %edx, %eax");
        self.state.emit("    sarl $31, %edx");
        emit!(self.state, "{}:", done_label);
    }

    pub(super) fn emit_i128_divrem_call_impl(
        &mut self,
        func_name: &str,
        lhs: &Operand,
        rhs: &Operand,
    ) {
        // The shared lowering names the libgcc double-word helpers; i686
        // calls lccc's own private, hidden copies (emit.rs, "64-bit
        // division runtime stubs"), which bind locally: no PLT in PIC.
        let di_func = match func_name {
            "__divti3" => "__lccc_divdi3",
            "__udivti3" => "__lccc_udivdi3",
            "__modti3" => "__lccc_moddi3",
            "__umodti3" => "__lccc_umoddi3",
            other => unreachable!("i686: no double-word helper for {other}"),
        };

        self.state.needs_divdi3_helpers = true;

        self.emit_load_acc_pair(rhs);
        self.state.emit("    pushl %edx");
        self.esp_adjust += 4;
        self.state.emit("    pushl %eax");
        self.esp_adjust += 4;
        self.emit_load_acc_pair(lhs);
        self.state.emit("    pushl %edx");
        self.state.emit("    pushl %eax");
        emit!(self.state, "    call {}", di_func);
        self.state.emit("    addl $16, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_store_result_impl(&mut self, dest: &Value) {
        self.emit_store_acc_pair(dest);
    }

    pub(super) fn emit_i128_shl_const_impl(&mut self, amount: u32) {
        if amount == 0 {
            return;
        }
        if amount >= 64 {
            self.state.emit("    xorl %eax, %eax");
            self.state.emit("    xorl %edx, %edx");
        } else if amount >= 32 {
            self.state.emit("    movl %eax, %edx");
            self.state.emit("    xorl %eax, %eax");
            if amount > 32 {
                emit!(self.state, "    shll ${}, %edx", amount - 32);
            }
        } else {
            emit!(self.state, "    shldl ${}, %eax, %edx", amount);
            emit!(self.state, "    shll ${}, %eax", amount);
        }
    }

    pub(super) fn emit_i128_lshr_const_impl(&mut self, amount: u32) {
        if amount == 0 {
            return;
        }
        if amount >= 64 {
            self.state.emit("    xorl %eax, %eax");
            self.state.emit("    xorl %edx, %edx");
        } else if amount >= 32 {
            self.state.emit("    movl %edx, %eax");
            self.state.emit("    xorl %edx, %edx");
            if amount > 32 {
                emit!(self.state, "    shrl ${}, %eax", amount - 32);
            }
        } else {
            emit!(self.state, "    shrdl ${}, %edx, %eax", amount);
            emit!(self.state, "    shrl ${}, %edx", amount);
        }
    }

    pub(super) fn emit_i128_ashr_const_impl(&mut self, amount: u32) {
        if amount == 0 {
            return;
        }
        if amount >= 64 {
            self.state.emit("    sarl $31, %edx");
            self.state.emit("    movl %edx, %eax");
        } else if amount >= 32 {
            self.state.emit("    movl %edx, %eax");
            self.state.emit("    sarl $31, %edx");
            if amount > 32 {
                emit!(self.state, "    sarl ${}, %eax", amount - 32);
            }
        } else {
            emit!(self.state, "    shrdl ${}, %edx, %eax", amount);
            emit!(self.state, "    sarl ${}, %edx", amount);
        }
    }

    /// Eq/Ne of two 16-byte I128/U128 values. C has no 128-bit integers on
    /// i686, so these are the _Float128/_Decimal128 carriers (bit-pattern
    /// tests); the 64-bit register-pair family compared only their low 8
    /// bytes. All four dwords are compared: OR of the dword XORs, then
    /// ZF. Ordered predicates (no C source today) use the exact 128-bit
    /// subtraction chain of `emit_i128_ordered_cmp`.
    pub(super) fn emit_i128_carrier_cmp(
        &mut self,
        dest: &Value,
        op: IrCmpOp,
        lhs: &Operand,
        rhs: &Operand,
    ) {
        // Ordered predicates as a less-than (operands swapped for > and
        // <=) or its negation: (first, second, setcc).
        let (a, b, set) = match op {
            IrCmpOp::Eq => (lhs, rhs, "sete"),
            IrCmpOp::Ne => (lhs, rhs, "setne"),
            IrCmpOp::Ult => (lhs, rhs, "setb"),
            IrCmpOp::Uge => (lhs, rhs, "setae"),
            IrCmpOp::Ugt => (rhs, lhs, "setb"),
            IrCmpOp::Ule => (rhs, lhs, "setae"),
            IrCmpOp::Slt => (lhs, rhs, "setl"),
            IrCmpOp::Sge => (lhs, rhs, "setge"),
            IrCmpOp::Sgt => (rhs, lhs, "setl"),
            IrCmpOp::Sle => (rhs, lhs, "setge"),
        };
        if !matches!(op, IrCmpOp::Eq | IrCmpOp::Ne) {
            self.emit_i128_ordered_cmp(dest, a, b, set);
            return;
        }
        for k in 0..4 {
            let acc = if k == 0 { "edx" } else { "eax" };
            self.emit_load_i128_dword(lhs, k, acc);
            self.emit_load_i128_dword(rhs, k, "ecx");
            emit!(self.state, "    xorl %ecx, %{}", acc);
            if k > 0 {
                self.state.emit("    orl %eax, %edx");
            }
        }
        emit!(self.state, "    {} %al", set);
        self.state.emit("    movzbl %al, %eax");
        self.state.reg_cache.invalidate_all();
        self.store_eax_to(dest);
    }

    /// `a - b` over all 128 bits: `cmpl` on dword 0, `sbbl` up the chain.
    /// The final flags are those of the full subtraction, so CF is the
    /// unsigned borrow (a < b) and SF != OF the signed a < b. The loads
    /// between the flag writers are `movl` only (flags untouched); the
    /// peephole's `movl $0` -> `xorl` rewrite checks flag liveness.
    fn emit_i128_ordered_cmp(&mut self, dest: &Value, a: &Operand, b: &Operand, set: &str) {
        for k in 0..4 {
            self.emit_load_i128_dword(a, k, "eax");
            self.emit_load_i128_dword(b, k, "ecx");
            let op = if k == 0 { "cmpl" } else { "sbbl" };
            emit!(self.state, "    {} %ecx, %eax", op);
        }
        emit!(self.state, "    {} %al", set);
        self.state.emit("    movzbl %al, %eax");
        self.state.reg_cache.invalidate_all();
        self.store_eax_to(dest);
    }

    /// Load dword `k` (0 = least significant) of a 16-byte operand: a
    /// stack-slot value or a constant's 16-byte image (integers
    /// sign-extended; see `carrier_image`).
    fn emit_load_i128_dword(&mut self, op: &Operand, k: i64, reg: &str) {
        match op {
            Operand::Value(v) => {
                let Some(slot) = self.state.get_slot(v.0) else {
                    i128_lowering_invariant(format_args!("128-bit value {v:?} has no stack slot"));
                };
                let sr = self.slot_ref_offset(slot, 4 * k);
                emit!(self.state, "    movl {}, %{}", sr, reg);
            }
            Operand::Const(c) => {
                let word = (carrier_image(c) >> (32 * k)) as u32;
                emit!(self.state, "    movl ${}, %{}", word as i32, reg);
            }
        }
    }

    pub(super) fn emit_i128_cmp_eq_impl(&mut self, is_ne: bool) {
        self.state.emit("    cmpl (%esp), %eax");
        self.state.emit("    sete %al");
        self.state.emit("    cmpl 4(%esp), %edx");
        self.state.emit("    sete %cl");
        self.state.emit("    andb %cl, %al");
        if is_ne {
            self.state.emit("    xorb $1, %al");
        }
        self.state.emit("    movzbl %al, %eax");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_cmp_ordered_impl(&mut self, op: IrCmpOp) {
        let is_signed = matches!(
            op,
            IrCmpOp::Slt | IrCmpOp::Sle | IrCmpOp::Sgt | IrCmpOp::Sge
        );

        if is_signed {
            let label_id = self.state.next_label_id();
            let label_hi_decided = format!(".Li128_hidec_{}", label_id);
            let label_done = format!(".Li128_done_{}", label_id);

            self.state.emit("    cmpl 4(%esp), %edx");
            emit!(self.state, "    jne {}", label_hi_decided);

            self.state.emit("    cmpl (%esp), %eax");
            let low_set = match op {
                IrCmpOp::Slt => "setb",
                IrCmpOp::Sle => "setbe",
                IrCmpOp::Sgt => "seta",
                IrCmpOp::Sge => "setae",
                _ => unreachable!("signed i64 low-word cmp got non-signed op: {:?}", op),
            };
            emit!(self.state, "    {} %al", low_set);
            emit!(self.state, "    jmp {}", label_done);

            emit!(self.state, "{}:", label_hi_decided);
            let high_set = match op {
                IrCmpOp::Slt => "setl",
                IrCmpOp::Sle => "setl",
                IrCmpOp::Sgt => "setg",
                IrCmpOp::Sge => "setg",
                _ => unreachable!("signed i64 high-word cmp got non-signed op: {:?}", op),
            };
            emit!(self.state, "    {} %al", high_set);

            emit!(self.state, "{}:", label_done);
        } else {
            let label_id = self.state.next_label_id();
            let high_decided = format!(".Li128_high_{}", label_id);

            self.state.emit("    cmpl 4(%esp), %edx");
            emit!(self.state, "    jne {}", high_decided);
            self.state.emit("    cmpl (%esp), %eax");
            emit!(self.state, "{}:", high_decided);

            let set_instr = match op {
                IrCmpOp::Ult => "setb",
                IrCmpOp::Ule => "setbe",
                IrCmpOp::Ugt => "seta",
                IrCmpOp::Uge => "setae",
                _ => unreachable!("unsigned i64 cmp got non-unsigned op: {:?}", op),
            };
            emit!(self.state, "    {} %al", set_instr);
        }
        self.state.emit("    movzbl %al, %eax");
        self.state.emit("    addl $8, %esp");
        self.esp_adjust -= 8;
    }

    pub(super) fn emit_i128_cmp_store_result_impl(&mut self, dest: &Value) {
        self.state.reg_cache.invalidate_acc();
        self.store_eax_to(dest);
    }

    /// 128-bit container copy (the i686 `emit_copy_i128` override).
    ///
    /// The trait default stages through the accumulator (`emit_load_operand`
    /// + `emit_store_result`) and therefore moved only the low 4 bytes of a
    /// 16-byte payload — every `_Float128`/`_Decimal128`/gp-view copy lost
    /// its upper 12 bytes (f128_softfloat).  The x86-64 backend overrides
    /// this with its rax:rdx pair move; the i686 equivalent is the 4-dword
    /// %eax shuttle between the two 16-byte slots, with immediate stores for
    /// container constants.  `generate_copy` marks the dest in `i128_values`
    /// before this runs, so all later copy/store/load paths see a full
    /// 128-bit carrier.
    pub(super) fn emit_copy_i128_impl(&mut self, dest: &Value, src: &Operand) {
        // Constant container: four immediate stores into the dest slot.
        if let Operand::Const(c @ (IrConst::I128(_) | IrConst::Zero)) = src {
            if let Some(dslot) = self.state.get_slot(dest.0) {
                let words: [u32; 4] = match c {
                    IrConst::I128(v) => {
                        let b = v.to_le_bytes();
                        [
                            u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                            u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                            u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                            u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
                        ]
                    }
                    _ => [0; 4],
                };
                for (k, w) in words.iter().enumerate() {
                    let dsr = self.slot_ref_offset(dslot, (4 * k) as i64);
                    emit!(self.state, "    movl ${}, {}", w, dsr);
                }
                self.state.reg_cache.invalidate_acc();
                return;
            }
        }
        // Slot-to-slot: 4-dword %eax shuttle.
        if let Operand::Value(sv) = src {
            if let (Some(dslot), Some(sslot)) =
                (self.state.get_slot(dest.0), self.state.get_slot(sv.0))
            {
                for k in 0..4i64 {
                    let ssr = self.slot_ref_offset(sslot, 4 * k);
                    let dsr = self.slot_ref_offset(dslot, 4 * k);
                    emit!(self.state, "    movl {}, %eax", ssr);
                    emit!(self.state, "    movl %eax, {}", dsr);
                }
                self.state.reg_cache.invalidate_acc();
                return;
            }
        }
        // Shapes without two 16-byte slots (should not occur for marked
        // i128 values): keep the trait-default staging rather than emitting
        // nothing.
        self.emit_load_operand(src);
        self.emit_store_result(dest);
    }
}

/// The 16-byte image of a constant used as an I128/U128 carrier operand:
/// integers sign-extend (an `I64(-2)` compare operand is all-ones above
/// bit 63, as before); F32/F64/D32/D64 bit patterns zero-extend; a long
/// double is its IEEE binary128 bytes (the i686 `_Float128` carrier).
fn carrier_image(c: &IrConst) -> i128 {
    match *c {
        IrConst::F32(v) => i128::from(v.to_bits()),
        IrConst::F64(v) => i128::from(v.to_bits()),
        IrConst::D32(v) => i128::from(v),
        IrConst::D64(v) => i128::from(v),
        IrConst::LongDouble(_, bytes) => i128::from_le_bytes(bytes),
        IrConst::I8(v) => i128::from(v),
        IrConst::I16(v) => i128::from(v),
        IrConst::I32(v) => i128::from(v),
        IrConst::I64(v) => i128::from(v),
        IrConst::I128(v) => v,
        IrConst::Zero => 0,
    }
}

#[cfg(test)]
mod carrier_cmp_tests {
    use super::*;

    fn emit_cmp(op: IrCmpOp, rhs: Operand) -> (I686Codegen, String) {
        let mut cg = I686Codegen::new();
        cg.state.value_locations.insert(1, StackSlot(-32));
        cg.state.value_locations.insert(2, StackSlot(-48));
        cg.emit_i128_carrier_cmp(&Value(2), op, &Operand::Value(Value(1)), &rhs);
        let asm = cg.state.out.buf.clone();
        (cg, asm)
    }

    /// A 16-byte carrier compare reads every dword of both operands: the
    /// register-pair family read only the low 8 bytes, so -0.0Q (sign in
    /// dword 3) and 2.75Q (low 8 bytes zero) both compared equal to zero.
    #[test]
    fn eq_and_ne_compare_all_four_dwords() {
        for (op, set) in [(IrCmpOp::Eq, "sete %al"), (IrCmpOp::Ne, "setne %al")] {
            let rhs = Operand::Const(IrConst::I128((-1i128 << 64) | 5));
            let (cg, asm) = emit_cmp(op, rhs);
            for k in 0..4 {
                let lhs_word = format!("movl {}, %", cg.slot_ref_offset(StackSlot(-32), 4 * k));
                assert!(asm.contains(&lhs_word), "dword {k} of the value:\n{asm}");
            }
            // Constant dwords, least significant first: 5, 0, -1, -1.
            for imm in ["movl $5, %ecx", "movl $0, %ecx", "movl $-1, %ecx"] {
                assert!(asm.contains(imm), "{imm}:\n{asm}");
            }
            assert_eq!(asm.matches("xorl %ecx, %").count(), 4, "{asm}");
            assert_eq!(asm.matches("orl %eax, %edx").count(), 3, "{asm}");
            assert!(asm.contains(set), "{asm}");
        }
    }

    /// An I64 constant operand is sign-extended to 128 bits.
    #[test]
    fn i64_constant_operand_is_sign_extended() {
        let (_, asm) = emit_cmp(IrCmpOp::Eq, Operand::Const(IrConst::I64(-2)));
        assert_eq!(asm.matches("movl $-2, %ecx").count(), 1, "{asm}");
        assert_eq!(asm.matches("movl $-1, %ecx").count(), 3, "{asm}");
    }

    /// Ordered predicates: one 128-bit subtraction chain (cmpl + 3 sbbl,
    /// least significant dword first), operands swapped for > and <=.
    #[test]
    fn ordered_comparisons_subtract_all_four_dwords() {
        let cases = [
            (IrCmpOp::Ult, "setb", false),
            (IrCmpOp::Uge, "setae", false),
            (IrCmpOp::Ugt, "setb", true),
            (IrCmpOp::Ule, "setae", true),
            (IrCmpOp::Slt, "setl", false),
            (IrCmpOp::Sge, "setge", false),
            (IrCmpOp::Sgt, "setl", true),
            (IrCmpOp::Sle, "setge", true),
        ];
        for (op, set, swapped) in cases {
            let (cg, asm) = emit_cmp(op, Operand::Const(IrConst::I128(7)));
            assert_eq!(asm.matches("cmpl %ecx, %eax").count(), 1, "{op:?}:\n{asm}");
            assert_eq!(asm.matches("sbbl %ecx, %eax").count(), 3, "{op:?}:\n{asm}");
            assert!(asm.contains(&format!("{set} %al")), "{op:?}:\n{asm}");
            // The value operand's dword 0 goes to %eax unless swapped.
            let dw0 = cg.slot_ref_offset(StackSlot(-32), 0);
            let reg = if swapped { "ecx" } else { "eax" };
            assert!(
                asm.contains(&format!("movl {dw0}, %{reg}")),
                "{op:?}:\n{asm}"
            );
            // The cmpl precedes every sbbl (least significant dword first).
            let c = asm.find("cmpl %ecx, %eax").unwrap_or(usize::MAX);
            let s = asm.find("sbbl %ecx, %eax").unwrap_or(0);
            assert!(c < s, "{op:?}:\n{asm}");
        }
    }

    #[test]
    fn carrier_image_is_total_and_exact() {
        assert_eq!(carrier_image(&IrConst::I64(-2)), -2);
        assert_eq!(
            carrier_image(&IrConst::D64(0x31C0_0000_0000_0000)),
            0x31C0_0000_0000_0000
        );
        assert_eq!(
            carrier_image(&IrConst::F64(1.0)),
            i128::from(1.0f64.to_bits())
        );
        let mut b = [0u8; 16];
        b[15] = 0x80;
        assert_eq!(carrier_image(&IrConst::LongDouble(-0.0, b)), i128::MIN);
        assert_eq!(carrier_image(&IrConst::Zero), 0);
    }
}

#[cfg(test)]
mod acc_pair_load_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;

    fn lines(cg: &I686Codegen) -> Vec<String> {
        cg.state
            .out
            .buf
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// A wide value with neither a slot nor a home is the `%eax:%edx` park:
    /// its producer left the pair there and the loader is the consumer, so it
    /// must emit nothing.  Zeroing `%edx` here (the pre-fix behavior) loaded
    /// the low half only and silently truncated every such temporary.
    #[test]
    fn a_parked_wide_value_keeps_both_halves() {
        let mut cg = I686Codegen::new();
        cg.state.wide_values.insert(7);
        cg.emit_load_acc_pair(&Operand::Value(Value(7)));
        assert_eq!(lines(&cg), Vec::<String>::new());
    }

    /// The narrow counterpart is parked in `%eax` alone, so the loader clears
    /// the high half and nothing else.
    #[test]
    fn a_parked_narrow_value_zeroes_only_the_high_half() {
        let mut cg = I686Codegen::new();
        cg.emit_load_acc_pair(&Operand::Value(Value(7)));
        assert_eq!(lines(&cg), ["xorl %edx, %edx"]);
    }

    /// A zero-extended wide temporary has a provably zero high half, so the
    /// loader may clear `%edx` without trusting the park.
    #[test]
    fn a_parked_zero_extended_wide_value_zeroes_the_high_half() {
        let mut cg = I686Codegen::new();
        cg.state.wide_values.insert(7);
        cg.zext_wide_values.insert(7);
        cg.emit_load_acc_pair(&Operand::Value(Value(7)));
        assert_eq!(lines(&cg), ["xorl %edx, %edx"]);
    }

    /// A register-homed narrow value is loaded from its home; an `%eax` home
    /// needs no move.
    #[test]
    fn a_homed_narrow_value_loads_from_its_home() {
        for (home, expected) in [
            (0u8, vec!["movl %ebx, %eax", "xorl %edx, %edx"]),
            (6u8, vec!["xorl %edx, %edx"]),
        ] {
            let mut cg = I686Codegen::new();
            cg.reg_assignments.insert(7, PhysReg(home));
            cg.emit_load_acc_pair(&Operand::Value(Value(7)));
            assert_eq!(lines(&cg), expected, "home {home}");
        }
    }

    /// A slotted wide value reads both halves of its 8-byte slot; a slotted
    /// narrow value reads the low half and clears `%edx`.
    #[test]
    fn a_slotted_value_reads_the_halves_its_width_has() {
        let mut cg = I686Codegen::new();
        cg.state.value_locations.insert(7, StackSlot(-32));
        cg.state.wide_values.insert(7);
        cg.state.value_locations.insert(8, StackSlot(-40));
        cg.emit_load_acc_pair(&Operand::Value(Value(7)));
        cg.emit_load_acc_pair(&Operand::Value(Value(8)));
        let lo = cg.slot_ref(StackSlot(-32));
        let hi = cg.slot_ref_offset(StackSlot(-32), 4);
        let narrow = cg.slot_ref(StackSlot(-40));
        assert_eq!(
            lines(&cg),
            [
                format!("movl {lo}, %eax"),
                format!("movl {hi}, %edx"),
                format!("movl {narrow}, %eax"),
                "xorl %edx, %edx".to_string(),
            ]
        );
    }

    #[test]
    fn pair_shift_staging_respects_zero_extended_register_homes() {
        // The pair loader accepts a single GPR for both narrow values and
        // proven-zero-extended wide values. Staging must honor the same home
        // priority, especially when ECX and EDX exchange lhs/count roles.
        let names = ["%ebx", "%esi", "%edi", "%ebp", "%ecx", "%edx", "%eax"];
        let initial = [0x7654_3210u32, 17, 31, 63, 0x8000_0001, 7, 0xffff_ffff];
        for lhs_home in 0..7 {
            for rhs_home in 0..7 {
                for wide_lhs in [false, true] {
                    for wide_rhs in [false, true] {
                        let mut cg = I686Codegen::new();
                        cg.reg_assignments.insert(7, PhysReg(lhs_home as u8));
                        cg.reg_assignments.insert(8, PhysReg(rhs_home as u8));
                        for (id, wide) in [(7, wide_lhs), (8, wide_rhs)] {
                            if wide {
                                cg.state.wide_values.insert(id);
                                cg.zext_wide_values.insert(id);
                            }
                        }
                        cg.stage_i64_pair_and_ecx(
                            &Operand::Value(Value(7)),
                            &Operand::Value(Value(8)),
                        );
                        let emitted = lines(&cg);
                        let mut values = initial;
                        for line in &emitted {
                            let (mnemonic, rest) = line.split_once(' ').unwrap();
                            let (src, dst) = rest.split_once(',').unwrap();
                            let s = names.iter().position(|&r| r == src.trim()).unwrap();
                            let d = names.iter().position(|&r| r == dst.trim()).unwrap();
                            values[d] = match mnemonic {
                                "movl" => values[s],
                                "xorl" if s == d => 0,
                                _ => panic!("unexpected staging instruction: {line}"),
                            };
                        }
                        assert_eq!(
                            (values[6], values[5], values[4]),
                            (initial[lhs_home], 0, initial[rhs_home]),
                            "lhs={lhs_home}/wide={wide_lhs}, rhs={rhs_home}/wide={wide_rhs}: {emitted:?}"
                        );
                    }
                }
            }
        }
    }

    /// A constant keeps loading both halves exactly.
    #[test]
    fn a_pair_constant_loads_both_halves() {
        let mut cg = I686Codegen::new();
        cg.emit_load_acc_pair(&Operand::Const(IrConst::I64(0x1_0000_0005)));
        assert_eq!(lines(&cg), ["movl $5, %eax", "movl $1, %edx"]);
    }
}
