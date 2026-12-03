//! ArmCodegen: memory operations (load, store, memcpy, GEP, stack).

use super::emit::{
    ArmCodegen, arm_fp_name, callee_saved_name, callee_saved_name_32, is_arm_fp_phys,
};
use crate::backend::state::{SlotAddr, StackSlot};
use crate::backend::traits::ArchCodegen;
use crate::common::types::IrType;
use crate::ir::reexports::{IrConst, Operand, Value};

impl ArmCodegen {
    // ---- Indexed (register+register) addressing for folded GEPs ----

    pub(super) fn indexed_shift_ok(ty: IrType, shift: u8) -> bool {
        shift == 0 || (shift <= 3 && (1usize << shift) == ty.size())
    }

    pub(super) fn indexed_index_type_ok(&self, index: &Value) -> bool {
        matches!(
            self.value_types.get(&index.0),
            Some(
                IrType::I8
                    | IrType::U8
                    | IrType::I16
                    | IrType::U16
                    | IrType::I32
                    | IrType::U32
                    | IrType::I64
                    | IrType::U64
                    | IrType::Ptr
            )
        )
    }

    /// Compute the `[base, index]` / `[base, index, lsl #shift]` operand string
    /// and resolve the base/index registers. Returns None when either value is
    /// not in a GP register or the shift is unusable for the access size.
    fn indexed_addr(
        &mut self,
        base: &Value,
        index: &Value,
        shift: u8,
        ty: IrType,
    ) -> Option<String> {
        let bp = self
            .get_phys_reg_for_value(base.0)
            .filter(|r| !is_arm_fp_phys(*r))?;
        let ip = self
            .get_phys_reg_for_value(index.0)
            .filter(|r| !is_arm_fp_phys(*r))?;
        // The register-offset scale is zero or log2(access width), not
        // an arbitrary SIB scale. Decider and emitter share this predicate.
        if !Self::indexed_shift_ok(ty, shift) || !self.indexed_index_type_ok(index) {
            return None;
        }
        let b = callee_saved_name(bp);
        let i = callee_saved_name(ip);
        let w = callee_saved_name_32(ip);
        match self.value_types[&index.0] {
            IrType::I32 | IrType::U32 => {
                let extend = if self.value_types[&index.0] == IrType::I32 {
                    "sxtw"
                } else {
                    "uxtw"
                };
                return Some(format!("[{b}, {w}, {extend} #{shift}]"));
            }
            IrType::I8 | IrType::I16 => {
                let op = if self.value_types[&index.0] == IrType::I8 {
                    "sxtb"
                } else {
                    "sxth"
                };
                self.state.emit_fmt(format_args!("    {op} {i}, {w}"));
            }
            IrType::U8 | IrType::U16 => {
                let op = if self.value_types[&index.0] == IrType::U8 {
                    "uxtb"
                } else {
                    "uxth"
                };
                self.state.emit_fmt(format_args!("    {op} {w}, {w}"));
            }
            _ => {}
        }
        if shift == 0 {
            Some(format!("[{b}, {i}]"))
        } else {
            Some(format!("[{b}, {i}, lsl #{shift}]"))
        }
    }

    pub(super) fn emit_load_indexed_impl(
        &mut self,
        dest: &Value,
        base: &Value,
        index: &Value,
        shift: u8,
        ty: IrType,
    ) -> bool {
        let Some(addr) = self.indexed_addr(base, index, shift, ty) else {
            return false;
        };
        // FP dest with an FP register assignment: load straight into it.
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let Some(&dphys) = self.reg_assignments.get(&dest.0) {
                if is_arm_fp_phys(dphys) {
                    let fp = arm_fp_name(dphys, ty);
                    self.state
                        .emit_fmt(format_args!("    ldr {}, {}", fp, addr));
                    self.state.reg_cache.invalidate_acc();
                    return true;
                }
            }
            // Unassigned FP dest: load into d0/s0, then store via the FP path.
            let scratch = if ty == IrType::F32 { "s0" } else { "d0" };
            self.state
                .emit_fmt(format_args!("    ldr {}, {}", scratch, addr));
            self.store_float_reg(dest, ty, scratch);
            self.state.reg_cache.invalidate_acc();
            return true;
        }
        // Integer dest with a GP register assignment: load straight into it.
        if let Some(dphys) = self
            .get_phys_reg_for_value(dest.0)
            .filter(|r| !is_arm_fp_phys(*r))
        {
            let instr = match ty {
                IrType::I8 => "ldrsb",
                IrType::U8 => "ldrb",
                IrType::I16 => "ldrsh",
                IrType::U16 => "ldrh",
                IrType::I32 => "ldrsw",
                _ => "ldr",
            };
            // ldrsw only accepts an X-register destination (it sign-extends
            // a word into 64 bits); using the W name is an assembler error.
            // ldrsb/ldrsh accept W (sign-extend within 32 bits), matching the
            // unassigned-dest path below (w0 for ldrsb/ldrsh, x0 for ldrsw).
            // D32 loads through the w view exactly like U32 (zero-extending
            // `ldr wN`); D32 is never FP-homed, so the FP arm above cannot
            // have claimed it.
            let wide = instr == "ldrsw"
                || !matches!(
                    ty,
                    IrType::I8
                        | IrType::U8
                        | IrType::I16
                        | IrType::U16
                        | IrType::I32
                        | IrType::U32
                        | IrType::D32
                );
            let dname = if wide {
                callee_saved_name(dphys)
            } else {
                callee_saved_name_32(dphys)
            };
            self.state
                .emit_fmt(format_args!("    {} {}, {}", instr, dname, addr));
            self.state.reg_cache.invalidate_acc();
            return true;
        }
        // Unassigned integer dest: load into the accumulator, then store.
        let (instr, reg) = match ty {
            IrType::I8 => ("ldrsb", "w0"),
            IrType::U8 => ("ldrb", "w0"),
            IrType::I16 => ("ldrsh", "w0"),
            IrType::U16 => ("ldrh", "w0"),
            IrType::I32 => ("ldrsw", "x0"),
            IrType::U32 | IrType::D32 => ("ldr", "w0"),
            _ => ("ldr", "x0"),
        };
        self.state
            .emit_fmt(format_args!("    {} {}, {}", instr, reg, addr));
        self.store_x0_to_and_release(dest);
        true
    }

    pub(super) fn emit_store_indexed_impl(
        &mut self,
        val: &Operand,
        base: &Value,
        index: &Value,
        shift: u8,
        ty: IrType,
    ) -> bool {
        let Some(addr) = self.indexed_addr(base, index, shift, ty) else {
            return false;
        };
        // FP value with an FP register assignment: store it directly.
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let Operand::Value(v) = val {
                if let Some(&sphys) = self.reg_assignments.get(&v.0) {
                    if is_arm_fp_phys(sphys) {
                        let fp = arm_fp_name(sphys, ty);
                        self.state
                            .emit_fmt(format_args!("    str {}, {}", fp, addr));
                        self.state.reg_cache.invalidate_acc();
                        return true;
                    }
                }
            }
        }
        // Integer value with a GP register assignment: store it directly.
        if let Operand::Value(v) = val {
            if let Some(sphys) = self
                .get_phys_reg_for_value(v.0)
                .filter(|r| !is_arm_fp_phys(*r))
            {
                // D32 stores through the w view exactly like U32; D32 is
                // never FP-homed, so the FP arm above cannot have claimed it.
                let wide = !matches!(
                    ty,
                    IrType::I8
                        | IrType::U8
                        | IrType::I16
                        | IrType::U16
                        | IrType::I32
                        | IrType::U32
                        | IrType::D32
                );
                let sname = if wide {
                    callee_saved_name(sphys)
                } else {
                    callee_saved_name_32(sphys)
                };
                let instr = match ty {
                    IrType::I8 | IrType::U8 => "strb",
                    IrType::I16 | IrType::U16 => "strh",
                    _ => "str",
                };
                self.state
                    .emit_fmt(format_args!("    {} {}, {}", instr, sname, addr));
                self.state.reg_cache.invalidate_acc();
                return true;
            }
        }
        // Constant-zero stores go through the zero register — no
        // per-iteration `mov x0, #0` materialization (sieve's marking
        // loop). Decimal zero-bit-patterns ride along: `D32(0)`/`D64(0)`
        // carry the exact zero bits, so `str wzr`/`str xzr` are exact.
        if let Operand::Const(c) = val {
            let is_zero = matches!(c, IrConst::Zero)
                || matches!(
                    c,
                    IrConst::I8(0)
                        | IrConst::I16(0)
                        | IrConst::I32(0)
                        | IrConst::I64(0)
                        | IrConst::D32(0)
                        | IrConst::D64(0)
                );
            if is_zero {
                let (instr, zr) = match ty {
                    IrType::I8 | IrType::U8 => ("strb", "wzr"),
                    IrType::I16 | IrType::U16 => ("strh", "wzr"),
                    IrType::I32 | IrType::U32 | IrType::D32 => ("str", "wzr"),
                    IrType::I64 | IrType::U64 | IrType::Ptr | IrType::D64 => ("str", "xzr"),
                    _ => ("", ""),
                };
                if !instr.is_empty() {
                    self.state
                        .emit_fmt(format_args!("    {} {}, {}", instr, zr, addr));
                    return true;
                }
            }
        }
        // General path: materialize the value, then store.
        self.operand_to_x0(val);
        match ty {
            IrType::F32 => {
                self.state.emit("    fmov s0, w0");
                self.state.emit_fmt(format_args!("    str s0, {}", addr));
            }
            IrType::F64 => {
                self.state.emit("    fmov d0, x0");
                self.state.emit_fmt(format_args!("    str d0, {}", addr));
            }
            IrType::I8 | IrType::U8 => self.state.emit_fmt(format_args!("    strb w0, {}", addr)),
            IrType::I16 | IrType::U16 => self.state.emit_fmt(format_args!("    strh w0, {}", addr)),
            IrType::I32 | IrType::U32 | IrType::D32 => {
                self.state.emit_fmt(format_args!("    str w0, {}", addr))
            }
            _ => self.state.emit_fmt(format_args!("    str x0, {}", addr)),
        }
        self.state.reg_cache.invalidate_acc();
        true
    }

    // ---- Store/Load overrides ----

    pub(super) fn emit_store_impl(&mut self, val: &Operand, ptr: &Value, ty: IrType) {
        if ty == IrType::F128 {
            crate::backend::f128_softfloat::f128_emit_store(self, val, ptr);
            return;
        }
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let Operand::Value(v) = val {
                if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    if is_arm_fp_phys(phys) {
                        let fp = arm_fp_name(phys, ty);
                        if let Some(addr) = self.state.resolve_slot_addr(ptr.0) {
                            match addr {
                                SlotAddr::OverAligned(slot, id) => {
                                    self.emit_alloca_aligned_addr_impl(slot, id);
                                    self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                }
                                SlotAddr::Direct(slot) => self.emit_store_to_sp(&fp, slot.0, "str"),
                                SlotAddr::Indirect(slot) => {
                                    self.emit_load_ptr_from_slot_impl(slot, ptr.0);
                                    self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                }
                                SlotAddr::Reg(reg) => self.state.emit_fmt(format_args!(
                                    "    str {}, [{}]",
                                    fp,
                                    callee_saved_name(reg)
                                )),
                            }
                            return;
                        }
                    }
                }
            }
        }
        if crate::backend::generation::is_i128_type(ty) {
            // U128-carrier store. When the stored value is a tracked
            // full-precision F128 source (e.g. an F128Neg/F128Fabs result
            // consumed by a U128-typed store), the destination slot ends up
            // holding the full 16 bytes — record it so later F128 paths can
            // read them instead of degrading to the f64-extend fallback.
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
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let Some(&phys) = self.reg_assignments.get(&dest.0) {
                if is_arm_fp_phys(phys) {
                    let fp = arm_fp_name(phys, ty);
                    if let Some(addr) = self.state.resolve_slot_addr(ptr.0) {
                        match addr {
                            SlotAddr::OverAligned(slot, id) => {
                                self.emit_alloca_aligned_addr_impl(slot, id);
                                self.state.emit_fmt(format_args!("    ldr {}, [x9]", fp));
                            }
                            SlotAddr::Direct(slot) => self.emit_load_from_sp(&fp, slot.0, "ldr"),
                            SlotAddr::Indirect(slot) => {
                                self.emit_load_ptr_from_slot_impl(slot, ptr.0);
                                self.state.emit_fmt(format_args!("    ldr {}, [x9]", fp));
                            }
                            SlotAddr::Reg(reg) => self.state.emit_fmt(format_args!(
                                "    ldr {}, [{}]",
                                fp,
                                callee_saved_name(reg)
                            )),
                        }
                        return;
                    }
                }
            }
        }
        if crate::backend::generation::is_i128_type(ty) {
            // U128-carrier load: the 16 raw bytes land in dest's own slot,
            // so dest is a full-precision F128 source. Without this, an
            // F128Neg/F128Fabs/F128Copysign operand staging on a freshly
            // loaded _Float128 value degraded to the f64-extend fallback
            // and produced -0.0 for -(-1.5F128)-shaped code.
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
        // Integer constant-zero stores use the zero register — no x0
        // materialization (`mov x0, #0` per store in e.g. sieve's marking loop).
        if let Operand::Const(c) = val {
            // Decimal zero-bit-patterns (`D32(0)`/`D64(0)` carry the exact
            // zero bits by construction) store through the zero register
            // exactly like their integer carrier twins.
            let is_zero = matches!(c, IrConst::Zero)
                || matches!(
                    c,
                    IrConst::I8(0)
                        | IrConst::I16(0)
                        | IrConst::I32(0)
                        | IrConst::I64(0)
                        | IrConst::D32(0)
                        | IrConst::D64(0)
                );
            if is_zero {
                let width_ok = matches!(
                    ty,
                    IrType::I8
                        | IrType::U8
                        | IrType::I16
                        | IrType::U16
                        | IrType::I32
                        | IrType::U32
                        | IrType::I64
                        | IrType::U64
                        | IrType::Ptr
                        | IrType::D32
                        | IrType::D64
                );
                if width_ok {
                    if let Some(addr) = self.state.resolve_slot_addr(base.0) {
                        let zr = if matches!(
                            ty,
                            IrType::I64 | IrType::U64 | IrType::Ptr | IrType::D64
                        ) {
                            "xzr"
                        } else {
                            "wzr"
                        };
                        let store_instr = self.store_instr_for_type_impl(ty);
                        match addr {
                            SlotAddr::OverAligned(slot, id) => {
                                self.emit_alloca_aligned_addr_impl(slot, id);
                                self.emit_add_offset_to_addr_reg_impl(offset);
                                self.state
                                    .emit_fmt(format_args!("    {} {}, [x9]", store_instr, zr));
                            }
                            SlotAddr::Direct(slot) => {
                                let folded_slot = StackSlot(slot.0 + offset);
                                self.emit_store_to_sp(zr, folded_slot.0, store_instr);
                            }
                            SlotAddr::Indirect(slot) => {
                                self.emit_load_ptr_from_slot_impl(slot, base.0);
                                if offset != 0 {
                                    self.emit_add_offset_to_addr_reg_impl(offset);
                                }
                                self.state
                                    .emit_fmt(format_args!("    {} {}, [x9]", store_instr, zr));
                            }
                            SlotAddr::Reg(reg) => {
                                self.emit_gp_reg_base_store(zr, reg, offset, ty);
                            }
                        }
                        return;
                    }
                }
            }
        }
        // FP value with a register assignment: store the d/s register directly,
        // folding the constant offset into the addressing mode when encodable.
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let Operand::Value(v) = val {
                if let Some(&phys) = self.reg_assignments.get(&v.0) {
                    if is_arm_fp_phys(phys) {
                        let fp = arm_fp_name(phys, ty);
                        let addr = self.state.resolve_slot_addr(base.0);
                        if let Some(addr) = addr {
                            let scale: i64 = if ty == IrType::F32 { 4 } else { 8 };
                            match addr {
                                SlotAddr::OverAligned(slot, id) => {
                                    self.emit_alloca_aligned_addr_impl(slot, id);
                                    self.emit_add_offset_to_addr_reg_impl(offset);
                                    self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                }
                                SlotAddr::Direct(slot) => {
                                    let folded_slot = StackSlot(slot.0 + offset);
                                    self.emit_store_to_sp(&fp, folded_slot.0, "str");
                                }
                                SlotAddr::Indirect(slot) => {
                                    self.emit_load_ptr_from_slot_impl(slot, base.0);
                                    if offset == 0 {
                                        self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                    } else if offset > 0
                                        && offset % scale == 0
                                        && offset / scale <= 4095
                                    {
                                        self.state.emit_fmt(format_args!(
                                            "    str {}, [x9, #{}]",
                                            fp, offset
                                        ));
                                    } else if (-256..=255).contains(&offset) {
                                        self.state.emit_fmt(format_args!(
                                            "    stur {}, [x9, #{}]",
                                            fp, offset
                                        ));
                                    } else {
                                        self.emit_add_offset_to_addr_reg_impl(offset);
                                        self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                    }
                                }
                                SlotAddr::Reg(reg) => {
                                    let r = callee_saved_name(reg);
                                    if offset == 0 {
                                        self.state
                                            .emit_fmt(format_args!("    str {}, [{}]", fp, r));
                                    } else if offset > 0
                                        && offset % scale == 0
                                        && offset / scale <= 4095
                                    {
                                        self.state.emit_fmt(format_args!(
                                            "    str {}, [{}, #{}]",
                                            fp, r, offset
                                        ));
                                    } else if (-256..=255).contains(&offset) {
                                        self.state.emit_fmt(format_args!(
                                            "    stur {}, [{}, #{}]",
                                            fp, r, offset
                                        ));
                                    } else {
                                        self.emit_reg_to_addr(reg);
                                        if offset != 0 {
                                            self.emit_add_offset_to_addr_reg_impl(offset);
                                        }
                                        self.state.emit_fmt(format_args!("    str {}, [x9]", fp));
                                    }
                                }
                            }
                            return;
                        }
                    }
                }
            }
        }
        if let Operand::Value(v) = val
            && !self.state.is_alloca(v.0)
            && let Some(&vp) = self.reg_assignments.get(&v.0)
            && !is_arm_fp_phys(vp)
            && let Some(SlotAddr::Reg(base_reg)) = self.state.resolve_slot_addr(base.0)
        {
            let vreg = if matches!(
                ty,
                IrType::I64 | IrType::U64 | IrType::Ptr | IrType::F64 | IrType::D64
            ) {
                callee_saved_name(vp)
            } else {
                callee_saved_name_32(vp)
            };
            self.emit_gp_reg_base_store(vreg, base_reg, offset, ty);
            return;
        }
        self.operand_to_x0(val);
        let addr = self.state.resolve_slot_addr(base.0);
        if let Some(addr) = addr {
            let store_instr = self.store_instr_for_type_impl(ty);
            match addr {
                SlotAddr::OverAligned(slot, id) => {
                    self.state.emit("    mov x1, x0");
                    self.emit_alloca_aligned_addr_impl(slot, id);
                    self.emit_add_offset_to_addr_reg_impl(offset);
                    let reg = Self::reg_for_type("x1", ty);
                    self.state
                        .emit_fmt(format_args!("    {} {}, [x9]", store_instr, reg));
                }
                SlotAddr::Direct(slot) => {
                    let folded_slot = StackSlot(slot.0 + offset);
                    let reg = Self::reg_for_type("x0", ty);
                    self.emit_store_to_sp(reg, folded_slot.0, store_instr);
                }
                SlotAddr::Indirect(slot) => {
                    self.state.emit("    mov x1, x0");
                    self.emit_load_ptr_from_slot_impl(slot, base.0);
                    if offset != 0 {
                        self.emit_add_offset_to_addr_reg_impl(offset);
                    }
                    let reg = Self::reg_for_type("x1", ty);
                    self.state
                        .emit_fmt(format_args!("    {} {}, [x9]", store_instr, reg));
                }
                SlotAddr::Reg(addr) => {
                    let reg = Self::reg_for_type("x0", ty);
                    self.emit_gp_reg_base_store(reg, addr, offset, ty);
                }
            }
        }
    }

    fn emit_gp_reg_base_store(
        &mut self,
        src_reg: &str,
        base_phys: crate::backend::regalloc::PhysReg,
        offset: i64,
        ty: IrType,
    ) {
        let base_name = callee_saved_name(base_phys);
        let (scaled_mnem, unscaled_mnem, scale): (&str, &str, i64) = match ty {
            IrType::I8 | IrType::U8 => ("strb", "sturb", 1),
            IrType::I16 | IrType::U16 => ("strh", "sturh", 2),
            IrType::I32 | IrType::U32 | IrType::F32 | IrType::D32 => ("str", "stur", 4),
            _ => ("str", "stur", 8),
        };
        if offset == 0 {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}]",
                scaled_mnem, src_reg, base_name
            ));
        } else if offset > 0 && offset % scale == 0 && offset / scale <= 4095 {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                scaled_mnem, src_reg, base_name, offset
            ));
        } else if (-256..=255).contains(&offset) {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                unscaled_mnem, src_reg, base_name, offset
            ));
        } else {
            let staged = if src_reg == "x0" {
                self.state.emit("    mov x1, x0");
                "x1"
            } else if src_reg == "w0" {
                self.state.emit("    mov w1, w0");
                "w1"
            } else {
                src_reg
            };
            self.emit_reg_to_addr(base_phys);
            self.emit_add_offset_to_addr_reg_impl(offset);
            self.state
                .emit_fmt(format_args!("    {} {}, [x9]", scaled_mnem, staged));
        }
    }

    fn emit_gp_reg_base_load(
        &mut self,
        dest: &Value,
        base_phys: crate::backend::regalloc::PhysReg,
        offset: i64,
        ty: IrType,
    ) {
        let base_name = callee_saved_name(base_phys);
        let (scaled_mnem, unscaled_mnem, scale, wide): (&str, &str, i64, bool) = match ty {
            // Signed sub-64-bit loads must sign-extend into the 64-bit `x`
            // destination (matching `arm_parse_load`); writing `w` would zero
            // bits 32..63 and break 64-bit consumers of narrow signed values.
            IrType::I8 => ("ldrsb", "ldursb", 1, true),
            IrType::U8 => ("ldrb", "ldurb", 1, false),
            IrType::I16 => ("ldrsh", "ldursh", 2, true),
            IrType::U16 => ("ldrh", "ldurh", 2, false),
            IrType::I32 => ("ldrsw", "ldursw", 4, true),
            IrType::U32 | IrType::F32 | IrType::D32 => ("ldr", "ldur", 4, false),
            _ => ("ldr", "ldur", 8, true),
        };
        let direct_gp = self
            .reg_assignments
            .get(&dest.0)
            .copied()
            .filter(|r| !is_arm_fp_phys(*r));
        let dst_name = match direct_gp {
            Some(dp) if wide => callee_saved_name(dp),
            Some(dp) => callee_saved_name_32(dp),
            None if wide => "x0",
            None => "w0",
        };
        if offset == 0 {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}]",
                scaled_mnem, dst_name, base_name
            ));
        } else if offset > 0 && offset % scale == 0 && offset / scale <= 4095 {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                scaled_mnem, dst_name, base_name, offset
            ));
        } else if (-256..=255).contains(&offset) {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                unscaled_mnem, dst_name, base_name, offset
            ));
        } else {
            self.emit_reg_to_addr(base_phys);
            self.emit_add_offset_to_addr_reg_impl(offset);
            self.state
                .emit_fmt(format_args!("    {} {}, [x9]", scaled_mnem, dst_name));
        }
        if direct_gp.is_some() {
            self.state.reg_cache.invalidate_acc();
        } else {
            self.store_x0_to(dest);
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
        if matches!(ty, IrType::F32 | IrType::F64) {
            if let (Some(&dest_phys), Some(&base_phys)) = (
                self.reg_assignments.get(&dest.0),
                self.reg_assignments.get(&base.0),
            ) {
                if is_arm_fp_phys(dest_phys) && !is_arm_fp_phys(base_phys) {
                    let fp = arm_fp_name(dest_phys, ty);
                    let base_reg = callee_saved_name(base_phys);
                    let scale = if ty == IrType::F32 { 4 } else { 8 };
                    if offset == 0 {
                        self.state
                            .emit_fmt(format_args!("    ldr {}, [{}]", fp, base_reg));
                    } else if offset > 0 && offset % scale == 0 && offset / scale <= 4095 {
                        self.state
                            .emit_fmt(format_args!("    ldr {}, [{}, #{}]", fp, base_reg, offset));
                    } else if (-256..=255).contains(&offset) {
                        self.state
                            .emit_fmt(format_args!("    ldur {}, [{}, #{}]", fp, base_reg, offset));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    mov x9, {}", base_reg));
                        self.emit_add_offset_to_addr_reg_impl(offset);
                        self.state.emit_fmt(format_args!("    ldr {}, [x9]", fp));
                    }
                    return;
                }
            }
        }
        let addr = self.state.resolve_slot_addr(base.0);
        if let Some(addr) = addr {
            let load_instr = self.load_instr_for_type_impl(ty);
            match addr {
                SlotAddr::OverAligned(slot, id) => {
                    self.emit_alloca_aligned_addr_impl(slot, id);
                    self.emit_add_offset_to_addr_reg_impl(offset);
                    let (actual_instr, dest_reg) = Self::arm_parse_load(load_instr);
                    self.state
                        .emit_fmt(format_args!("    {} {}, [x9]", actual_instr, dest_reg));
                }
                SlotAddr::Direct(slot) => {
                    let folded_slot = StackSlot(slot.0 + offset);
                    let (actual_instr, dest_reg) = Self::arm_parse_load(load_instr);
                    self.emit_load_from_sp(dest_reg, folded_slot.0, actual_instr);
                }
                SlotAddr::Indirect(slot) => {
                    self.emit_load_ptr_from_slot_impl(slot, base.0);
                    if offset != 0 {
                        self.emit_add_offset_to_addr_reg_impl(offset);
                    }
                    let (i, d) = Self::arm_parse_load(load_instr);
                    self.state.emit_fmt(format_args!("    {} {}, [x9]", i, d));
                }
                SlotAddr::Reg(reg) => {
                    self.emit_gp_reg_base_load(dest, reg, offset, ty);
                    return;
                }
            }
            self.store_x0_to(dest);
        }
    }

    pub(super) fn emit_typed_store_to_slot_impl(
        &mut self,
        instr: &'static str,
        ty: IrType,
        slot: StackSlot,
    ) {
        let reg = Self::reg_for_type("x0", ty);
        self.emit_store_to_sp(reg, slot.0, instr);
    }

    pub(super) fn emit_typed_load_from_slot_impl(&mut self, instr: &'static str, slot: StackSlot) {
        let (actual_instr, dest_reg) = Self::arm_parse_load(instr);
        self.emit_load_from_sp(dest_reg, slot.0, actual_instr);
    }

    pub(super) fn emit_load_ptr_from_slot_impl(&mut self, slot: StackSlot, val_id: u32) {
        if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    mov x9, {}", reg_name));
        } else {
            self.emit_load_from_sp("x9", slot.0, "ldr");
        }
    }

    pub(super) fn emit_typed_store_indirect_impl(&mut self, instr: &'static str, ty: IrType) {
        // emit_store_default loads the pointer into x9 first and the value into
        // the accumulator (x0) second.  Using x1 here stores an unrelated value
        // for globals, heap fields, and all other indirect destinations.
        let reg = Self::reg_for_type("x0", ty);
        self.state
            .emit_fmt(format_args!("    {} {}, [x9]", instr, reg));
    }

    pub(super) fn emit_typed_load_indirect_impl(&mut self, instr: &'static str) {
        let (actual_instr, dest_reg) = Self::arm_parse_load(instr);
        self.state
            .emit_fmt(format_args!("    {} {}, [x9]", actual_instr, dest_reg));
    }

    pub(super) fn emit_add_offset_to_addr_reg_impl(&mut self, offset: i64) {
        if (0..=4095).contains(&offset) {
            self.state
                .emit_fmt(format_args!("    add x9, x9, #{}", offset));
        } else if offset < 0 && (-offset) <= 4095 {
            self.state
                .emit_fmt(format_args!("    sub x9, x9, #{}", -offset));
        } else {
            self.load_large_imm("x17", offset);
            self.state.emit("    add x9, x9, x17");
        }
    }

    pub(super) fn emit_slot_addr_to_secondary_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("x1", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    mov x1, {}", reg_name));
        } else {
            self.emit_load_from_sp("x1", slot.0, "ldr");
        }
    }

    pub(super) fn emit_gep_direct_const_impl(&mut self, slot: StackSlot, offset: i64) {
        let folded = slot.0 + offset;
        self.emit_add_sp_offset("x0", folded);
    }

    pub(super) fn emit_gep_indirect_const_impl(
        &mut self,
        slot: StackSlot,
        offset: i64,
        val_id: u32,
    ) {
        if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    mov x0, {}", reg_name));
        } else {
            self.emit_load_from_sp("x0", slot.0, "ldr");
        }
        if offset != 0 {
            self.emit_add_imm_to_acc_impl(offset);
        }
    }

    pub(super) fn emit_add_imm_to_acc_impl(&mut self, imm: i64) {
        if (0..=4095).contains(&imm) {
            self.state
                .emit_fmt(format_args!("    add x0, x0, #{}", imm));
        } else if imm < 0 && (-imm) <= 4095 {
            self.state
                .emit_fmt(format_args!("    sub x0, x0, #{}", -imm));
        } else {
            self.emit_load_imm64("x1", imm);
            self.state.emit("    add x0, x0, x1");
        }
    }

    pub(super) fn emit_round_up_acc_to_16_impl(&mut self) {
        self.state.emit("    add x0, x0, #15");
        self.state.emit("    and x0, x0, #-16");
    }

    pub(super) fn emit_sub_sp_by_acc_impl(&mut self) {
        if self.state.stack_clash_protection {
            let loop_lbl = self.state.fresh_label("dalloca_probe");
            let rem_lbl = self.state.fresh_label("dalloca_rem");
            let done_lbl = self.state.fresh_label("dalloca_done");
            self.state.emit_fmt(format_args!("{}:", loop_lbl));
            self.state.emit("    cmp x0, #4096");
            self.state.emit_fmt(format_args!("    b.lo {}", rem_lbl));
            self.state.emit("    sub sp, sp, #4096");
            self.state.emit("    str xzr, [sp]");
            self.state.emit("    sub x0, x0, #4096");
            self.state.emit_fmt(format_args!("    b {}", loop_lbl));
            self.state.emit_fmt(format_args!("{}:", rem_lbl));
            self.state
                .emit_fmt(format_args!("    cbz x0, {}", done_lbl));
            self.state.emit("    sub sp, sp, x0");
            self.state.emit("    str xzr, [sp]");
            self.state.emit_fmt(format_args!("{}:", done_lbl));
        } else {
            self.state.emit("    sub sp, sp, x0");
        }
    }

    pub(super) fn emit_mov_sp_to_acc_impl(&mut self) {
        self.state.emit("    mov x0, sp");
    }

    pub(super) fn emit_mov_acc_to_sp_impl(&mut self) {
        self.state.emit("    mov sp, x0");
    }

    pub(super) fn emit_align_acc_impl(&mut self, align: usize) {
        self.state
            .emit_fmt(format_args!("    add x0, x0, #{}", align - 1));
        self.state
            .emit_fmt(format_args!("    and x0, x0, #{}", -(align as i64)));
    }

    pub(super) fn emit_memcpy_load_dest_addr_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("x9", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    mov x9, {}", reg_name));
        } else {
            self.emit_load_from_sp("x9", slot.0, "ldr");
        }
        // Preserve destination across subsequent source-address resolution,
        // which also uses x9 as its accumulator. emit_memcpy_store_src_from_acc
        // restores x9 from x11 after moving the source into x10.
        self.state.emit("    mov x11, x9");
    }

    pub(super) fn emit_memcpy_load_src_addr_impl(
        &mut self,
        slot: StackSlot,
        is_alloca: bool,
        val_id: u32,
    ) {
        if is_alloca {
            self.emit_alloca_addr("x10", val_id, slot.0);
        } else if let Some(&reg) = self.reg_assignments.get(&val_id) {
            let reg_name = callee_saved_name(reg);
            self.state
                .emit_fmt(format_args!("    mov x10, {}", reg_name));
        } else {
            self.emit_load_from_sp("x10", slot.0, "ldr");
        }
    }

    pub(super) fn emit_alloca_aligned_addr_impl(&mut self, slot: StackSlot, val_id: u32) {
        self.emit_alloca_addr("x9", val_id, slot.0);
    }

    pub(super) fn emit_alloca_aligned_addr_to_acc_impl(&mut self, slot: StackSlot, val_id: u32) {
        self.emit_alloca_addr("x0", val_id, slot.0);
        self.state.reg_cache.invalidate_acc();
    }

    pub(super) fn emit_memcpy_impl_impl(&mut self, mut size: usize) {
        // Struct assignments are overwhelmingly small fixed-size copies.  A
        // byte-at-a-time runtime loop is especially costly when the copy sits
        // in a hot loop, so use AArch64 pair transfers: unrolled up to 256
        // bytes, a post-indexed pair loop beyond (AArch64 normal memory takes
        // unaligned accesses).  x9 is the destination and x10 the source;
        // x11 counts, x12/x13 are reserved codegen scratch registers.
        let mut offset = 0usize;
        if size <= 256 {
            while offset + 16 <= size {
                self.state
                    .emit_fmt(format_args!("    ldp x12, x13, [x10, #{}]", offset));
                self.state
                    .emit_fmt(format_args!("    stp x12, x13, [x9, #{}]", offset));
                offset += 16;
            }
        } else {
            // The loop advances x9/x10, so the tail addresses from offset 0.
            let label_id = self.state.next_label_id();
            let loop_label = format!(".Lmemcpy_loop_{}", label_id);
            self.load_large_imm("x11", (size / 16) as i64);
            self.state.emit_fmt(format_args!("{}:", loop_label));
            self.state.emit("    ldp x12, x13, [x10], #16");
            self.state.emit("    stp x12, x13, [x9], #16");
            self.state.emit("    subs x11, x11, #1");
            self.state.emit_fmt(format_args!("    b.ne {}", loop_label));
            size %= 16;
        }
        for (width, load, store, reg) in [
            (8, "ldr", "str", "x12"),
            (4, "ldr", "str", "w12"),
            (2, "ldrh", "strh", "w12"),
            (1, "ldrb", "strb", "w12"),
        ] {
            if offset + width <= size {
                self.state
                    .emit_fmt(format_args!("    {} {}, [x10, #{}]", load, reg, offset));
                self.state
                    .emit_fmt(format_args!("    {} {}, [x9, #{}]", store, reg, offset));
                offset += width;
            }
        }
    }
}
