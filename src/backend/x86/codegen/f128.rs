//! x86-64 F128 (long double) operations via x87 FPU.
//!
//! Functions for loading/storing F128 values, converting between x87 80-bit
//! extended precision and other types, and emitting x86-specific cast instructions.

use super::emit::X86Codegen;
use crate::backend::cast::{CastKind, classify_cast};
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::ir::reexports::{IrConst, Operand, Value};

impl X86Codegen {
    /// Prepare %rcx to point at a SlotAddr, applying the given byte offset.
    /// After this call, Direct addresses are accessed as `(rbp_offset)(%rbp)`,
    /// while OverAligned/Indirect addresses are in %rcx (with offset applied).
    /// Returns the rbp-relative offset for Direct slots, or None if %rcx holds the address.
    pub(super) fn emit_f128_resolve_addr(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        ptr_id: u32,
        offset: i64,
    ) -> Option<i64> {
        use crate::backend::state::SlotAddr;
        match addr {
            SlotAddr::Direct(slot) => Some(slot.0 + offset),
            SlotAddr::OverAligned(slot, id) => {
                self.emit_alloca_aligned_addr(*slot, *id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                None
            }
            SlotAddr::Indirect(slot) => {
                self.emit_load_ptr_from_slot(*slot, ptr_id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                None
            }
            SlotAddr::Reg(reg) => {
                self.emit_reg_to_addr(*reg);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                None
            }
        }
    }

    /// Emit `fldt` from a resolved address (loading x87 80-bit to ST0).
    pub(super) fn emit_f128_fldt(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        ptr_id: u32,
        offset: i64,
    ) {
        match self.emit_f128_resolve_addr(addr, ptr_id, offset) {
            Some(rbp_off) => {
                let sr = self.slot_ref(rbp_off);
                self.state.emit_fmt(format_args!("    fldt {}", sr));
            }
            None => self.state.emit("    fldt (%rcx)"),
        }
    }

    /// Emit `fstpt` to a resolved address (storing x87 ST0 as 80-bit).
    pub(super) fn emit_f128_fstpt(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        ptr_id: u32,
        offset: i64,
    ) {
        match self.emit_f128_resolve_addr(addr, ptr_id, offset) {
            Some(rbp_off) => {
                let sr = self.slot_ref(rbp_off);
                self.state.emit_fmt(format_args!("    fstpt {}", sr));
            }
            None => self.state.emit("    fstpt (%rcx)"),
        }
    }

    /// Store raw x87 LongDouble bytes (10 bytes as lo:u64 + hi:u64) to a resolved address.
    pub(super) fn emit_f128_store_raw_bytes(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        ptr_id: u32,
        offset: i64,
        lo: u64,
        hi: u64,
    ) {
        use crate::backend::state::SlotAddr;
        match addr {
            SlotAddr::Direct(slot) => {
                let rbp_off = slot.0 + offset;
                self.state
                    .out
                    .emit_instr_imm_reg("    movabsq", lo as i64, "rax");
                self.state
                    .out
                    .emit_instr_reg_rbp("    movq", "rax", rbp_off);
                if hi != 0 {
                    self.state
                        .out
                        .emit_instr_imm_reg("    movq", hi as i64, "rax");
                } else {
                    self.state.emit("    xorl %eax, %eax");
                }
                self.state
                    .out
                    .emit_instr_reg_rbp("    movq", "rax", rbp_off + 8);
            }
            SlotAddr::OverAligned(slot, id) => {
                self.emit_alloca_aligned_addr(*slot, *id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state
                    .out
                    .emit_instr_imm_reg("    movabsq", lo as i64, "rax");
                self.state.emit("    movq %rax, (%rcx)");
                if hi != 0 {
                    self.state
                        .out
                        .emit_instr_imm_reg("    movq", hi as i64, "rax");
                } else {
                    self.state.emit("    xorl %eax, %eax");
                }
                self.state.emit("    movq %rax, 8(%rcx)");
            }
            SlotAddr::Indirect(slot) => {
                self.emit_load_ptr_from_slot(*slot, ptr_id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state
                    .out
                    .emit_instr_imm_reg("    movabsq", lo as i64, "rax");
                self.state.emit("    movq %rax, (%rcx)");
                if hi != 0 {
                    self.state
                        .out
                        .emit_instr_imm_reg("    movq", hi as i64, "rax");
                } else {
                    self.state.emit("    xorl %eax, %eax");
                }
                self.state.emit("    movq %rax, 8(%rcx)");
            }
            SlotAddr::Reg(reg) => {
                self.emit_reg_to_addr(*reg);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state
                    .out
                    .emit_instr_imm_reg("    movabsq", lo as i64, "rax");
                self.state.emit("    movq %rax, (%rcx)");
                if hi != 0 {
                    self.state
                        .out
                        .emit_instr_imm_reg("    movq", hi as i64, "rax");
                } else {
                    self.state.emit("    xorl %eax, %eax");
                }
                self.state.emit("    movq %rax, 8(%rcx)");
            }
        }
    }

    /// Convert f64 in %rax to x87 80-bit and store to a resolved address via fstpt.
    /// This is the fallback path when we don't have full-precision x87 data.
    pub(super) fn emit_f128_store_f64_via_x87(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        ptr_id: u32,
        offset: i64,
    ) {
        use crate::backend::state::SlotAddr;
        match addr {
            SlotAddr::Direct(slot) => {
                let rbp_off = slot.0 + offset;
                self.state.emit("    pushq %rax");
                self.state.emit("    fldl (%rsp)");
                self.state.emit("    addq $8, %rsp");
                self.state
                    .with_out_checked(|o| o.emit_instr_rbp("    fstpt", rbp_off));
            }
            SlotAddr::OverAligned(slot, id) => {
                self.state.emit("    movq %rax, %rdx");
                self.emit_alloca_aligned_addr(*slot, *id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state.emit("    pushq %rdx");
                self.state.emit("    fldl (%rsp)");
                self.state.emit("    addq $8, %rsp");
                self.state.emit("    fstpt (%rcx)");
            }
            SlotAddr::Indirect(slot) => {
                self.state.emit("    movq %rax, %rdx");
                self.emit_load_ptr_from_slot(*slot, ptr_id);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state.emit("    pushq %rdx");
                self.state.emit("    fldl (%rsp)");
                self.state.emit("    addq $8, %rsp");
                self.state.emit("    fstpt (%rcx)");
            }
            SlotAddr::Reg(reg) => {
                self.state.emit("    movq %rax, %rdx");
                self.emit_reg_to_addr(*reg);
                if offset != 0 {
                    self.state
                        .with_out_checked(|o| o.emit_instr_imm_reg("    addq", offset, "rcx"));
                }
                self.state.emit("    pushq %rdx");
                self.state.emit("    fldl (%rsp)");
                self.state.emit("    addq $8, %rsp");
                self.state.emit("    fstpt (%rcx)");
            }
        }
    }

    /// Complete an F128 load after fldt has placed the value in x87 ST0.
    /// Stores full 80-bit precision to dest's slot (if available) and puts
    /// a truncated f64 copy in %rax for backward compatibility.
    pub(super) fn emit_f128_load_finish(&mut self, dest: &Value) {
        if let Some(dest_slot) = self.state.get_slot(dest.0) {
            self.state
                .with_out_checked(|o| o.emit_instr_rbp("    fstpt", dest_slot.0));
            self.state
                .with_out_checked(|o| o.emit_instr_rbp("    fldt", dest_slot.0));
            self.state.emit("    subq $8, %rsp");
            self.state.emit("    fstpl (%rsp)");
            self.state.emit("    popq %rax");
            self.state.park_acc(dest.0, false);
            self.state.f128_direct_slots.insert(dest.0);
        } else {
            self.state.emit("    subq $8, %rsp");
            self.state.emit("    fstpl (%rsp)");
            self.state.emit("    popq %rax");
            self.emit_store_result(dest);
        }
    }

    /// Load full-precision x87 80-bit from the given memory slot and convert to integer.
    /// Uses `fldt` directly from memory instead of going through the f64 intermediate
    /// in %rax, preserving all 64 mantissa bits for the conversion.
    pub(super) fn emit_f128_to_int_from_memory(
        &mut self,
        addr: &crate::backend::state::SlotAddr,
        to_ty: IrType,
    ) {
        use crate::backend::state::SlotAddr;
        match addr {
            SlotAddr::Direct(slot) => {
                self.state
                    .with_out_checked(|o| o.emit_instr_rbp("    fldt", slot.0));
            }
            SlotAddr::OverAligned(slot, id) => {
                self.emit_alloca_aligned_addr(*slot, *id);
                self.state.emit("    fldt (%rcx)");
            }
            SlotAddr::Indirect(slot) => {
                self.emit_load_ptr_from_slot(*slot, 0);
                self.state.emit("    fldt (%rcx)");
            }
            SlotAddr::Reg(reg) => {
                self.emit_reg_to_addr(*reg);
                self.state.emit("    fldt (%rcx)");
            }
        }
        // ST0 now has full 80-bit precision value
        self.emit_f128_st0_to_int(to_ty);
    }

    /// Convert the x87 ST0 value (full 80-bit precision) to an integer in %rax.
    /// Handles signed, unsigned, and smaller-than-64-bit integer types.
    pub(super) fn emit_f128_st0_to_int(&mut self, to_ty: IrType) {
        if to_ty.is_signed() || to_ty == IrType::Ptr {
            // Signed: direct fisttpq
            self.state.emit("    subq $8, %rsp");
            self.state.emit("    fisttpq (%rsp)");
            self.state.emit("    movq (%rsp), %rax");
            self.state.emit("    addq $8, %rsp");
            if to_ty.size() < 8 && to_ty != IrType::Ptr {
                match to_ty {
                    IrType::I8 => self.state.emit("    movsbq %al, %rax"),
                    IrType::I16 => self.state.emit("    movswq %ax, %rax"),
                    IrType::I32 => self.state.emit("    movslq %eax, %rax"),
                    _ => {}
                }
            }
        } else if to_ty == IrType::U64 {
            // Unsigned 64-bit: the threshold compare selects between two
            // EXACT conversions and NEITHER performs x87 arithmetic, so the
            // result is independent of the ambient precision control. The
            // previous high path computed `fisttpq(x - 2^63)` and added
            // 2^63 back: the subtraction rounds at the current x87
            // precision, so under 24/53-bit precision control an exactly
            // representable input like 2^64 - 1 rounds to 2^63 — outside
            // the signed range — and converts to the integer-indefinite
            // value (verified: GCC 14.2 miscompiles identically).
            let big_label = self.state.fresh_label("ld2u_big");
            let not_range_label = self.state.fresh_label("ld2u_notrange");
            let done_label = self.state.fresh_label("ld2u_done");
            // Load 2^63 as x87 extended precision for comparison
            self.state.emit("    subq $16, %rsp");
            self.state.emit("    movabsq $4890909195324358656, %rcx"); // 2^63 as f64 bits
            self.state.emit("    movq %rcx, (%rsp)");
            self.state.emit("    fldl (%rsp)"); // ST0 = 2^63 (f64), ST1 = value (80-bit)
            self.state.emit("    fcomip %st(1), %st"); // compare and pop 2^63
            self.state.out.emit_jcc_label("    jbe", &big_label);
            // Small case: value < 2^63 — FISTTP truncates exactly; no
            // arithmetic subject to precision control. Fractional inputs
            // may still raise FE_INEXACT.
            self.state.emit("    fisttpq (%rsp)");
            self.state.emit("    movq (%rsp), %rax");
            self.state.out.emit_jmp_label(&done_label);
            // Big case: value >= 2^63. Store the native extended
            // representation (stores are exact) and inspect the
            // sign/exponent word without reloading.
            self.state.out.emit_named_label(&big_label);
            self.state.emit("    fstpt (%rsp)");
            self.state.emit("    cmpw $16446, 8(%rsp)"); // 0x403e: bias + 63
            self.state.out.emit_jcc_label("    jne", &not_range_label);
            // Finite [2^63, 2^64): the 64-bit significand is the result.
            self.state.emit("    movq (%rsp), %rax");
            self.state.out.emit_jmp_label(&done_label);
            // NaN / infinity / >= 2^64 / negative: integer-indefinite.
            self.state.out.emit_named_label(&not_range_label);
            self.state.emit("    fldt (%rsp)");
            self.state.emit("    fisttpq (%rsp)");
            self.state.emit("    movq (%rsp), %rax");
            self.state.out.emit_named_label(&done_label);
            self.state.emit("    addq $16, %rsp");
        } else {
            // Smaller unsigned types: fisttpq then truncate
            self.state.emit("    subq $8, %rsp");
            self.state.emit("    fisttpq (%rsp)");
            self.state.emit("    movq (%rsp), %rax");
            self.state.emit("    addq $8, %rsp");
            match to_ty {
                IrType::U8 => self.state.emit("    movzbl %al, %eax"),
                IrType::U16 => self.state.emit("    movzwq %ax, %rax"),
                IrType::U32 => self.state.emit("    movl %eax, %eax"),
                _ => {}
            }
        }
    }

    /// Emit x86-64 instructions for a type cast that operates on the
    /// primary accumulator (%rax). Used internally by both `emit_cast_instrs`
    /// (trait method) and the i128 special-case paths in `emit_cast`.
    pub(super) fn emit_cast_instrs_x86(&mut self, from_ty: IrType, to_ty: IrType) {
        // Handle F128 (long double) casts specially using x87 FPU instructions.
        // The F128 arms below rewrite %rax (the x87 spill round-trip ends with
        // the result bits in %rax), so each one drops the accumulator's claim
        // exactly as `emit_generic_cast` does for the arms it handles.
        if to_ty == IrType::F128 && !from_ty.is_float() {
            self.emit_int_to_f128_cast(from_ty);
            self.state.reg_cache.invalidate_acc();
            return;
        }
        if from_ty == IrType::F128 && !to_ty.is_float() {
            // Fail closed: a 16-byte F128 cannot ride the %rax accumulator
            // rail. Every F128->int cast is dispatched earlier by
            // `emit_f128_to_int` (cast_ops.rs), which knows the operand's
            // home (memory / f128 source / constant) and converts through
            // the canonical x87 ST0 path. Reaching this arm would mean the
            // dispatch missed a shape -- historically this rail emitted a
            // `fldl` of the low 8 bytes of the F128 (a latent miscompile);
            // a hard panic is the correct failure mode.
            panic!(
                "F128->int cast reached the accumulator rail (from {from_ty:?} to {to_ty:?}); \
                 must be dispatched via emit_f128_to_int"
            );
        }
        if from_ty == IrType::F128 && to_ty == IrType::F32 {
            self.emit_f128_to_f32_cast();
            self.state.reg_cache.invalidate_acc();
            return;
        }
        if from_ty == IrType::F32 && to_ty == IrType::F128 {
            self.state.emit("    movd %eax, %xmm0");
            self.state.emit("    cvtss2sd %xmm0, %xmm0");
            self.state.emit("    movq %xmm0, %rax");
            self.state.reg_cache.invalidate_acc();
            return;
        }
        // F64 <-> F128 falls through to Noop since F128 is stored as f64 bit-pattern.
        self.emit_generic_cast(from_ty, to_ty);
    }

    /// Emit x87 FILD-based integer -> F128 conversion.
    fn emit_int_to_f128_cast(&mut self, from_ty: IrType) {
        if from_ty.is_signed() || from_ty.size() < 8 {
            if from_ty.size() < 8 {
                self.emit_extend_to_rax(from_ty);
            }
            self.emit_fild_to_f64_via_stack();
        } else {
            // Unsigned 64-bit: FILD treats as signed, handle high-bit case.
            let big_label = self.state.fresh_label("u2ld_big");
            let done_label = self.state.fresh_label("u2ld_done");
            self.state.emit("    testq %rax, %rax");
            self.state.out.emit_jcc_label("    js", &big_label);
            self.emit_fild_to_f64_via_stack();
            self.state.out.emit_jmp_label(&done_label);
            self.state.out.emit_named_label(&big_label);
            // High bit set: split into halved value + rounding bit, then double
            self.state.emit("    movq %rax, %rcx");
            self.state.emit("    shrq $1, %rax");
            self.state.emit("    andq $1, %rcx");
            self.state.emit("    orq %rcx, %rax");
            self.state.emit("    subq $8, %rsp");
            self.state.emit("    movq %rax, (%rsp)");
            self.state.emit("    fildq (%rsp)");
            self.state.emit("    fld %st(0)");
            self.state.emit("    faddp %st, %st(1)");
            self.state.emit("    fstpl (%rsp)");
            self.state.emit("    movq (%rsp), %rax");
            self.state.emit("    addq $8, %rsp");
            self.state.out.emit_named_label(&done_label);
        }
    }

    fn emit_f128_to_f32_cast(&mut self) {
        self.state.emit("    subq $8, %rsp");
        self.state.emit("    movq %rax, (%rsp)");
        self.state.emit("    fldl (%rsp)");
        self.state.emit("    fstps (%rsp)");
        self.state.emit("    movl (%rsp), %eax");
        self.state.emit("    addq $8, %rsp");
    }

    /// Store i64 to stack, FILD, store back as f64 — used for int->F128 small path.
    fn emit_fild_to_f64_via_stack(&mut self) {
        self.state.emit("    subq $8, %rsp");
        self.state.emit("    movq %rax, (%rsp)");
        self.state.emit("    fildq (%rsp)");
        self.state.emit("    fstpl (%rsp)");
        self.state.emit("    movq (%rsp), %rax");
        self.state.emit("    addq $8, %rsp");
    }

    /// Sign or zero-extend a sub-64-bit type in rax to fill the register.
    fn emit_extend_to_rax(&mut self, ty: IrType) {
        if ty.is_unsigned() {
            self.emit_zero_extend_to_rax(ty);
        } else {
            self.emit_sign_extend_to_rax(ty);
        }
    }

    pub(super) fn emit_sign_extend_to_rax(&mut self, ty: IrType) {
        match ty {
            IrType::I8 => self.state.emit("    movsbq %al, %rax"),
            IrType::I16 => self.state.emit("    movswq %ax, %rax"),
            IrType::I32 => self.state.emit("    cltq"),
            _ => {}
        }
    }

    pub(super) fn emit_zero_extend_to_rax(&mut self, ty: IrType) {
        match ty {
            IrType::U8 => self.state.emit("    movzbl %al, %eax"),
            IrType::U16 => self.state.emit("    movzwq %ax, %rax"),
            IrType::U32 => self.state.emit("    movl %eax, %eax"),
            _ => {}
        }
    }

    /// Dispatch on classify_cast() for non-F128 cast kinds.
    fn emit_generic_cast(&mut self, from_ty: IrType, to_ty: IrType) {
        let kind = classify_cast(from_ty, to_ty);
        // Every arm that emits instructions rewrites %rax in place: the result
        // (or a widened source) replaces the value that the accumulator's claim
        // refers to. Such a claim, set by `emit_load_operand` / `operand_to_rax`,
        // must not survive the cast, or a later read sources the new %rax as
        // that value (the `acc_has_verified` shadow-epoch assertion). The
        // invalidation is structural here, so no arm can omit it. Arms that
        // leave %rax untouched keep the claim: a value-preserving cast costs
        // no reload.
        let rewrites_rax = !matches!(
            kind,
            CastKind::Noop
                | CastKind::UnsignedToSignedSameSize { .. }
                | CastKind::SignedToF128 { .. }
                | CastKind::UnsignedToF128 { .. }
                | CastKind::F128ToSigned { .. }
                | CastKind::F128ToUnsigned { .. }
                | CastKind::FloatToF128 { .. }
                | CastKind::F128ToFloat { .. }
        );
        match kind {
            CastKind::Noop | CastKind::UnsignedToSignedSameSize { .. } => {}

            CastKind::FloatToSigned { from_f64 } | CastKind::FloatToUnsigned { from_f64, .. } => {
                if from_f64 {
                    self.state.emit("    movq %rax, %xmm0");
                } else {
                    self.state.emit("    movd %eax, %xmm0");
                }
                self.emit_cvtt_xmm0_to_rax(from_f64, to_ty);
            }

            CastKind::SignedToFloat { to_f64, from_ty } => {
                // `cvtsi2ss`/`cvtsi2sd` in their L form read %eax, so an I32
                // source needs no widening: the `cltq` would be dead.
                if from_ty != IrType::I32 {
                    self.emit_sign_extend_to_rax(from_ty);
                }
                self.emit_int_to_float_conv(from_ty, to_f64);
            }

            CastKind::UnsignedToFloat { to_f64, from_ty } => {
                if from_ty == IrType::U64 {
                    self.emit_u64_to_float(to_f64);
                } else {
                    self.emit_int_to_float_conv(from_ty, to_f64);
                }
            }

            CastKind::FloatToFloat { widen } => {
                if widen {
                    self.state.emit("    movd %eax, %xmm0");
                    self.state.emit("    cvtss2sd %xmm0, %xmm0");
                    self.state.emit("    movq %xmm0, %rax");
                } else {
                    self.state.emit("    movq %rax, %xmm0");
                    self.state.emit("    cvtsd2ss %xmm0, %xmm0");
                    self.state.emit("    movd %xmm0, %eax");
                }
            }

            CastKind::SignedToUnsignedSameSize { to_ty } => {
                self.emit_zero_extend_to_rax(to_ty);
            }

            CastKind::IntWiden { from_ty, to_ty } => {
                if from_ty.is_unsigned() {
                    self.emit_zero_extend_to_rax(from_ty);
                } else if to_ty == IrType::U32 {
                    match from_ty {
                        IrType::I8 => self.state.emit("    movsbl %al, %eax"),
                        IrType::I16 => self.state.emit("    movswl %ax, %eax"),
                        _ => {}
                    }
                } else {
                    self.emit_sign_extend_to_rax(from_ty);
                }
            }

            CastKind::IntNarrow { to_ty } => {
                if to_ty.is_signed() {
                    self.emit_sign_extend_to_rax(to_ty);
                } else {
                    self.emit_zero_extend_to_rax(to_ty);
                }
            }

            CastKind::SignedToF128 { .. }
            | CastKind::UnsignedToF128 { .. }
            | CastKind::F128ToSigned { .. }
            | CastKind::F128ToUnsigned { .. }
            | CastKind::FloatToF128 { .. }
            | CastKind::F128ToFloat { .. } => {}
        }
        if rewrites_rax {
            self.state.reg_cache.invalidate_acc();
        }
    }

    /// Truncating SSE float -> integer conversion of `%xmm0` (f64 when
    /// `from_f64`, else f32) into `%rax`, canonically extended for `to_ty`.
    ///
    /// Instruction selection matches GCC/Clang so even the C-undefined
    /// out-of-range/NaN results agree with the reference compilers:
    /// - I8/I16/I32/U8/U16: 32-bit `cvtts?2si` (range-safe for every
    ///   defined input; out of range yields the 0x80000000 indefinite
    ///   integer, not the low bits of the 64-bit indefinite value);
    /// - I64/U32: 64-bit `cvtts?2siq` (U32 needs the wider range);
    /// - U64: values >= 2^63 are biased down by 2^63 before converting and
    ///   bit 63 is restored afterwards (for both f32 and f64; this is
    ///   defined behaviour, so f32 must not take the plain signed path).
    ///
    /// Clobbers `%rcx` and `%xmm1` on the U64 path.
    pub(super) fn emit_cvtt_xmm0_to_rax(&mut self, from_f64: bool, to_ty: IrType) {
        let (sfx, cvt) = if from_f64 {
            ("sd", "cvttsd2si")
        } else {
            ("ss", "cvttss2si")
        };
        match to_ty {
            IrType::U64 => {
                let big_label = self.state.fresh_label("f2u_big");
                let done_label = self.state.fresh_label("f2u_done");
                if from_f64 {
                    // 2^63 as f64.
                    self.state.emit("    movabsq $4890909195324358656, %rcx");
                    self.state.emit("    movq %rcx, %xmm1");
                } else {
                    // 2^63 as f32.
                    self.state.emit("    movl $1593835520, %ecx");
                    self.state.emit("    movd %ecx, %xmm1");
                }
                self.state
                    .emit_fmt(format_args!("    ucomi{sfx} %xmm1, %xmm0"));
                self.state.out.emit_jcc_label("    jae", &big_label);
                self.state.emit_fmt(format_args!("    {cvt}q %xmm0, %rax"));
                self.state.out.emit_jmp_label(&done_label);
                self.state.out.emit_named_label(&big_label);
                self.state
                    .emit_fmt(format_args!("    sub{sfx} %xmm1, %xmm0"));
                self.state.emit_fmt(format_args!("    {cvt}q %xmm0, %rax"));
                self.state.emit("    btcq $63, %rax");
                self.state.out.emit_named_label(&done_label);
            }
            IrType::I32 | IrType::I16 | IrType::I8 | IrType::U16 | IrType::U8 => {
                self.state.emit_fmt(format_args!("    {cvt}l %xmm0, %eax"));
                if to_ty.is_signed() {
                    self.emit_sign_extend_to_rax(to_ty);
                } else {
                    self.emit_zero_extend_to_rax(to_ty);
                }
            }
            // I64, U32 (needs the wider range) and every other 8-byte
            // carrier (Ptr): the 64-bit form, upstream's former default.
            _ => {
                self.state.emit_fmt(format_args!("    {cvt}q %xmm0, %rax"));
                if to_ty == IrType::U32 {
                    self.state.emit("    movl %eax, %eax");
                }
            }
        }
    }

    /// Convert i64 in rax to float (f32 or f64), result back in rax.
    fn emit_int_to_float_conv(&mut self, from_ty: IrType, to_f64: bool) {
        self.emit_cvt_si2fp_from_rax(from_ty, to_f64, "xmm0");
        if to_f64 {
            self.state.emit("    movq %xmm0, %rax");
        } else {
            self.state.emit("    movd %xmm0, %eax");
        }
    }

    /// Convert U64 in rax to float, handling values >= 2^63 via shift+round.
    fn emit_u64_to_float(&mut self, to_f64: bool) {
        let big_label = self.state.fresh_label("u2f_big");
        let done_label = self.state.fresh_label("u2f_done");
        self.state.emit("    testq %rax, %rax");
        self.state.out.emit_jcc_label("    js", &big_label);
        self.emit_cvt_si2fp_from_rax(IrType::I64, to_f64, "xmm0");
        self.state.out.emit_jmp_label(&done_label);
        self.state.out.emit_named_label(&big_label);
        self.state.emit("    movq %rax, %rcx");
        self.state.emit("    shrq $1, %rax");
        self.state.emit("    andq $1, %rcx");
        self.state.emit("    orq %rcx, %rax");
        self.emit_cvt_si2fp_from_rax(IrType::I64, to_f64, "xmm0");
        if to_f64 {
            self.state.emit("    addsd %xmm0, %xmm0");
        } else {
            self.state.emit("    addss %xmm0, %xmm0");
        }
        self.state.out.emit_named_label(&done_label);
        if to_f64 {
            self.state.emit("    movq %xmm0, %rax");
        } else {
            self.state.emit("    movd %xmm0, %eax");
        }
    }

    /// Load an F128 operand into x87 ST(0), using full 80-bit precision when available.
    /// This is used for F128 arithmetic and for pushing F128 call arguments.
    pub(super) fn emit_f128_load_to_x87(&mut self, operand: &Operand) {
        match operand {
            Operand::Const(c) => {
                match c {
                    IrConst::LongDouble(_, f128_raw) => {
                        // Convert f128 bytes to x87, push to stack and fldt
                        let x87 = crate::common::long_double::f128_bytes_to_x87_bytes(f128_raw);
                        let lo = u64::from_le_bytes(x87[0..8].try_into().unwrap());
                        let hi = u16::from_le_bytes(x87[8..10].try_into().unwrap());
                        self.state.emit("    subq $16, %rsp");
                        self.state
                            .out
                            .emit_instr_imm_reg("    movabsq", lo as i64, "rax");
                        self.state.emit("    movq %rax, (%rsp)");
                        self.state
                            .out
                            .emit_instr_imm_reg("    movq", hi as i64, "rax");
                        self.state.emit("    movq %rax, 8(%rsp)");
                        self.state.emit("    fldt (%rsp)");
                        self.state.emit("    addq $16, %rsp");
                        self.state.reg_cache.invalidate_all();
                    }
                    _ => {
                        // f64 constant: push and fldl
                        let f64_val = c.to_f64().unwrap_or(0.0);
                        let bits = f64_val.to_bits();
                        self.state.emit("    subq $8, %rsp");
                        self.state
                            .out
                            .emit_instr_imm_reg("    movabsq", bits as i64, "rax");
                        self.state.emit("    movq %rax, (%rsp)");
                        self.state.emit("    fldl (%rsp)");
                        self.state.emit("    addq $8, %rsp");
                        self.state.reg_cache.invalidate_all();
                    }
                }
            }
            Operand::Value(v) => {
                if self.state.f128_direct_slots.contains(&v.0) {
                    // Full 80-bit x87 precision in the slot; use fldt
                    if let Some(slot) = self.state.get_slot(v.0) {
                        self.state
                            .with_out_checked(|o| o.emit_instr_rbp("    fldt", slot.0));
                    } else {
                        // Fallback: load f64 from rax
                        self.operand_to_rax(operand);
                        self.state.emit("    subq $8, %rsp");
                        self.state.emit("    movq %rax, (%rsp)");
                        self.state.emit("    fldl (%rsp)");
                        self.state.emit("    addq $8, %rsp");
                    }
                } else if let Some(slot) = self.state.get_slot(v.0) {
                    if self.state.is_alloca(v.0)
                        || !matches!(
                            self.value_types.get(&v.0),
                            Some(IrType::F64) | Some(IrType::F32)
                        )
                    {
                        // Slot holding the canonical 80-bit x87 image: use
                        // fldt. Every F128 producer writes fstpt format into
                        // 16-byte slots (casts via fldl+fstpt, copies via
                        // fldt/fstpt, va_arg long double, returns, calls), so
                        // an F128-typed compare operand must be loaded as
                        // extended precision. The old unconditional
                        // movq+fldl here reinterpreted the 80-bit mantissa's
                        // low quad as an IEEE double bit pattern: 41.0L's
                        // low quad 0xa400000000000000 became a negative
                        // denormal, so `v5 != ld` misfired after every
                        // va_arg(long double) whose result was not registered
                        // in f128_direct_slots (va-arg-pack-1, both x86
                        // backends, -O1/-O2).
                        self.state
                            .with_out_checked(|o| o.emit_instr_rbp("    fldt", slot.0));
                        self.state.reg_cache.invalidate_all();
                    } else {
                        // Provably F32/F64-typed payload reaching an F128
                        // compare (widening is the lowering's job, but if a
                        // raw narrow FP value arrives its slot holds the
                        // IEEE bit pattern); reinterpret via fldl/flds.
                        self.state
                            .with_out_checked(|o| o.emit_instr_rbp_reg("    movq", slot.0, "rax"));
                        self.state.emit("    subq $8, %rsp");
                        self.state.emit("    movq %rax, (%rsp)");
                        self.state.emit("    fldl (%rsp)");
                        self.state.emit("    addq $8, %rsp");
                        self.state.reg_cache.invalidate_all();
                    }
                } else {
                    // No slot; use operand_to_rax which gets f64 bit pattern
                    self.operand_to_rax(operand);
                    self.state.emit("    subq $8, %rsp");
                    self.state.emit("    movq %rax, (%rsp)");
                    self.state.emit("    fldl (%rsp)");
                    self.state.emit("    addq $8, %rsp");
                }
            }
        }
    }
}
