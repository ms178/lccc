//! RiscvCodegen: memory operations (load, store, memcpy, GEP, stack).

use super::emit::{RiscvCodegen, callee_saved_name};
use crate::backend::state::{SlotAddr, StackSlot};
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::ir::reexports::{IrConst, Operand, Value};

impl RiscvCodegen {
    // ---- Store/Load overrides ----

    pub(super) fn emit_store_impl(&mut self, val: &Operand, ptr: &Value, ty: IrType) {
        if ty == IrType::F128 {
            crate::backend::f128_softfloat::f128_emit_store(self, val, ptr);
            return;
        }
        if crate::backend::generation::is_i128_type(ty) {
            // U128-carrier store: when the stored value is a tracked
            // full-precision F128 source (F128Neg/F128Fabs/F128Copysign
            // results consumed by a U128-typed store), the destination slot
            // ends up holding the full 16 bytes — record it so later F128
            // paths read them instead of the f64-extend fallback.
            crate::backend::traits::emit_store_default(self, val, ptr, ty);
            // Tracking is sound only when the destination slot anchors
            // the bytes themselves (Direct alloca/value slot or an
            // over-aligned alloca): an Indirect/Reg home stores THROUGH a
            // pointer, so its own slot does not hold the data.
            let slot_anchored = matches!(
                self.state.resolve_slot_addr(ptr.0),
                Some(SlotAddr::Direct(_) | SlotAddr::OverAligned(_, _))
            );
            let tracked_val = match val {
                Operand::Value(v) => self.state.get_f128_source(v.0).is_some(),
                // A constant stored through a U128-typed store IS the
                // full-precision bit pattern by construction (LongDouble
                // bytes, or the I128 carrier bits): the destination slot is
                // a full-precision F128 source. Without this, a
                // const-initialized local _Float128 forced every later
                // intrinsic/argument staging into the lossy f64-extend
                // fallback (observed: -1.5F128 negated to -0.0 on RISC-V).
                Operand::Const(c) => matches!(c, IrConst::LongDouble(_, _) | IrConst::I128(_)),
                // Exhaustive on purpose: `Operand` is exactly {Value, Const}.
                // A future variant must force an explicit decision here rather
                // than silently degrading to "not a full-precision source",
                // which is how the lossy f64-extend fallback regressed.
            };
            if tracked_val && slot_anchored {
                self.state.track_f128_self(ptr.0);
            }
            return;
        }
        crate::backend::traits::emit_store_default(self, val, ptr, ty);
    }

    pub(super) fn emit_load_impl(&mut self, dest: &Value, ptr: &Value, ty: IrType) {
        if ty == IrType::F128 {
            crate::backend::f128_softfloat::f128_emit_load(self, dest, ptr);
            return;
        }
        if crate::backend::generation::is_i128_type(ty) {
            // U128-carrier load: the 16 raw bytes land in dest's own slot,
            // so dest is a full-precision F128 source. Without this,
            // F128Neg/F128Fabs/F128Copysign staging on a freshly loaded
            // _Float128 value degraded to the f64-extend fallback and
            // produced -0.0 for -(-1.5F128)-shaped code.
            if let Some(addr) = self.state.resolve_slot_addr(ptr.0) {
                match addr {
                    SlotAddr::OverAligned(slot, id) => {
                        self.emit_alloca_aligned_addr_impl(slot, id);
                        self.emit_load_pair_indirect_impl();
                    }
                    SlotAddr::Direct(slot) => self.emit_load_pair_from_slot_impl(slot),
                    SlotAddr::Indirect(slot) => {
                        self.emit_load_ptr_from_slot_impl(slot, ptr.0);
                        self.emit_load_pair_indirect_impl();
                    }
                    SlotAddr::Reg(reg) => {
                        self.emit_reg_to_addr(reg);
                        self.emit_load_pair_indirect_impl();
                    }
                }
                self.emit_store_acc_pair_impl(dest);
                self.state.track_f128_self(dest.0);
            }
            return;
        }
        crate::backend::traits::emit_load_default(self, dest, ptr, ty);
    }

    pub(super) fn emit_store_with_const_offset_impl(
        &mut self,
        val: &Operand,
        base: &Value,
        offset: i64,
        ty: IrType,
    ) {
        if ty == IrType::F128 {
            crate::backend::f128_softfloat::f128_emit_store_with_offset(self, val, base, offset);
            return;
        }
        if let Some(SlotAddr::Reg(base_reg)) = self.state.resolve_slot_addr(base.0) {
            let direct_src: Option<&'static str> = match val {
                Operand::Const(c)
                    if matches!(
                        c,
                        IrConst::Zero
                            | IrConst::I8(0)
                            | IrConst::I16(0)
                            | IrConst::I32(0)
                            | IrConst::I64(0)
                            | IrConst::D32(0)
                            | IrConst::D64(0)
                    ) || matches!(c, IrConst::F32(v) if v.to_bits() == 0)
                        || matches!(c, IrConst::F64(v) if v.to_bits() == 0) =>
                {
                    Some("zero")
                }
                Operand::Value(v) if !self.state.is_alloca(v.0) => self
                    .reg_assignments
                    .get(&v.0)
                    .copied()
                    .map(callee_saved_name),
                _ => None,
            };
            if let Some(src_name) = direct_src {
                self.emit_rv_reg_base_store(src_name, base_reg, offset, ty);
                return;
            }
        }
        // For non-F128, emit the operand then use the default path
        self.operand_to_t0(val);
        let addr = self.state.resolve_slot_addr(base.0);
        if let Some(addr) = addr {
            let store_instr = Self::store_for_type(ty);
            match addr {
                SlotAddr::OverAligned(slot, id) => {
                    self.state.emit("    mv t3, t0");
                    self.emit_alloca_aligned_addr_impl(slot, id);
                    self.emit_add_offset_to_addr_reg_impl(offset);
                    self.state
                        .emit_fmt(format_args!("    {} t3, 0(t5)", store_instr));
                }
                SlotAddr::Direct(slot) => {
                    let folded_slot = StackSlot(slot.0 + offset);
                    self.emit_store_to_s0("t0", folded_slot.0, store_instr);
                }
                SlotAddr::Indirect(slot) => {
                    self.state.emit("    mv t3, t0");
                    self.emit_load_ptr_from_slot_impl(slot, base.0);
                    if offset != 0 {
                        self.emit_add_offset_to_addr_reg_impl(offset);
                    }
                    self.state
                        .emit_fmt(format_args!("    {} t3, 0(t5)", store_instr));
                }
                SlotAddr::Reg(reg) => {
                    self.emit_rv_reg_base_store("t0", reg, offset, ty);
                }
            }
        }
    }

    fn emit_rv_reg_base_store(
        &mut self,
        src_reg: &str,
        base_phys: crate::backend::regalloc::PhysReg,
        offset: i64,
        ty: IrType,
    ) {
        let store_instr = Self::store_for_type(ty);
        let base_name = callee_saved_name(base_phys);
        if Self::fits_imm12(offset) {
            self.state.emit_fmt(format_args!(
                "    {} {}, {}({})",
                store_instr, src_reg, offset, base_name
            ));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state
                .emit_fmt(format_args!("    add t5, {}, t6", base_name));
            self.state
                .emit_fmt(format_args!("    {} {}, 0(t5)", store_instr, src_reg));
        }
    }

    pub(super) fn emit_load_with_const_offset_impl(
        &mut self,
        dest: &Value,
        base: &Value,
        offset: i64,
        ty: IrType,
    ) {
        if ty == IrType::F128 {
            crate::backend::f128_softfloat::f128_emit_load_with_offset(self, dest, base, offset);
            return;
        }
        // Default path for non-F128
        let addr = self.state.resolve_slot_addr(base.0);
        if let Some(addr) = addr {
            let load_instr = Self::load_for_type(ty);
            match addr {
                SlotAddr::OverAligned(slot, id) => {
                    self.emit_alloca_aligned_addr_impl(slot, id);
                    self.emit_add_offset_to_addr_reg_impl(offset);
                    self.state
                        .emit_fmt(format_args!("    {} t0, 0(t5)", load_instr));
                }
                SlotAddr::Direct(slot) => {
                    let folded_slot = StackSlot(slot.0 + offset);
                    self.emit_load_from_s0("t0", folded_slot.0, load_instr);
                }
                SlotAddr::Indirect(slot) => {
                    self.emit_load_ptr_from_slot_impl(slot, base.0);
                    if offset != 0 {
                        self.emit_add_offset_to_addr_reg_impl(offset);
                    }
                    self.state
                        .emit_fmt(format_args!("    {} t0, 0(t5)", load_instr));
                }
                SlotAddr::Reg(reg) => {
                    let base_name = callee_saved_name(reg);
                    let direct_gp = self.reg_assignments.get(&dest.0).copied();
                    let dst_name = direct_gp.map(callee_saved_name).unwrap_or("t0");
                    if Self::fits_imm12(offset) {
                        self.state.emit_fmt(format_args!(
                            "    {} {}, {}({})",
                            load_instr, dst_name, offset, base_name
                        ));
                    } else {
                        self.state.emit_fmt(format_args!("    li t6, {}", offset));
                        self.state
                            .emit_fmt(format_args!("    add t5, {}, t6", base_name));
                        self.state
                            .emit_fmt(format_args!("    {} {}, 0(t5)", load_instr, dst_name));
                    }
                    if direct_gp.is_some() {
                        self.state.reg_cache.invalidate_acc();
                    } else {
                        self.store_t0_to(dest);
                    }
                    return;
                }
            }
            self.store_t0_to(dest);
        }
    }

    // ---- Typed store/load to/from slot ----

    pub(super) fn emit_typed_store_to_slot_impl(
        &mut self,
        instr: &'static str,
        _ty: IrType,
        slot: StackSlot,
    ) {
        self.emit_store_to_s0("t0", slot.0, instr);
    }

    pub(super) fn emit_typed_load_from_slot_impl(&mut self, instr: &'static str, slot: StackSlot) {
        self.emit_load_from_s0("t0", slot.0, instr);
    }

    // ---- Pointer/address helpers ----

    pub(super) fn emit_load_ptr_from_slot_impl(&mut self, slot: StackSlot, val_id: u32) {
        // Check register allocation: use callee-saved register if available.
        if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv t5, {}", reg_name));
        } else {
            self.emit_load_from_s0("t5", slot.0, "ld");
        }
    }

    pub(super) fn emit_add_offset_to_addr_reg_impl(&mut self, offset: i64) {
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    addi t5, t5, {}", offset));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state.emit("    add t5, t5, t6");
        }
    }

    pub(super) fn emit_slot_addr_to_secondary_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("t1", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv t1, {}", reg_name));
        } else {
            self.emit_load_from_s0("t1", slot.0, "ld");
        }
    }

    // ---- GEP ----

    pub(super) fn emit_gep_direct_const_impl(&mut self, slot: StackSlot, offset: i64) {
        let folded = slot.0 + offset;
        self.emit_addi_s0("t0", folded);
    }

    pub(super) fn emit_gep_indirect_const_impl(
        &mut self,
        slot: StackSlot,
        offset: i64,
        val_id: u32,
    ) {
        if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv t0, {}", reg_name));
        } else {
            self.emit_load_from_s0("t0", slot.0, "ld");
        }
        if offset != 0 {
            self.emit_add_imm_to_acc_impl(offset);
        }
    }

    pub(super) fn emit_add_imm_to_acc_impl(&mut self, imm: i64) {
        if (-2048..=2047).contains(&imm) {
            self.state
                .emit_fmt(format_args!("    addi t0, t0, {}", imm));
        } else {
            self.state.emit_fmt(format_args!("    li t1, {}", imm));
            self.state.emit("    add t0, t0, t1");
        }
    }

    // ---- Alloca alignment ----

    pub(super) fn emit_alloca_aligned_addr_impl(&mut self, slot: StackSlot, val_id: u32) {
        // t5 is the pointer register of the aligned-alloca protocol.
        self.emit_alloca_addr("t5", val_id, slot.0);
    }

    pub(super) fn emit_alloca_aligned_addr_to_acc_impl(&mut self, slot: StackSlot, val_id: u32) {
        self.emit_alloca_addr("t0", val_id, slot.0);
        // t0 now holds an aligned address, not any previous SSA value.
        self.state.reg_cache.invalidate_acc();
    }

    // ---- Memcpy ----

    pub(super) fn emit_memcpy_load_dest_addr_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("t1", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv t1, {}", reg_name));
        } else {
            self.emit_load_from_s0("t1", slot.0, "ld");
        }
    }

    pub(super) fn emit_memcpy_load_src_addr_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("t2", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv t2, {}", reg_name));
        } else {
            self.emit_load_from_s0("t2", slot.0, "ld");
        }
    }

    /// Copy `size` bytes from t2 to t1 (t3/t4 scratch).  The IR carries no
    /// alignment, and a misaligned `ld`/`sd` may trap into a slow emulation
    /// path on RISC-V, so the doubleword copy is guarded by one runtime test
    /// of both addresses -- passing for every record of pointer-sized
    /// members and every frame slot -- with the byte loop as the fallback.
    /// Up to 256 bytes the doublewords are unrolled; beyond that they loop.
    /// A copy under 8 bytes is unrolled bytes, with no test at all.
    pub(super) fn emit_memcpy_impl_impl(&mut self, size: usize) {
        if size < 8 {
            for offset in 0..size {
                self.state
                    .emit_fmt(format_args!("    lbu t4, {}(t2)", offset));
                self.state
                    .emit_fmt(format_args!("    sb t4, {}(t1)", offset));
            }
            return;
        }
        let label_id = self.state.next_label_id();
        let loop_label = format!(".Lmemcpy_loop_{}", label_id);
        let bytes_label = format!(".Lmemcpy_bytes_{}", label_id);
        let done_label = format!(".Lmemcpy_done_{}", label_id);
        self.state.emit("    or t3, t1, t2");
        self.state.emit("    andi t3, t3, 7");
        self.state
            .emit_fmt(format_args!("    bnez t3, {}", bytes_label));
        let dwords = size / 8;
        let tail_base = if size <= 256 {
            for k in 0..dwords {
                self.state
                    .emit_fmt(format_args!("    ld t4, {}(t2)", k * 8));
                self.state
                    .emit_fmt(format_args!("    sd t4, {}(t1)", k * 8));
            }
            dwords * 8
        } else {
            let dword_loop = format!(".Lmemcpy_dwords_{}", label_id);
            self.state.emit_fmt(format_args!("    li t3, {}", dwords));
            self.state.emit_fmt(format_args!("{}:", dword_loop));
            self.state.emit("    ld t4, 0(t2)");
            self.state.emit("    sd t4, 0(t1)");
            self.state.emit("    addi t2, t2, 8");
            self.state.emit("    addi t1, t1, 8");
            self.state.emit("    addi t3, t3, -1");
            self.state
                .emit_fmt(format_args!("    bnez t3, {}", dword_loop));
            0
        };
        // The 0-7 byte tail starts 8-byte aligned: each piece is aligned.
        let mut offset = tail_base;
        for (width, load, store) in [(4, "lw", "sw"), (2, "lh", "sh"), (1, "lbu", "sb")] {
            if (size - dwords * 8) & width != 0 {
                self.state
                    .emit_fmt(format_args!("    {} t4, {}(t2)", load, offset));
                self.state
                    .emit_fmt(format_args!("    {} t4, {}(t1)", store, offset));
                offset += width;
            }
        }
        self.state.emit_fmt(format_args!("    j {}", done_label));
        self.state.emit_fmt(format_args!("{}:", bytes_label));
        self.state.emit_fmt(format_args!("    li t3, {}", size));
        self.state.emit_fmt(format_args!("{}:", loop_label));
        self.state.emit("    lbu t4, 0(t2)");
        self.state.emit("    sb t4, 0(t1)");
        self.state.emit("    addi t1, t1, 1");
        self.state.emit("    addi t2, t2, 1");
        self.state.emit("    addi t3, t3, -1");
        self.state
            .emit_fmt(format_args!("    bnez t3, {}", loop_label));
        self.state.emit_fmt(format_args!("{}:", done_label));
    }

    // ---- DynAlloca helpers ----

    pub(super) fn emit_round_up_acc_to_16_impl(&mut self) {
        self.state.emit("    addi t0, t0, 15");
        self.state.emit("    andi t0, t0, -16");
    }

    pub(super) fn emit_sub_sp_by_acc_impl(&mut self) {
        if self.state.stack_clash_protection {
            let loop_lbl = self.state.fresh_label("dalloca_probe");
            let rem_lbl = self.state.fresh_label("dalloca_rem");
            let done_lbl = self.state.fresh_label("dalloca_done");
            self.state.emit("    li t1, 4096");
            self.state.emit_fmt(format_args!("{}:", loop_lbl));
            self.state
                .emit_fmt(format_args!("    bltu t0, t1, {}", rem_lbl));
            self.state.emit("    sub sp, sp, t1");
            self.state.emit("    sd zero, 0(sp)");
            self.state.emit("    sub t0, t0, t1");
            self.state.emit_fmt(format_args!("    j {}", loop_lbl));
            self.state.emit_fmt(format_args!("{}:", rem_lbl));
            self.state
                .emit_fmt(format_args!("    beqz t0, {}", done_lbl));
            self.state.emit("    sub sp, sp, t0");
            self.state.emit("    sd zero, 0(sp)");
            self.state.emit_fmt(format_args!("{}:", done_lbl));
        } else {
            self.state.emit("    sub sp, sp, t0");
        }
    }

    pub(super) fn emit_mov_sp_to_acc_impl(&mut self) {
        self.state.emit("    mv t0, sp");
    }

    pub(super) fn emit_mov_acc_to_sp_impl(&mut self) {
        self.state.emit("    mv sp, t0");
    }

    pub(super) fn emit_align_acc_impl(&mut self, align: usize) {
        self.state
            .emit_fmt(format_args!("    addi t0, t0, {}", align - 1));
        self.state
            .emit_fmt(format_args!("    andi t0, t0, -{}", align));
    }
}
