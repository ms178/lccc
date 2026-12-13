//! ArmCodegen: ALU operations (integer arithmetic, bitwise, unary).

use super::emit::{
    ArmCodegen, arm_alu_mnemonic, callee_saved_name, callee_saved_name_32, is_arm_fp_phys,
};
use crate::common::types::IrType;
use crate::ir::reexports::{IrBinOp, IrConst, Operand, Value};

/// How `emit_mul_by_shift_add` computes `x * c` without a multiplier: at
/// most two single-cycle-class instructions, never a scratch register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MulPlan {
    /// `c = (2^k + 1) << m`: `add d, x, x, lsl #k` (then `lsl d, d, #m`).
    AddShifted { k: u32, m: u32 },
    /// `c = (1 - 2^k) << m`: `sub d, x, x, lsl #k` (then `lsl d, d, #m`).
    SubShifted { k: u32, m: u32 },
    /// `c = 2^k - 1`: `sub d, x, x, lsl #k; neg d, d`.
    ShiftedMinus { k: u32 },
}

/// The shift-and-add plan for multiplying by `c` modulo 2^`width`, if one
/// of at most two instructions exists.  Every plan computes the product
/// modulo 2^`width` exactly, so it replaces `mul` bit for bit in the same
/// register view.  Powers of two (one `lsl`, already a shift by the time
/// they reach the backend), 0 and 1 are left to the generic path.
/// The shifted-register add/sub that forms `x * (2^k + 1)` (or the
/// `1 - 2^k` mirror) from the plan's shift amount.
///
/// `k == 0` is the `c = 2` case — a doubling — and has no `lsl #0` encoding;
/// the unshifted `add d, x, x` says exactly the same thing. Every caller must
/// go through this so the spelling cannot drift between the plain multiply and
/// the fused multiply-add, which each emit the same first instruction.
fn emit_plan_first(
    state: &mut crate::backend::state::CodegenState,
    mnemonic: &str,
    d: &str,
    src: &str,
    k: u32,
) {
    if k == 0 {
        state.emit_fmt(format_args!("    {mnemonic} {d}, {src}, {src}"));
    } else {
        state.emit_fmt(format_args!("    {mnemonic} {d}, {src}, {src}, lsl #{k}"));
    }
}

fn mul_shift_add_plan(c: u64, width: u32) -> Option<MulPlan> {
    let mask = if width == 32 {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    };
    let c = c & mask;
    if c == 0 {
        return None;
    }
    // A power of two has no shifted-register form EXCEPT c = 2, which is
    // `add d, x, x` — one instruction, no register for the constant. That case
    // used to fall through to `mov x2, #2; madd w0, w0, w2, w3` for `x * 2`,
    // where Clang 23.1.7 and GCC both spend the single add. It reaches the
    // `AddShifted { k: 0 }` arm below via `odd - 1 = 0`, which is
    // `2^0`, so only the early return was in the way; the caller spells
    // `k == 0` as `add d, x, x` rather than `add d, x, x, lsl #0`.
    if c == 2 {
        return Some(MulPlan::AddShifted { k: 0, m: 0 });
    }
    if c.is_power_of_two() {
        return None;
    }
    let m = c.trailing_zeros();
    let odd = c >> m;
    // `k` is a shift amount of the shifted-register form: 1..width-1.
    let shift_ok = |k: u32| k >= 1 && k < width;
    if (odd - 1).is_power_of_two() {
        let k = (odd - 1).trailing_zeros();
        if shift_ok(k) {
            return Some(MulPlan::AddShifted { k, m });
        }
    }
    // -c = (2^k - 1) << m  <=>  c = (1 - 2^k) << m (negation keeps the
    // trailing zeros).
    let neg_odd = (c.wrapping_neg() & mask) >> m;
    if neg_odd != mask >> m && (neg_odd + 1).is_power_of_two() {
        let k = (neg_odd + 1).trailing_zeros();
        if shift_ok(k) {
            return Some(MulPlan::SubShifted { k, m });
        }
    }
    if m == 0 && odd != mask && (odd + 1).is_power_of_two() {
        let k = (odd + 1).trailing_zeros();
        if shift_ok(k) {
            return Some(MulPlan::ShiftedMinus { k });
        }
    }
    None
}

/// Whether this backend multiplies an integer of type `ty` by the
/// (sign-extended) constant `c` with ONE shifted-register instruction and
/// no register for `c`: `c = 2^k + 1` (`add d, x, x, lsl #k`) or
/// `c = 1 - 2^k` (`sub d, x, x, lsl #k`), in every view a multiply of that
/// type can be emitted in (the plain multiply uses the W view for
/// `int`/`unsigned` only, the fused multiply-add for every type of at most
/// four bytes, so the narrower types must have the plan in both).
///
/// The loop constant hoist (`passes::int_const_hoist`) leaves such a factor
/// in place: hoisted into a register it turned `x * 3` into `mul` (a
/// multi-cycle op on the single multiply pipe) and `acc + x * 3` into
/// `madd`, where GCC 16.2 and Clang 23.1.5 emit `add x, x, x, lsl #1`.
/// Factors whose plan takes two instructions (`(2^k ± 1) << m`,
/// `2^k - 1`) stay hoisted: with the factor in a register, `madd` is one
/// instruction where the plan is two, the choice Clang makes as well.
pub(crate) fn mul_needs_no_constant(c: u64, ty: IrType) -> bool {
    let one_op = |width: u32| {
        matches!(
            mul_shift_add_plan(c, width),
            Some(MulPlan::AddShifted { m: 0, .. } | MulPlan::SubShifted { m: 0, .. })
        )
    };
    if !ty.is_integer() {
        return false;
    }
    match ty {
        IrType::I32 | IrType::U32 => one_op(32),
        _ if ty.size() == 8 => one_op(64),
        _ if ty.size() < 4 => one_op(32) && one_op(64),
        _ => false,
    }
}

/// An integer constant operand, sign-extended to 64 bits. Products and sums
/// are taken modulo the register width, so only the value modulo 2^width
/// matters and a narrow negative constant keeps its short plan.
fn int_const_bits(op: &Operand) -> Option<u64> {
    match op {
        Operand::Const(IrConst::I8(v)) => Some(i64::from(*v) as u64),
        Operand::Const(IrConst::I16(v)) => Some(i64::from(*v) as u64),
        Operand::Const(IrConst::I32(v)) => Some(i64::from(*v) as u64),
        Operand::Const(IrConst::I64(v)) => Some(*v as u64),
        _ => None,
    }
}

impl ArmCodegen {
    /// True when `op` is a value whose **only** current home is the
    /// accumulator.
    ///
    /// Such a value has no callee-saved register assignment and no stack slot:
    /// the skip-slot optimisation keeps an immediately-consumed value in x0 and
    /// never spills it. Any emission that writes x0 therefore destroys it
    /// irrecoverably — `operand_to_x0` would have nowhere left to reload from.
    fn operand_lives_only_in_acc(&self, op: &Operand) -> bool {
        let Operand::Value(v) = op else {
            return false;
        };
        // `acc_has` is keyed by (value, is_alloca); consult both spellings so
        // an alloca/non-alloca disagreement in the cache cannot hide a value
        // that really is sitting in x0.
        self.state.reg_cache.acc_has(v.0, false) || self.state.reg_cache.acc_has(v.0, true)
    }

    /// Stage several operands into their scratch registers, **accumulator-
    /// resident operands first**.
    ///
    /// Every staging route for a register-less operand goes through x0
    /// (`operand_to_x0` followed by `mov <scratch>, x0`). If two operands need
    /// staging and one of them already lives only in x0, staging the other one
    /// first destroys it: the value has no register assignment and no stack
    /// slot, so the reload has to give up. That is exactly how
    /// `sha256_transform`'s checksum lost its `state[3]` term —
    /// `eor x0, x1, x2, lsl #16` was emitted with `x2` materialised as zero
    /// (BUG-2026-09-09, AArch64 silent miscompile).
    ///
    /// x0 can hold at most one value, so at most one operand is
    /// accumulator-resident; ordering it first is both necessary and
    /// sufficient. The sort is stable, so in the common case (nothing is
    /// accumulator-resident, or the resident operand is already first) the
    /// emitted code is byte-identical to the previous behaviour.
    fn stage_operands_acc_first(
        &mut self,
        pairs: &[(&Operand, &'static str)],
        materialize: &mut dyn FnMut(&mut Self, &Operand, &'static str) -> String,
    ) -> Vec<String> {
        let mut order: Vec<usize> = (0..pairs.len()).collect();
        order.sort_by_key(|&i| !self.operand_lives_only_in_acc(pairs[i].0));
        let mut regs: Vec<Option<String>> = vec![None; pairs.len()];
        for i in order {
            let (op, scratch) = pairs[i];
            regs[i] = Some(materialize(self, op, scratch));
        }
        regs.into_iter()
            .map(|r| r.expect("stage_operands_acc_first stages every operand exactly once"))
            .collect()
    }

    pub(super) fn emit_shifted_logical_impl(
        &mut self,
        shift_op: IrBinOp,
        shift_lhs: &Operand,
        shift_amount: &Operand,
        logical_op: IrBinOp,
        other: &Operand,
        dest: &Value,
        ty: IrType,
    ) {
        let use_32bit = matches!(ty, IrType::I32 | IrType::U32);
        let amount = Self::const_as_imm12(shift_amount)
            .expect("shifted logical fusion requires a constant shift");
        let width = if use_32bit { 32 } else { 64 };
        debug_assert!(amount < width);

        let mut materialize = |this: &mut Self, op: &Operand, scratch: &'static str| -> String {
            // FP-homed integer values must stage through the scratch GPR:
            // callee_saved_name panics on FP register indices (the session-29
            // ICE class). operand_to_x0 handles the fmov correctly.
            if let Some(reg) = this.operand_reg(op).filter(|r| !is_arm_fp_phys(*r)) {
                if use_32bit {
                    callee_saved_name_32(reg).to_string()
                } else {
                    callee_saved_name(reg).to_string()
                }
            } else {
                this.operand_to_x0(op);
                let acc = if use_32bit { "w0" } else { "x0" };
                this.state
                    .emit_fmt(format_args!("    mov {}, {}", scratch, acc));
                scratch.to_string()
            }
        };
        // BUG-2026-09-09: stage whichever operand currently lives only in x0
        // FIRST. Materialising `other` first clobbers x0, and when `shift_lhs`
        // is the skip-slot result of the immediately preceding instruction it
        // has no register and no slot to reload from.
        let scratch_other = if use_32bit { "w1" } else { "x1" };
        let scratch_shifted = if use_32bit { "w2" } else { "x2" };
        let staged = self.stage_operands_acc_first(
            &[(other, scratch_other), (shift_lhs, scratch_shifted)],
            &mut materialize,
        );
        let other_reg = staged[0].clone();
        let shifted_reg = staged[1].clone();
        // An FP-homed integer result is produced in x0 and handed to
        // `store_x0_to` (`fmov dN, x0`): naming an FP index as a general
        // register is the session-29 ICE (`callee_saved_name` rejects it).
        let dest_phys = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r));
        let output = if let Some(reg) = dest_phys {
            if use_32bit {
                callee_saved_name_32(reg)
            } else {
                callee_saved_name(reg)
            }
        } else if use_32bit {
            "w0"
        } else {
            "x0"
        };
        self.state.emit_fmt(format_args!(
            "    {} {}, {}, {}, {} #{}",
            arm_alu_mnemonic(logical_op),
            output,
            other_reg,
            shifted_reg,
            arm_alu_mnemonic(shift_op),
            amount
        ));
        self.state.reg_cache.invalidate_acc();
        if dest_phys.is_none() {
            self.store_x0_to(dest);
        }
    }

    /// `acc + x * c` (or `acc - x * c` when `subtract`) for an integer
    /// constant `c` that has a `mul_shift_add_plan`, in two single-cycle
    /// shifted-register instructions instead of materializing `c` for a
    /// `madd`/`msub` (`mov` plus a 2-5 cycle multiply-accumulate on the one
    /// multiplier pipe of Cortex-A5x/A7x and Neoverse cores). GCC 16.2 and
    /// Clang 23.1.5 emit the same pairs:
    /// * `a + x*3`  -> `add t, x, x, lsl #1; add d, a, t`
    /// * `a + x*6`  -> `add t, x, x, lsl #1; add d, a, t, lsl #1`
    /// * `a + x*7`  -> `sub t, x, x, lsl #3; sub d, a, t` (t = -7x)
    /// * `a - x*c`  is `a + x*(-c)` (`a - x*3` -> `sub t, x, x, lsl #2;
    ///   add d, a, t`)
    /// * a constant addend in -4095..=4095 folds into an `add`/`sub`
    ///   immediate when the plan's own shape is one instruction.
    ///
    /// Every rewrite is the product-plus-addend modulo 2^width in the same
    /// W/X view as the `madd` it replaces, so the result register is bit
    /// for bit what `madd` wrote. Returns false, emitting nothing, when no
    /// factor is such a constant or the shape would need a third
    /// instruction.
    fn emit_fused_mul_by_const_plan(
        &mut self,
        lhs: &Operand,
        rhs: &Operand,
        acc: &Operand,
        dest: &Value,
        ty: IrType,
        subtract: bool,
    ) -> bool {
        /// The addend of the second instruction.
        enum Addend {
            /// `add`/`sub` immediate, `0..=4095` (0 drops the instruction).
            Imm { value: u64, negative: bool },
            /// The register holding the (staged) addend operand.
            Reg(String),
        }
        if !ty.is_integer() || ty.size() > 8 {
            return false;
        }
        // The same view rule as the `madd` path below.
        let use_32bit = ty.size() <= 4;
        let width = if use_32bit { 32 } else { 64 };
        let mask = if use_32bit {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        let (x, c) = match (int_const_bits(lhs), int_const_bits(rhs)) {
            (_, Some(c)) => (lhs, c),
            (Some(c), None) => (rhs, c),
            (None, None) => return false,
        };
        // `x` itself a constant is a fold the IR did not do; leave it.
        if int_const_bits(x).is_some() {
            return false;
        }
        let c = if subtract { c.wrapping_neg() } else { c } & mask;
        let Some(plan) = mul_shift_add_plan(c, width) else {
            return false;
        };
        // Everything that can decline is decided before the first
        // instruction is emitted.
        let imm = match int_const_bits(acc) {
            Some(a) => {
                // Only a plan whose product is a single instruction leaves
                // room for the immediate.
                if !matches!(
                    plan,
                    MulPlan::AddShifted { m: 0, .. } | MulPlan::SubShifted { m: 0, .. }
                ) {
                    return false;
                }
                let a = a & mask;
                let neg = a.wrapping_neg() & mask;
                if a <= 4095 {
                    Some((a, false))
                } else if neg <= 4095 {
                    Some((neg, true))
                } else {
                    return false;
                }
            }
            None if matches!(acc, Operand::Const(_)) => return false,
            None => None,
        };
        let name = |reg: crate::backend::regalloc::PhysReg| {
            if use_32bit {
                callee_saved_name_32(reg)
            } else {
                callee_saved_name(reg)
            }
        };
        let mut materialize = |this: &mut Self, op: &Operand, scratch: &'static str| -> String {
            if let Some(reg) = this.operand_reg(op).filter(|r| !is_arm_fp_phys(*r)) {
                return name(reg).to_string();
            }
            if let Operand::Value(v) = op {
                if !this.state.is_alloca(v.0) {
                    if let Some(slot) = this.state.get_slot(v.0) {
                        this.emit_load_from_sp(scratch, slot.0, "ldr");
                        return scratch.to_string();
                    }
                }
            }
            this.operand_to_x0(op);
            let acc_name = if use_32bit { "w0" } else { "x0" };
            this.state
                .emit_fmt(format_args!("    mov {}, {}", scratch, acc_name));
            scratch.to_string()
        };
        let (x1, x2, x3) = if use_32bit {
            ("w1", "w2", "w3")
        } else {
            ("x1", "x2", "x3")
        };
        let (src, addend) = match imm {
            Some((value, negative)) => (materialize(self, x, x1), Addend::Imm { value, negative }),
            None => {
                // Accumulator-resident operands are captured first
                // (BUG-2026-09-09).
                let staged = self.stage_operands_acc_first(&[(x, x1), (acc, x3)], &mut materialize);
                (staged[0].clone(), Addend::Reg(staged[1].clone()))
            }
        };
        let dest_phys = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r));
        let d = dest_phys.map_or_else(
            || (if use_32bit { "w0" } else { "x0" }).to_string(),
            |reg| name(reg).to_string(),
        );
        // The product goes to `d` unless `d` is the register addend, which
        // the second instruction still has to read.
        let t = match &addend {
            Addend::Reg(a) if *a == d => x2.to_string(),
            _ => d.clone(),
        };
        let (first, k) = match plan {
            MulPlan::AddShifted { k, .. } => ("add", k),
            MulPlan::SubShifted { k, .. } | MulPlan::ShiftedMinus { k } => ("sub", k),
        };
        emit_plan_first(&mut self.state, first, &t, &src, k);
        match addend {
            Addend::Imm { value: 0, .. } => {}
            Addend::Imm { value, negative } => {
                let op = if negative { "sub" } else { "add" };
                self.state
                    .emit_fmt(format_args!("    {op} {d}, {t}, #{value}"));
            }
            Addend::Reg(a) => match plan {
                // t = (2^k + 1)x or (1 - 2^k)x; the plan's `<< m` rides on
                // the add's shifted operand.
                MulPlan::AddShifted { m, .. } | MulPlan::SubShifted { m, .. } => {
                    if m == 0 {
                        self.state.emit_fmt(format_args!("    add {d}, {a}, {t}"));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    add {d}, {a}, {t}, lsl #{m}"));
                    }
                }
                // t = -(2^k - 1)x, so a + c*x = a - t.
                MulPlan::ShiftedMinus { .. } => {
                    self.state.emit_fmt(format_args!("    sub {d}, {a}, {t}"));
                }
            },
        }
        if dest_phys.is_some() {
            self.state.reg_cache.invalidate_acc();
        } else {
            self.store_x0_to(dest);
        }
        true
    }

    pub(super) fn emit_int_fused_mul_add_impl(
        &mut self,
        lhs: &Operand,
        rhs: &Operand,
        acc: &Operand,
        dest: &Value,
        ty: IrType,
    ) {
        if self.emit_fused_mul_by_const_plan(lhs, rhs, acc, dest, ty, false) {
            return;
        }
        let use_32bit = matches!(
            ty,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        );
        let mut materialize = |this: &mut Self, op: &Operand, scratch: &'static str| -> String {
            // FP-homed integer values stage through the scratch GPR, as in
            // `emit_int_fused_mul_sub_impl` (session-29 ICE class).
            if let Some(reg) = this.operand_reg(op).filter(|r| !is_arm_fp_phys(*r)) {
                if use_32bit {
                    callee_saved_name_32(reg).to_string()
                } else {
                    callee_saved_name(reg).to_string()
                }
            } else {
                // Not register-assigned: load stack-homed values directly into
                // the scratch register, avoiding the ldr-into-x0 + mov detour.
                if let Operand::Value(v) = op {
                    if !this.state.is_alloca(v.0) {
                        if let Some(slot) = this.state.get_slot(v.0) {
                            this.emit_load_from_sp(scratch, slot.0, "ldr");
                            return scratch.to_string();
                        }
                    }
                }
                this.operand_to_x0(op);
                let acc_name = if use_32bit { "w0" } else { "x0" };
                this.state
                    .emit_fmt(format_args!("    mov {}, {}", scratch, acc_name));
                scratch.to_string()
            }
        };
        // Same invariant as `emit_shifted_logical_impl`: an operand that lives
        // only in the accumulator must be captured before another operand's
        // staging writes x0 (BUG-2026-09-09 bug class).
        let staged = self.stage_operands_acc_first(
            &[
                (lhs, if use_32bit { "w1" } else { "x1" }),
                (rhs, if use_32bit { "w2" } else { "x2" }),
                (acc, if use_32bit { "w3" } else { "x3" }),
            ],
            &mut materialize,
        );
        let lhs_reg = staged[0].clone();
        let rhs_reg = staged[1].clone();
        let acc_reg = staged[2].clone();
        if let Some(dest_phys) = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r)) {
            let output = if use_32bit {
                callee_saved_name_32(dest_phys)
            } else {
                callee_saved_name(dest_phys)
            };
            self.state.emit_fmt(format_args!(
                "    madd {}, {}, {}, {}",
                output, lhs_reg, rhs_reg, acc_reg
            ));
            self.state.reg_cache.invalidate_acc();
            return;
        }
        let output = if use_32bit { "w0" } else { "x0" };
        self.state.emit_fmt(format_args!(
            "    madd {}, {}, {}, {}",
            output, lhs_reg, rhs_reg, acc_reg
        ));
        self.store_x0_to(dest);
    }

    /// Integer fused multiply-subtract: dest = acc - lhs*rhs (msub).
    /// Same staging discipline as emit_int_fused_mul_add_impl; msub reads
    /// all three sources before writing, so output aliasing is safe.
    pub(super) fn emit_int_fused_mul_sub_impl(
        &mut self,
        lhs: &Operand,
        rhs: &Operand,
        acc: &Operand,
        dest: &Value,
        ty: IrType,
    ) {
        if self.emit_fused_mul_by_const_plan(lhs, rhs, acc, dest, ty, true) {
            return;
        }
        let use_32bit = matches!(
            ty,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        );
        let mut materialize = |this: &mut Self, op: &Operand, scratch: &'static str| -> String {
            // FP-homed integer values stage through the scratch GPR
            // (callee_saved_name panics on FP indices; session-29 class).
            if let Some(reg) = this.operand_reg(op).filter(|r| !is_arm_fp_phys(*r)) {
                if use_32bit {
                    callee_saved_name_32(reg).to_string()
                } else {
                    callee_saved_name(reg).to_string()
                }
            } else {
                if let Operand::Value(v) = op {
                    if !this.state.is_alloca(v.0) {
                        if let Some(slot) = this.state.get_slot(v.0) {
                            this.emit_load_from_sp(scratch, slot.0, "ldr");
                            return scratch.to_string();
                        }
                    }
                }
                this.operand_to_x0(op);
                let acc_name = if use_32bit { "w0" } else { "x0" };
                this.state
                    .emit_fmt(format_args!("    mov {}, {}", scratch, acc_name));
                scratch.to_string()
            }
        };
        let staged = self.stage_operands_acc_first(
            &[
                (lhs, if use_32bit { "w1" } else { "x1" }),
                (rhs, if use_32bit { "w2" } else { "x2" }),
                (acc, if use_32bit { "w3" } else { "x3" }),
            ],
            &mut materialize,
        );
        let lhs_reg = staged[0].clone();
        let rhs_reg = staged[1].clone();
        let acc_reg = staged[2].clone();
        if let Some(dest_phys) = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r)) {
            let output = if use_32bit {
                callee_saved_name_32(dest_phys)
            } else {
                callee_saved_name(dest_phys)
            };
            self.state.emit_fmt(format_args!(
                "    msub {}, {}, {}, {}",
                output, lhs_reg, rhs_reg, acc_reg
            ));
            self.state.reg_cache.invalidate_acc();
            return;
        }
        let output = if use_32bit { "w0" } else { "x0" };
        self.state.emit_fmt(format_args!(
            "    msub {}, {}, {}, {}",
            output, lhs_reg, rhs_reg, acc_reg
        ));
        self.store_x0_to(dest);
    }

    pub(super) fn emit_float_neg_impl(&mut self, ty: IrType) {
        if ty == IrType::F32 {
            self.state.emit("    fmov s0, w0");
            self.state.emit("    fneg s0, s0");
            self.state.emit("    fmov w0, s0");
            self.state.emit("    mov w0, w0"); // zero-extend
        } else {
            self.state.emit("    fmov d0, x0");
            self.state.emit("    fneg d0, d0");
            self.state.emit("    fmov x0, d0");
        }
    }

    pub(super) fn emit_int_neg_impl(&mut self, ty: IrType) {
        // 32-bit forms operate on w0 and zero-extend into x0, matching the
        // I32 home convention used by clz/rev elsewhere in this backend. A
        // 64-bit `neg x0,x0` on a zero-extended U32 would leave 0xFFFFFFFF
        // in the upper half (x86-64 audit, claim 1 — same bug class).
        match ty {
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32 => {
                self.state.emit("    neg w0, w0");
            }
            _ => self.state.emit("    neg x0, x0"),
        }
    }

    pub(super) fn emit_int_not_impl(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32 => {
                self.state.emit("    mvn w0, w0");
            }
            _ => self.state.emit("    mvn x0, x0"),
        }
    }

    pub(super) fn emit_int_clz_impl(&mut self, ty: IrType) {
        if ty == IrType::I32 || ty == IrType::U32 {
            self.state.emit("    clz w0, w0");
        } else {
            self.state.emit("    clz x0, x0");
        }
    }

    pub(super) fn emit_int_ctz_impl(&mut self, ty: IrType) {
        if ty == IrType::I32 || ty == IrType::U32 {
            self.state.emit("    rbit w0, w0");
            self.state.emit("    clz w0, w0");
        } else {
            self.state.emit("    rbit x0, x0");
            self.state.emit("    clz x0, x0");
        }
    }

    pub(super) fn emit_int_bswap_impl(&mut self, ty: IrType) {
        if ty == IrType::I16 || ty == IrType::U16 {
            self.state.emit("    rev w0, w0");
            self.state.emit("    lsr w0, w0, #16");
        } else if ty == IrType::I32 || ty == IrType::U32 {
            self.state.emit("    rev w0, w0");
        } else {
            self.state.emit("    rev x0, x0");
        }
    }

    pub(super) fn emit_int_bitreverse_impl(&mut self, ty: IrType) {
        if ty == IrType::I32 || ty == IrType::U32 {
            self.state.emit("    rbit w0, w0");
        } else {
            self.state.emit("    rbit x0, x0");
        }
    }

    /// Mask a narrow count operand to its own width.
    ///
    /// The count and parity lowerings read whole registers, so a value whose
    /// declared type is narrower than the register must not carry anything
    /// above that type.  Nothing else guarantees it: the emitters normalise a
    /// value when they *materialise* it (a byte load, a parameter spill), not
    /// on every use, and a sign extension fills the register with ones.
    pub(super) fn emit_narrow_count_mask(&mut self, ty: IrType) {
        match ty {
            IrType::I8 | IrType::U8 => self.state.emit("    and w0, w0, #0xff"),
            IrType::I16 | IrType::U16 => self.state.emit("    and w0, w0, #0xffff"),
            _ => {}
        }
    }

    pub(super) fn emit_int_popcount_impl(&mut self, ty: IrType) {
        // Both shapes below count the bits of a whole register -- the byte
        // lanes of `cnt`, or the 32/64-bit SWAR -- so a narrow operand has to
        // lose what its type does not own first.  That is not a formality: a
        // sign-extended `i8` carries 56 ones the count must not see, and the
        // narrow count types are now emitted directly (the frontend's zero
        // extension is gone), so the mask is the only thing standing between a
        // byte count and the wrong answer.
        self.emit_narrow_count_mask(ty);
        if self.general_regs_only {
            // Count within 2-, 4-, then 8-bit lanes. Each byte holds 0..8;
            // multiplying by repeated 0x01 sums the bytes into the top byte
            // without a carry (total <= 64). No data-dependent branch, helper
            // call, memory access, or forbidden FP/SIMD register is needed.
            // x0 is the unary accumulator; x1 is reserved emitter scratch,
            // never an allocated SSA home (ARM_CALLER_SAVED excludes it).
            let narrow = matches!(
                ty,
                IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
            );
            let (r, pairs, nibbles, bytes, ones, shift) = if narrow {
                (
                    "w",
                    "0x55555555",
                    "0x33333333",
                    "0x0f0f0f0f",
                    "0x01010101",
                    24,
                )
            } else {
                (
                    "x",
                    "0x5555555555555555",
                    "0x3333333333333333",
                    "0x0f0f0f0f0f0f0f0f",
                    "0x0101010101010101",
                    56,
                )
            };
            self.state.emit_fmt(format_args!("    lsr {r}1, {r}0, #1"));
            self.state
                .emit_fmt(format_args!("    and {r}1, {r}1, #{pairs}"));
            self.state
                .emit_fmt(format_args!("    sub {r}0, {r}0, {r}1"));
            self.state.emit_fmt(format_args!("    lsr {r}1, {r}0, #2"));
            self.state
                .emit_fmt(format_args!("    and {r}0, {r}0, #{nibbles}"));
            self.state
                .emit_fmt(format_args!("    and {r}1, {r}1, #{nibbles}"));
            self.state
                .emit_fmt(format_args!("    add {r}0, {r}0, {r}1"));
            self.state
                .emit_fmt(format_args!("    add {r}0, {r}0, {r}0, lsr #4"));
            self.state
                .emit_fmt(format_args!("    and {r}0, {r}0, #{bytes}"));
            self.state.emit_fmt(format_args!("    mov {r}1, #{ones}"));
            self.state
                .emit_fmt(format_args!("    mul {r}0, {r}0, {r}1"));
            self.state
                .emit_fmt(format_args!("    lsr {r}0, {r}0, #{shift}"));
            return;
        }
        if matches!(
            ty,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        ) {
            self.state.emit("    fmov s0, w0");
        } else {
            self.state.emit("    fmov d0, x0");
        }
        self.state.emit("    cnt v0.8b, v0.8b");
        // A masked byte occupies lane 0 alone, so `cnt` already left the
        // whole count there and zeroes in lanes 1-7: the across-lanes sum
        // (`uaddlv`, 3-4 cycles on Cortex-A76/Neoverse N1) adds nothing.
        if !matches!(ty, IrType::I8 | IrType::U8) {
            self.state.emit("    uaddlv h0, v0.8b");
        }
        self.state.emit("    fmov w0, s0");
    }

    /// PARITY: the XOR of every bit, as 0 or 1.
    ///
    /// AArch64 has no parity flag, so the reduction has to end in a value.  Two
    /// shapes, by what the target has:
    ///
    /// * With SIMD, the population count is four instructions (`fmov`, `cnt`,
    ///   `uaddlv`, `fmov`; a byte needs no `uaddlv`) and `and #1` is the last
    ///   -- shorter than any fold, so parity stays the count's low bit there.
    /// * Without SIMD (the general-registers-only mode the kernel and
    ///   freestanding targets use) folding to a byte and then reading a table is
    ///   the short form.  Four `eor`s with successive shifts fold 64/32 bits
    ///   down to a nibble (`x ^ x>>k` preserves parity), the nibble indexes the
    ///   16-bit parity table (bit *n* of 0x6996 is the parity of *n*), and the
    ///   result is masked to the 0/1 the builtin returns.  That is seven
    ///   instructions where the SWAR count plus `and #1` is fourteen.
    ///
    /// x1 is the reserved emitter scratch in both shapes, as in the count above.
    pub(super) fn emit_int_parity_impl(&mut self, ty: IrType) {
        let narrow_32 = matches!(
            ty,
            IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16 | IrType::I32 | IrType::U32
        );
        if !self.general_regs_only {
            self.emit_int_popcount_impl(ty);
            self.state.emit("    and w0, w0, #1");
            return;
        }
        self.emit_narrow_count_mask(ty);
        if narrow_32 {
            self.state.emit("    eor w1, w0, w0, lsr #16");
        } else {
            // Fold the high word into the low one first; from here on the
            // reduction is 32 bits wide and w-register arithmetic is right.
            self.state.emit("    eor x1, x0, x0, lsr #32");
            self.state.emit("    eor w1, w1, w1, lsr #16");
        }
        self.state.emit("    eor w1, w1, w1, lsr #8");
        self.state.emit("    eor w1, w1, w1, lsr #4");
        // AArch64 folds both halves of an `eor` in one instruction (the second
        // operand can be shifted), so continuing to bit 0 costs two
        // instructions where the table needs `and #0xf`, a `mov` of 0x6996 and
        // a variable `lsr` -- three.  Six instructions for 32 bits, seven for
        // 64, which is one fewer than the table on both (and one fewer than
        // Clang's 64-bit form).
        self.state.emit("    eor w1, w1, w1, lsr #2");
        self.state.emit("    eor w1, w1, w1, lsr #1");
        // Writing w0 clears the rest of x0, so the 0/1 answer is normalized
        // for both the 32- and the 64-bit result types.
        self.state.emit("    and w0, w1, #1");
    }

    /// `x * c` for an integer constant `c` that `mul_shift_add_plan` covers:
    /// `x * 5` is `add d, x, x, lsl #2` (one instruction, one or two cycles)
    /// where the multiplier path was `mov x0, #5; mul d, x, x0` (two
    /// instructions and the 2-4 cycle multiplier latency).  GCC and Clang
    /// pick the same sequences.  Returns false when no plan applies (and for
    /// every type that is not a scalar integer of at most 64 bits).
    fn emit_mul_by_shift_add(
        &mut self,
        dest: &Value,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
    ) -> bool {
        if !ty.is_integer() || ty.size() > 8 {
            return false;
        }
        let use_32bit = ty == IrType::I32 || ty == IrType::U32;
        let (x, c) = match (int_const_bits(lhs), int_const_bits(rhs)) {
            (_, Some(c)) => (lhs, c),
            (Some(c), None) => (rhs, c),
            (None, None) => return false,
        };
        let width = if use_32bit { 32 } else { 64 };
        let Some(plan) = mul_shift_add_plan(c, width) else {
            return false;
        };
        let name = |reg: crate::backend::regalloc::PhysReg| {
            if use_32bit {
                callee_saved_name_32(reg)
            } else {
                callee_saved_name(reg)
            }
        };
        let acc = if use_32bit { "w0" } else { "x0" };
        let src = match self.operand_reg(x).filter(|r| !is_arm_fp_phys(*r)) {
            Some(reg) => name(reg).to_string(),
            None => {
                self.operand_to_x0(x);
                acc.to_string()
            }
        };
        let dest_phys = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r));
        let d = dest_phys.map_or_else(|| acc.to_string(), |reg| name(reg).to_string());
        // The first instruction reads `src` before it writes `d`, and the
        // second reads only `d`: any aliasing of the two is exact.
        match plan {
            MulPlan::AddShifted { k, m } | MulPlan::SubShifted { k, m } => {
                let mnemonic = if matches!(plan, MulPlan::AddShifted { .. }) {
                    "add"
                } else {
                    "sub"
                };
                emit_plan_first(&mut self.state, mnemonic, &d, &src, k);
                if m > 0 {
                    self.state.emit_fmt(format_args!("    lsl {d}, {d}, #{m}"));
                }
            }
            MulPlan::ShiftedMinus { k } => {
                self.state
                    .emit_fmt(format_args!("    sub {d}, {src}, {src}, lsl #{k}"));
                self.state.emit_fmt(format_args!("    neg {d}, {d}"));
            }
        }
        if dest_phys.is_some() {
            self.state.reg_cache.invalidate_acc();
        } else {
            self.store_x0_to(dest);
        }
        true
    }

    pub(super) fn emit_int_binop_impl(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
    ) {
        let use_32bit = ty == IrType::I32 || ty == IrType::U32;

        if op == IrBinOp::Mul && self.emit_mul_by_shift_add(dest, lhs, rhs, ty) {
            return;
        }

        // Same-block div/rem pair fusion (compute_i686_divrem_pairs with the
        // AArch64 target). The TAIL of a pair emits nothing — its result was
        // stored by the HEAD's sdiv+msub dual-store further up in this block
        // (exactly GCC's shape: one divide, the remainder folded as
        // lhs - q*rhs). Dead tails skip the msub entirely — unlike x86's
        // free dual-output, the msub costs a cycle on AArch64.
        if matches!(
            op,
            IrBinOp::SDiv | IrBinOp::UDiv | IrBinOp::SRem | IrBinOp::URem
        ) {
            if self.divrem_tail_dests.contains(&dest.0) {
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!("[DIVREM-ARM] tail-skip dest={}", dest.0));
                }
                return;
            }
            if let Some(&partner_dest) = self.divrem_head_partners.get(&dest.0) {
                if std::env::var_os("CCC_DEBUG_DIVREM").is_some() {
                    lccc::cli::stderr_line(format_args!(
                        "[DIVREM-ARM] head-emit dest={} op={:?} partner={}",
                        dest.0, op, partner_dest
                    ));
                }
                self.emit_divrem_pair_head_arm(dest, op, lhs, rhs, use_32bit, partner_dest);
                return;
            }
        }

        // Strength reduction: UDiv/URem by power-of-2 constant
        if let Some(shift) = Self::const_as_power_of_2(rhs) {
            if op == IrBinOp::UDiv {
                self.operand_to_x0(lhs);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    lsr w0, w0, #{}", shift));
                } else {
                    self.state
                        .emit_fmt(format_args!("    lsr x0, x0, #{}", shift));
                }
                self.store_x0_to(dest);
                return;
            }
            if op == IrBinOp::URem {
                let mask = (1u64 << shift) - 1;
                if mask == 0 {
                    // `x % 1` is 0.  AArch64 has no all-zero logical
                    // immediate, so `and w0, w0, #0` cannot be encoded
                    // (gcc.c-torture execute/pr53645.c at -O1, a vector
                    // remainder by { 1, 4, 2, 8 } lowered lane by lane).
                    self.state.emit("    mov x0, #0");
                    self.store_x0_to(dest);
                    return;
                }
                self.operand_to_x0(lhs);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    and w0, w0, #{}", mask));
                } else {
                    self.state
                        .emit_fmt(format_args!("    and x0, x0, #{}", mask));
                }
                self.store_x0_to(dest);
                return;
            }
        }

        // Register-direct path. An FP-homed destination (d8-d14 / d16-d31,
        // possible since call-spanning F64 values allocate to the FP pool)
        // cannot take the GP three-operand form — callee_saved_name would
        // panic ("invalid ARM register index", aarch64_fuzz seed 17: an
        // integer BinOp whose result feeds an F64 conversion got an FP
        // home). Fall through to the accumulator path, which stages via
        // x0 and lets store_x0_to fmov into the FP register.
        if let Some(dest_phys) = self.dest_reg(dest).filter(|r| !is_arm_fp_phys(*r)) {
            let dest_name = callee_saved_name(dest_phys);
            let dest_name_32 = callee_saved_name_32(dest_phys);

            if self.emit_bit_op_into(op, dest_phys, lhs, rhs, ty, use_32bit) {
                self.state.reg_cache.invalidate_acc();
                return;
            }

            let is_shift = matches!(op, IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr);
            let is_simple_alu = matches!(
                op,
                IrBinOp::Add
                    | IrBinOp::Sub
                    | IrBinOp::And
                    | IrBinOp::Or
                    | IrBinOp::Xor
                    | IrBinOp::Mul
            ) || is_shift;
            if is_simple_alu {
                let mnemonic = arm_alu_mnemonic(op);
                let lhs_phys = self.operand_reg(lhs).filter(|r| !is_arm_fp_phys(*r));
                // Emit `op dest, lhs, rhs` with lhs either its assigned register
                // (three-operand form, no setup mov) or dest preloaded with lhs.
                macro_rules! emit3 {
                    ($rhs:expr_2021) => {
                        if let Some(lp) = lhs_phys {
                            if use_32bit {
                                let l = callee_saved_name_32(lp);
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, {}, {}",
                                    mnemonic,
                                    dest_name_32,
                                    l,
                                    $rhs(lp, true)
                                ));
                            } else {
                                let l = callee_saved_name(lp);
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, {}, {}",
                                    mnemonic,
                                    dest_name,
                                    l,
                                    $rhs(lp, false)
                                ));
                            }
                        } else {
                            self.operand_to_callee_reg(lhs, dest_phys);
                            if use_32bit {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, {}, {}",
                                    mnemonic,
                                    dest_name_32,
                                    dest_name_32,
                                    $rhs(dest_phys, true)
                                ));
                            } else {
                                self.state.emit_fmt(format_args!(
                                    "    {} {}, {}, {}",
                                    mnemonic,
                                    dest_name,
                                    dest_name,
                                    $rhs(dest_phys, false)
                                ));
                            }
                        }
                    };
                }

                if matches!(op, IrBinOp::Add | IrBinOp::Sub) {
                    if let Some(imm) = Self::const_as_imm12(rhs) {
                        emit3!(|_, _| format!("#{}", imm));
                        self.state.reg_cache.invalidate_acc();
                        return;
                    }
                }

                if matches!(op, IrBinOp::And | IrBinOp::Or | IrBinOp::Xor) {
                    let width = if use_32bit { 32 } else { 64 };
                    if let Some(imm) = Self::const_as_logical_imm(rhs, width) {
                        emit3!(|_, _| format!("#{:#x}", imm));
                        self.state.reg_cache.invalidate_acc();
                        return;
                    }
                }

                // AArch64 encodes a constant shift directly in the instruction.
                // Keeping the value in its assigned register avoids several moves
                // through x0/x1/x2 for the common C bit-manipulation idiom.
                if is_shift {
                    if let Some(imm) = Self::const_as_imm12(rhs) {
                        let width = if use_32bit { 32 } else { 64 };
                        if imm < width {
                            emit3!(|_, _| format!("#{}", imm));
                            self.state.reg_cache.invalidate_acc();
                            return;
                        }
                    }
                }

                let rhs_phys = self.operand_reg(rhs).filter(|r| !is_arm_fp_phys(*r));
                // Regalloc can assign two values whose lifetime endpoints meet
                // to the same register. If they are then used by the SAME
                // instruction, the later definition has overwritten the older
                // value in that register (AArch64 torture 20120919-1: `s +=
                // pi[i]` became `add w5,w5,w5`).  Repair this rare boundary
                // case locally by reloading one operand from its stack home
                // into x0/w0 and using the three-operand form. This preserves
                // the aggressive allocator's half-open handoff policy while
                // keeping same-instruction uses correct.
                if let (Operand::Value(lv), Operand::Value(rv), Some(lp), Some(rp)) =
                    (lhs, rhs, lhs_phys, rhs_phys)
                {
                    if lv.0 != rv.0 && lp.0 == rp.0 {
                        let scratch = if use_32bit { "w0" } else { "x0" };
                        if let Some(slot) = self.state.get_slot(lv.0) {
                            self.emit_load_from_sp(scratch, slot.0, "ldr");
                            let r = if use_32bit {
                                callee_saved_name_32(rp)
                            } else {
                                callee_saved_name(rp)
                            };
                            let out = if use_32bit { dest_name_32 } else { dest_name };
                            self.state.emit_fmt(format_args!(
                                "    {} {}, {}, {}",
                                mnemonic, out, scratch, r
                            ));
                            self.state.reg_cache.invalidate_acc();
                            return;
                        }
                        if let Some(slot) = self.state.get_slot(rv.0) {
                            self.emit_load_from_sp(scratch, slot.0, "ldr");
                            let l = if use_32bit {
                                callee_saved_name_32(lp)
                            } else {
                                callee_saved_name(lp)
                            };
                            let out = if use_32bit { dest_name_32 } else { dest_name };
                            self.state.emit_fmt(format_args!(
                                "    {} {}, {}, {}",
                                mnemonic, out, l, scratch
                            ));
                            self.state.reg_cache.invalidate_acc();
                            return;
                        }
                    }
                }
                if let Some(rp) = rhs_phys {
                    let rhs_name = if use_32bit {
                        callee_saved_name_32(rp)
                    } else {
                        callee_saved_name(rp)
                    };
                    if rp.0 == dest_phys.0 {
                        // rhs lives in dest's home. The three-operand form
                        // `op dest, lhs, rhs` reads rhs AFTER dest is written,
                        // so dest==rhs turns the op into `lhs OP lhs` whenever
                        // lhs is not itself live in that register. This is the
                        // same machine constraint the allocator's half-open
                        // handoff does not model locally; the previous repair
                        // covered only a slotted VALUE lhs — a CONSTANT lhs
                        // (repro: `(int32_t)c - 2` with the result homed over
                        // the addend, arm_csinc_select main preheader:
                        // `mov x23,#-1; sub x23,x23,x23` computed 0) and a
                        // slotless lhs fell through to the broken form. Stage
                        // lhs through x0 — that path handles constants, stack
                        // homes and the accumulator uniformly — then read rhs
                        // from its (dest-named) home in the same instruction.
                        let scratch = if use_32bit { "w0" } else { "x0" };
                        self.operand_to_x0(lhs);
                        let out = if use_32bit { dest_name_32 } else { dest_name };
                        self.state.emit_fmt(format_args!(
                            "    {} {}, {}, {}",
                            mnemonic, out, scratch, rhs_name
                        ));
                        self.state.reg_cache.invalidate_acc();
                        return;
                    }
                    emit3!(|_, is32| if is32 {
                        callee_saved_name_32(rp).to_string()
                    } else {
                        callee_saved_name(rp).to_string()
                    });
                    self.state.reg_cache.invalidate_acc();
                    return;
                }
                // rhs not register-assigned: load it into x0 as scratch.
                // If lhs is also not register-assigned, its load into dest goes
                // through x0 too — so lhs must be loaded FIRST, otherwise it
                // clobbers the rhs already sitting in x0.
                if lhs_phys.is_none() {
                    self.operand_to_callee_reg(lhs, dest_phys);
                    self.operand_to_x0(rhs);
                    if use_32bit {
                        self.state.emit_fmt(format_args!(
                            "    {} {}, {}, w0",
                            mnemonic, dest_name_32, dest_name_32
                        ));
                    } else {
                        self.state.emit_fmt(format_args!(
                            "    {} {}, {}, x0",
                            mnemonic, dest_name, dest_name
                        ));
                    }
                    self.state.reg_cache.invalidate_acc();
                    return;
                }
                self.operand_to_x0(rhs);
                emit3!(|_, is32| if is32 {
                    "w0".to_string()
                } else {
                    "x0".to_string()
                });
                self.state.reg_cache.invalidate_acc();
                return;
            }
        }

        // Immediate accumulator path for spilled/short-lived results.  The
        // previous fallback materialized every constant in x0, copied both
        // operands through x1/x2, then performed a register-register op.  GEP
        // scaling and loop increments commonly land here, so use AArch64's
        // immediate forms even when the result has no physical assignment.
        if matches!(op, IrBinOp::Add | IrBinOp::Sub) {
            if let Some(imm) = Self::const_as_imm12(rhs) {
                self.operand_to_x0(lhs);
                let mnemonic = arm_alu_mnemonic(op);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    {} w0, w0, #{}", mnemonic, imm));
                } else {
                    self.state
                        .emit_fmt(format_args!("    {} x0, x0, #{}", mnemonic, imm));
                }
                self.store_x0_to(dest);
                return;
            }
        }
        if matches!(op, IrBinOp::And | IrBinOp::Or | IrBinOp::Xor) {
            let width = if use_32bit { 32 } else { 64 };
            if let Some(imm) = Self::const_as_logical_imm(rhs, width) {
                self.operand_to_x0(lhs);
                let mnemonic = arm_alu_mnemonic(op);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    {} w0, w0, #{:#x}", mnemonic, imm));
                } else {
                    self.state
                        .emit_fmt(format_args!("    {} x0, x0, #{:#x}", mnemonic, imm));
                }
                self.store_x0_to(dest);
                return;
            }
        }
        if matches!(op, IrBinOp::Shl | IrBinOp::AShr | IrBinOp::LShr) {
            if let Some(imm) = Self::const_as_imm12(rhs) {
                let width = if use_32bit { 32 } else { 64 };
                if imm < width {
                    self.operand_to_x0(lhs);
                    let mnemonic = arm_alu_mnemonic(op);
                    if use_32bit {
                        self.state
                            .emit_fmt(format_args!("    {} w0, w0, #{}", mnemonic, imm));
                    } else {
                        self.state
                            .emit_fmt(format_args!("    {} x0, x0, #{}", mnemonic, imm));
                    }
                    self.store_x0_to(dest);
                    return;
                }
            }
        }

        // Fallback: accumulator path
        self.operand_to_x0(lhs);
        self.state.emit("    mov x1, x0");
        self.operand_to_x0(rhs);
        self.state.emit("    mov x2, x0");

        if use_32bit {
            match op {
                IrBinOp::Add => {
                    self.state.emit("    add w0, w1, w2");
                }
                IrBinOp::Sub => {
                    self.state.emit("    sub w0, w1, w2");
                }
                IrBinOp::Mul => {
                    self.state.emit("    mul w0, w1, w2");
                }
                IrBinOp::SDiv => {
                    self.state.emit("    sdiv w0, w1, w2");
                }
                IrBinOp::UDiv => self.state.emit("    udiv w0, w1, w2"),
                IrBinOp::SRem => {
                    self.state.emit("    sdiv w3, w1, w2");
                    self.state.emit("    msub w0, w3, w2, w1");
                }
                IrBinOp::URem => {
                    self.state.emit("    udiv w3, w1, w2");
                    self.state.emit("    msub w0, w3, w2, w1");
                }
                IrBinOp::And => self.state.emit("    and w0, w1, w2"),
                IrBinOp::Or => self.state.emit("    orr w0, w1, w2"),
                IrBinOp::Xor => self.state.emit("    eor w0, w1, w2"),
                IrBinOp::Shl => {
                    self.state.emit("    lsl w0, w1, w2");
                }
                IrBinOp::AShr => {
                    self.state.emit("    asr w0, w1, w2");
                }
                IrBinOp::LShr => self.state.emit("    lsr w0, w1, w2"),
                IrBinOp::RotateLeft | IrBinOp::RotateRight => {
                    // AArch64 has a native rotate: EXTR with Rn == Rm is a
                    // rotate by an immediate, ROR (register) rotates by a
                    // register.  Both mask the count modulo the register
                    // width, which is precisely the reduction the IR's rotate
                    // semantics define, so no fixup is needed.  A left rotate
                    // by n is a right rotate by (32 - n); `neg` + ROR gets
                    // that for a variable count because ROR reduces its count
                    // mod 32.  w3 is this path's existing scratch (see SRem's
                    // `msub w0, w3, w2, w1`).
                    let left = op == IrBinOp::RotateLeft;
                    match Self::const_as_imm12(rhs) {
                        Some(imm) => {
                            let amount = (imm as i64).rem_euclid(32);
                            let extr = if left { (32 - amount) % 32 } else { amount };
                            if extr == 0 {
                                self.state.emit("    mov w0, w1");
                            } else {
                                self.state
                                    .emit_fmt(format_args!("    extr w0, w1, w1, #{extr}"));
                            }
                        }
                        None => {
                            if left {
                                self.state.emit("    neg w3, w2");
                                self.state.emit("    ror w0, w1, w3");
                            } else {
                                self.state.emit("    ror w0, w1, w2");
                            }
                        }
                    }
                }
                IrBinOp::Bzhi => crate::ir::ops::bzhi_outside_x86_64(),
                IrBinOp::UMulHigh | IrBinOp::SMulHigh => {
                    crate::ir::ops::mul_high_unsupported_here()
                }
                IrBinOp::BitTest => self.emit_bit_test(rhs, ty),
                IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle => {
                    self.emit_bit_modify(op, rhs, ty)
                }
            }
        } else {
            match op {
                IrBinOp::Add => self.state.emit("    add x0, x1, x2"),
                IrBinOp::Sub => self.state.emit("    sub x0, x1, x2"),
                IrBinOp::Mul => self.state.emit("    mul x0, x1, x2"),
                IrBinOp::SDiv => self.state.emit("    sdiv x0, x1, x2"),
                IrBinOp::UDiv => self.state.emit("    udiv x0, x1, x2"),
                IrBinOp::SRem => {
                    self.state.emit("    sdiv x3, x1, x2");
                    self.state.emit("    msub x0, x3, x2, x1");
                }
                IrBinOp::URem => {
                    self.state.emit("    udiv x3, x1, x2");
                    self.state.emit("    msub x0, x3, x2, x1");
                }
                IrBinOp::And => self.state.emit("    and x0, x1, x2"),
                IrBinOp::Or => self.state.emit("    orr x0, x1, x2"),
                IrBinOp::Xor => self.state.emit("    eor x0, x1, x2"),
                IrBinOp::Shl => self.state.emit("    lsl x0, x1, x2"),
                IrBinOp::AShr => self.state.emit("    asr x0, x1, x2"),
                IrBinOp::LShr => self.state.emit("    lsr x0, x1, x2"),
                IrBinOp::RotateLeft | IrBinOp::RotateRight => {
                    // 64-bit counterpart of the w-register case above; EXTR's
                    // immediate is 6 bits and ROR reduces mod 64.
                    let left = op == IrBinOp::RotateLeft;
                    match Self::const_as_imm12(rhs) {
                        Some(imm) => {
                            let amount = (imm as i64).rem_euclid(64);
                            let extr = if left { (64 - amount) % 64 } else { amount };
                            if extr == 0 {
                                self.state.emit("    mov x0, x1");
                            } else {
                                self.state
                                    .emit_fmt(format_args!("    extr x0, x1, x1, #{extr}"));
                            }
                        }
                        None => {
                            if left {
                                self.state.emit("    neg x3, x2");
                                self.state.emit("    ror x0, x1, x3");
                            } else {
                                self.state.emit("    ror x0, x1, x2");
                            }
                        }
                    }
                }
                IrBinOp::Bzhi => crate::ir::ops::bzhi_outside_x86_64(),
                IrBinOp::UMulHigh => self.state.emit("    umulh x0, x1, x2"),
                IrBinOp::SMulHigh => self.state.emit("    smulh x0, x1, x2"),
                IrBinOp::BitTest => self.emit_bit_test(rhs, ty),
                IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle => {
                    self.emit_bit_modify(op, rhs, ty)
                }
            }
        }

        self.store_x0_to(dest);
    }

    /// The bit operations' register-direct forms, written for the 32/64-bit
    /// views.  Narrow operations (and every refusal) take the accumulator
    /// path, which reduces the index modulo the operation width and
    /// canonicalizes the signed/unsigned result.
    fn emit_bit_op_into(
        &mut self,
        op: IrBinOp,
        dest_phys: crate::backend::regalloc::PhysReg,
        lhs: &Operand,
        rhs: &Operand,
        ty: IrType,
        use_32bit: bool,
    ) -> bool {
        let wide = matches!(ty, IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64);
        match op {
            IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle
                if wide || ty == IrType::Ptr =>
            {
                self.emit_bit_modify_into(op, dest_phys, lhs, rhs, use_32bit)
            }
            IrBinOp::BitTest if wide => self.emit_bit_test_into(dest_phys, lhs, rhs, use_32bit),
            _ => false,
        }
    }

    /// `BitSet`/`BitClear` into a destination that already has a register
    /// home: stage the base there, build the one-hot mask in x3 and `orr`
    /// (set) or `bic` (clear) it in place.  Three instructions, the same
    /// count the shift/OR spelling it replaces needs, without the accumulator
    /// path's two staging moves.
    ///
    /// Refused -- letting the caller fall through to the accumulator path --
    /// when the index lives in the destination register (the base staging
    /// would destroy it) or in x3 itself (the mask build writes x3).
    fn emit_bit_modify_into(
        &mut self,
        op: IrBinOp,
        dest_phys: crate::backend::regalloc::PhysReg,
        base: &Operand,
        index: &Operand,
        use_32bit: bool,
    ) -> bool {
        let own_idx = self.operand_reg(index).filter(|r| !is_arm_fp_phys(*r));
        if own_idx == Some(dest_phys) || own_idx.map(|r| r.0) == Some(3) {
            return false;
        }
        let (r, width) = if use_32bit { ('w', 32) } else { ('x', 64) };
        let dest = if use_32bit {
            callee_saved_name_32(dest_phys)
        } else {
            callee_saved_name(dest_phys)
        };
        // The base is read in place when it already has a home: the
        // three-operand form above does the same, and staging a copy into the
        // destination would be a dead `mov` for every value with a register
        // home (`x | 1 << n` with x in a callee-saved register).
        let base_reg = self.operand_reg(base).filter(|r| !is_arm_fp_phys(*r));
        let read = match base_reg {
            Some(reg) => {
                if use_32bit {
                    callee_saved_name_32(reg).to_string()
                } else {
                    callee_saved_name(reg).to_string()
                }
            }
            None => {
                self.operand_to_callee_reg(base, dest_phys);
                dest.to_string()
            }
        };
        self.state.emit("    mov w3, #1");
        match Self::const_as_imm12(index) {
            Some(imm) => {
                let amount = (imm as i64).rem_euclid(width);
                self.state
                    .emit_fmt(format_args!("    lsl {r}3, {r}3, #{amount}"));
            }
            None => match own_idx {
                Some(reg) => {
                    let src = if use_32bit {
                        callee_saved_name_32(reg)
                    } else {
                        callee_saved_name(reg)
                    };
                    self.state
                        .emit_fmt(format_args!("    lsl {r}3, {r}3, {src}"));
                }
                None => {
                    self.operand_to_x0(index);
                    self.state
                        .emit_fmt(format_args!("    lsl {r}3, {r}3, {r}0"));
                }
            },
        }
        let mnemonic = Self::bit_modify_mnemonic(op);
        self.state
            .emit_fmt(format_args!("    {mnemonic} {dest}, {read}, {r}3"));
        true
    }

    /// `dest = BitTest(base, index)` straight into the destination's GP home
    /// (32/64-bit views): `ubfx` for an immediate index, `lsr` + `and #1` for
    /// a variable one -- LSRV reduces its amount modulo the register width,
    /// which is the IR's BitTest semantics at these widths.  Register-homed
    /// operands are read in place; a homeless base is staged into the
    /// destination (into x0 when the destination holds the index), a homeless
    /// index into x0 after the base.  The accumulator path stages both
    /// operands through x1/x2 and copies the result out of x0: three moves
    /// more for the same two instructions.
    ///
    /// Declined (the accumulator path runs) when two different values share
    /// one register here -- the allocator boundary case `emit3!` repairs from
    /// a stack slot.
    pub(super) fn emit_bit_test_into(
        &mut self,
        dest_phys: crate::backend::regalloc::PhysReg,
        base: &Operand,
        index: &Operand,
        use_32bit: bool,
    ) -> bool {
        let (r, width) = if use_32bit { ('w', 32) } else { ('x', 64) };
        let name = |reg: crate::backend::regalloc::PhysReg| {
            if use_32bit {
                callee_saved_name_32(reg)
            } else {
                callee_saved_name(reg)
            }
        };
        let dest = name(dest_phys);
        let base_reg = self.operand_reg(base).filter(|r| !is_arm_fp_phys(*r));
        if let Some(imm) = Self::const_as_imm12(index) {
            let bit = (imm as i64).rem_euclid(width);
            let src = match base_reg {
                Some(reg) => name(reg),
                None => {
                    self.operand_to_callee_reg(base, dest_phys);
                    dest
                }
            };
            self.state
                .emit_fmt(format_args!("    ubfx {dest}, {src}, #{bit}, #1"));
            return true;
        }
        let idx_reg = self.operand_reg(index).filter(|r| !is_arm_fp_phys(*r));
        if let (Operand::Value(b), Operand::Value(i), Some(br), Some(ir)) =
            (base, index, base_reg, idx_reg)
        {
            if b.0 != i.0 && br.0 == ir.0 {
                return false;
            }
        }
        let src = match base_reg {
            Some(reg) => name(reg).to_string(),
            None if idx_reg == Some(dest_phys) => {
                self.operand_to_x0(base);
                format!("{r}0")
            }
            None => {
                self.operand_to_callee_reg(base, dest_phys);
                dest.to_string()
            }
        };
        let amount = match idx_reg {
            Some(reg) => name(reg).to_string(),
            None => {
                self.operand_to_x0(index);
                format!("{r}0")
            }
        };
        self.state
            .emit_fmt(format_args!("    lsr {dest}, {src}, {amount}"));
        self.state
            .emit_fmt(format_args!("    and {dest}, {dest}, #1"));
        true
    }

    /// The AArch64 operation against a one-hot mask. The callers admit only
    /// the three bit-modify operations; keeping the table here makes the
    /// register-direct and accumulator paths share exactly the same semantics.
    fn bit_modify_mnemonic(op: IrBinOp) -> &'static str {
        debug_assert!(matches!(
            op,
            IrBinOp::BitSet | IrBinOp::BitClear | IrBinOp::BitToggle
        ));
        match op {
            IrBinOp::BitSet => "orr",
            IrBinOp::BitClear => "bic",
            _ => "eor",
        }
    }

    /// `BitSet`/`BitClear`/`BitToggle(x1, x2)` into x0/w0: materialize one,
    /// shift it by the index, then OR, BIC or EOR it with the base. LSLV masks
    /// at the register width, not the IR width: subword operations explicitly
    /// reduce the index first. Signed/unsigned subword results are restored
    /// to the backend's canonical integer form before leaving the accumulator.
    /// x3 is scratch; x1 holds the base and x2 the index throughout.
    fn emit_bit_modify(&mut self, op: IrBinOp, rhs: &Operand, ty: IrType) {
        let width = (ty.size() * 8) as i64;
        debug_assert!(matches!(width, 8 | 16 | 32 | 64));
        let r = if width < 64 { 'w' } else { 'x' };
        let constant_index = Self::const_as_imm12(rhs);
        if width < 32 && constant_index.is_none() {
            self.state
                .emit_fmt(format_args!("    and w2, w2, #{}", width - 1));
        }
        self.state.emit("    mov w3, #1");
        match constant_index {
            Some(imm) => {
                let amount = (imm as i64).rem_euclid(width);
                self.state
                    .emit_fmt(format_args!("    lsl {r}3, {r}3, #{amount}"));
            }
            None => self
                .state
                .emit_fmt(format_args!("    lsl {r}3, {r}3, {r}2")),
        }
        let mnemonic = Self::bit_modify_mnemonic(op);
        self.state
            .emit_fmt(format_args!("    {mnemonic} {r}0, {r}1, {r}3"));
        match ty {
            IrType::I8 => self.state.emit("    sxtb x0, w0"),
            IrType::I16 => self.state.emit("    sxth x0, w0"),
            IrType::U8 => self.state.emit("    uxtb w0, w0"),
            IrType::U16 => self.state.emit("    uxth w0, w0"),
            _ => {}
        }
    }

    /// `BitTest(x1, rhs)` into x0/w0: bit `rhs mod W` of the base (the IR
    /// semantics, `IrBinOp::BitTest`). AArch64 has no BT. An immediate index
    /// is one `ubfx` for every value -- reduced modulo W first, because an
    /// index of W or more (an undefined C shift that may sit in dead code)
    /// must still assemble, and the reduction is exactly what the register
    /// form does (LSRV takes its amount modulo the register size).
    fn emit_bit_test(&mut self, rhs: &Operand, ty: IrType) {
        let width = (ty.size() * 8) as i64;
        debug_assert!(matches!(width, 8 | 16 | 32 | 64));
        let r = if width < 64 { 'w' } else { 'x' };
        if let Some(imm) = Self::const_as_imm12(rhs) {
            let bit = (imm as i64).rem_euclid(width);
            self.state
                .emit_fmt(format_args!("    ubfx {r}0, {r}1, #{bit}, #1"));
        } else {
            if width < 32 {
                self.state
                    .emit_fmt(format_args!("    and w2, w2, #{}", width - 1));
            }
            self.state
                .emit_fmt(format_args!("    lsr {r}0, {r}1, {r}2"));
            self.state.emit_fmt(format_args!("    and {r}0, {r}0, #1"));
        }
    }

    /// Store x3 (the fused pair's second result) to a value's location.
    /// Mirror of `store_x0_to` with the source register changed; no
    /// accumulator claim (the value sits in x3, not the x0 accumulator).
    ///
    /// Always the X view, exactly as `store_x0_to`: a 32-bit `msub`/`sdiv`
    /// into w3 already zeroed bits 63:32, and a register home is named by
    /// its X name -- the W view produced `mov x6, w3` (no such instruction:
    /// gcc.c-torture execute/arith-rand.c failed to assemble at -O1 and up)
    /// and `fmov d8, w3`.
    pub(super) fn store_x3_to(&mut self, dest: &Value) {
        let src = "x3";
        if self
            .state
            .value_use_counts
            .get(dest.0 as usize)
            .copied()
            .unwrap_or(0)
            == 0
        {
            return;
        }
        if let Some(&reg) = self.reg_assignments.get(&dest.0) {
            if is_arm_fp_phys(reg) {
                self.state
                    .emit_fmt(format_args!("    fmov d{}, {}", reg.0 - 24, src));
            } else {
                let reg_name = callee_saved_name(reg);
                self.state
                    .emit_fmt(format_args!("    mov {}, {}", reg_name, src));
            }
        } else if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_sp(src, slot.0, "str");
        }
    }

    /// Emit one divide serving a same-block div/rem pair (GCC's sdiv+msub
    /// shape) and store BOTH results. The head's own result always lands in
    /// x0; the partner's result is materialised in x3 via msub (quotient
    /// heads) or taken directly from x3 (remainder heads).
    fn emit_divrem_pair_head_arm(
        &mut self,
        dest: &Value,
        op: IrBinOp,
        lhs: &Operand,
        rhs: &Operand,
        use_32bit: bool,
        partner_dest: u32,
    ) {
        let signed = matches!(op, IrBinOp::SDiv | IrBinOp::SRem);
        let self_is_div = matches!(op, IrBinOp::UDiv | IrBinOp::SDiv);
        // x1/x2 (operands) and x3 (remainder scratch) are used as FIXED
        // registers here. That is sound without any RA exclusion because
        // the ARM allocator only ever assigns x4, x5, x6, x7, x8, x13, x14
        // (ARM_CALLER_SAVED) and x19-x28 (ARM_CALLEE_SAVED) — x1/x2/x3 are
        // in no pool (audited 2026-08-29; x86's counterpart needs the %rdx
        // exclusion because x86's allocatable pool includes rdx).
        self.operand_to_x0(lhs);
        self.state.emit("    mov x1, x0");
        self.operand_to_x0(rhs);
        self.state.emit("    mov x2, x0");
        let div_mnem = if signed { "sdiv" } else { "udiv" };
        let w = if use_32bit { "w" } else { "x" };
        let tail = Value(partner_dest);
        let tail_dead = self
            .state
            .value_use_counts
            .get(partner_dest as usize)
            .copied()
            .unwrap_or(0)
            == 0;
        if self_is_div {
            // Quotient head: x0 = q directly; remainder = lhs - q*rhs in x3.
            self.state
                .emit_fmt(format_args!("    {} {}0, {}1, {}2", div_mnem, w, w, w));
            if !tail_dead {
                self.state
                    .emit_fmt(format_args!("    msub {}3, {}0, {}2, {}1", w, w, w, w));
                self.store_x3_to(&tail);
            }
            self.store_x0_to(dest);
        } else {
            // Remainder head: x3 = q feeds the msub that produces x0 = r.
            self.state
                .emit_fmt(format_args!("    {} {}3, {}1, {}2", div_mnem, w, w, w));
            self.state
                .emit_fmt(format_args!("    msub {}0, {}3, {}2, {}1", w, w, w, w));
            if !tail_dead {
                self.store_x3_to(&tail);
            }
            self.store_x0_to(dest);
        }
    }

    pub(super) fn emit_copy_i128_impl(&mut self, dest: &Value, src: &Operand) {
        self.operand_to_x0_x1(src);
        self.store_x0_x1_to(dest);
    }
}

#[cfg(test)]
mod bit_modify_width_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;

    fn emit(op: IrBinOp, ty: IrType) -> String {
        let mut cg = ArmCodegen::new();
        cg.reg_assignments.insert(1, PhysReg(1));
        cg.reg_assignments.insert(2, PhysReg(2));
        // Value(3) has no register home, forcing the accumulator path.
        cg.emit_int_binop_impl(
            &Value(3),
            op,
            &Operand::Value(Value(1)),
            &Operand::Value(Value(2)),
            ty,
        );
        cg.state.out.buf
    }

    #[test]
    fn narrow_bit_modify_uses_the_operation_width() {
        for ty in [IrType::I8, IrType::U8, IrType::I16, IrType::U16] {
            let width = (ty.size() * 8) as u32;
            for op in [IrBinOp::BitSet, IrBinOp::BitClear, IrBinOp::BitToggle] {
                let asm = emit(op, ty);
                assert!(
                    asm.contains(&format!("and w2, w2, #{}", width - 1)),
                    "{op:?} {ty:?} must reduce the index modulo {width}:\n{asm}"
                );
                assert!(
                    asm.contains("lsl w3, w3, w2"),
                    "{op:?} {ty:?} must build the mask in the 32-bit view:\n{asm}"
                );
            }
        }
    }

    #[test]
    fn narrow_bit_test_uses_the_operation_width() {
        for ty in [IrType::I8, IrType::U8, IrType::I16, IrType::U16] {
            let width = (ty.size() * 8) as u32;
            let asm = emit(IrBinOp::BitTest, ty);
            assert!(
                asm.contains(&format!("and w2, w2, #{}", width - 1)),
                "BitTest {ty:?} must reduce the index modulo {width}:\n{asm}"
            );
            assert!(
                asm.contains("lsr w0, w1, w2") && asm.contains("and w0, w0, #1"),
                "BitTest {ty:?} must extract a 0/1 result in the 32-bit view:\n{asm}"
            );
        }
    }

    #[test]
    fn signed_narrow_results_are_sign_extended() {
        for (ty, ext) in [(IrType::I8, "sxtb"), (IrType::I16, "sxth")] {
            for op in [IrBinOp::BitSet, IrBinOp::BitClear, IrBinOp::BitToggle] {
                let asm = emit(op, ty);
                assert!(
                    asm.contains(ext),
                    "{op:?} {ty:?} must canonicalize the signed result:\n{asm}"
                );
            }
        }
    }
}

/// `x * c` by shifted add/subtract: the plan table, and the emitted
/// sequences at every operand placement.
#[cfg(test)]
mod mul_strength_tests {
    use super::*;
    use crate::backend::regalloc::PhysReg;

    /// Evaluate a plan on `x` modulo 2^width, the way the emitted
    /// instructions do.
    fn run(plan: MulPlan, x: u64, width: u32) -> u64 {
        let mask = if width == 32 {
            u64::from(u32::MAX)
        } else {
            u64::MAX
        };
        let v = match plan {
            MulPlan::AddShifted { k, m } => x.wrapping_add(x << k) << m,
            MulPlan::SubShifted { k, m } => x.wrapping_sub(x << k) << m,
            MulPlan::ShiftedMinus { k } => x.wrapping_sub(x << k).wrapping_neg(),
        };
        v & mask
    }

    /// `x * 2` is the ONLY power of two with a plan: `add d, x, x`, one
    /// instruction and no register for the constant. Before this it took the
    /// general `mov x2, #2; madd d, x, x2, xzr` path, where Clang 23.1.7 and
    /// GCC spend the single add.
    #[test]
    fn doubling_is_the_unshifted_add() {
        assert_eq!(
            mul_shift_add_plan(2, 32),
            Some(MulPlan::AddShifted { k: 0, m: 0 })
        );
        assert_eq!(
            mul_shift_add_plan(2, 64),
            Some(MulPlan::AddShifted { k: 0, m: 0 })
        );
        // Every other power of two still has no shifted-register form.
        for c in [1u64, 4, 8, 16, 1 << 31] {
            assert_eq!(mul_shift_add_plan(c, 32), None, "{c}");
        }
        // And the plan is the exact product in both widths.
        for x in [0u64, 1, 2, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff] {
            assert_eq!(
                run(MulPlan::AddShifted { k: 0, m: 0 }, x, 32),
                x.wrapping_mul(2) & 0xffff_ffff
            );
        }
    }

    #[test]
    fn every_plan_is_the_exact_product() {
        let samples = [
            0u64,
            1,
            2,
            3,
            0x7f,
            0x8000_0000,
            0xffff_ffff,
            0x1234_5678_9abc_def0,
            u64::MAX,
            1 << 63,
        ];
        let mut planned = 0;
        for width in [32u32, 64] {
            let mask = if width == 32 {
                u64::from(u32::MAX)
            } else {
                u64::MAX
            };
            let mut constants: Vec<u64> = (0u64..=1100).collect();
            constants.extend((0u64..=1100).map(|c| c.wrapping_neg()));
            for k in 1..width {
                for m in 0..4 {
                    constants.push(((1u64 << k) + 1) << m);
                    constants.push(((1u64 << k) - 1) << m);
                    constants.push((1u64.wrapping_sub(1u64 << k)) << m);
                }
            }
            for c in constants {
                let Some(plan) = mul_shift_add_plan(c, width) else {
                    continue;
                };
                planned += 1;
                for x in samples {
                    assert_eq!(
                        run(plan, x, width),
                        x.wrapping_mul(c) & mask,
                        "c={c:#x} width={width} plan={plan:?} x={x:#x}"
                    );
                }
            }
        }
        assert!(planned > 1000, "plan table unexpectedly sparse: {planned}");
    }

    #[test]
    fn plans_match_the_short_sequences_and_leave_the_rest() {
        let cases = [
            (3u64, Some(MulPlan::AddShifted { k: 1, m: 0 })),
            (5, Some(MulPlan::AddShifted { k: 2, m: 0 })),
            (9, Some(MulPlan::AddShifted { k: 3, m: 0 })),
            (6, Some(MulPlan::AddShifted { k: 1, m: 1 })),
            (12, Some(MulPlan::AddShifted { k: 1, m: 2 })),
            (20, Some(MulPlan::AddShifted { k: 2, m: 2 })),
            (7, Some(MulPlan::ShiftedMinus { k: 3 })),
            (15, Some(MulPlan::ShiftedMinus { k: 4 })),
            ((-3i64) as u64, Some(MulPlan::SubShifted { k: 2, m: 0 })),
            ((-7i64) as u64, Some(MulPlan::SubShifted { k: 3, m: 0 })),
            ((-6i64) as u64, Some(MulPlan::SubShifted { k: 2, m: 1 })),
            // Powers of two, 0 and 1 belong to other paths; 11 and 14 have
            // no two-instruction plan.
            (0, None),
            (1, None),
            (8, None),
            (11, None),
            (14, None),
        ];
        for (c, want) in cases {
            assert_eq!(mul_shift_add_plan(c, 64), want, "c={c}");
        }
        // A 32-bit constant is judged modulo 2^32: -3 as I32.
        assert_eq!(
            mul_shift_add_plan(u64::from((-3i32) as u32), 32),
            Some(MulPlan::SubShifted { k: 2, m: 0 })
        );
    }

    fn emit(lhs: Operand, rhs: Operand, ty: IrType, homes: &[(u32, u8)]) -> Vec<String> {
        let mut cg = ArmCodegen::new();
        for &(id, phys) in homes {
            cg.reg_assignments.insert(id, PhysReg(phys));
        }
        cg.emit_int_binop_impl(&Value(3), IrBinOp::Mul, &lhs, &rhs, ty);
        cg.state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    #[test]
    fn register_homes_take_one_or_two_instructions() {
        // Value(1) in x20, dest Value(3) in x21.
        let homes = [(1, 20), (3, 21)];
        let x = Operand::Value(Value(1));
        let out = emit(x, Operand::Const(IrConst::I32(5)), IrType::I32, &homes);
        assert_eq!(out, vec!["add w21, w20, w20, lsl #2"]);
        // The constant on the left is the same product.
        let out = emit(Operand::Const(IrConst::I64(6)), x, IrType::I64, &homes);
        assert_eq!(out, vec!["add x21, x20, x20, lsl #1", "lsl x21, x21, #1"]);
        let out = emit(x, Operand::Const(IrConst::I64(7)), IrType::I64, &homes);
        assert_eq!(out, vec!["sub x21, x20, x20, lsl #3", "neg x21, x21"]);
        let out = emit(x, Operand::Const(IrConst::I32(-3)), IrType::I32, &homes);
        assert_eq!(out, vec!["sub w21, w20, w20, lsl #2"]);
        // In place (dest and x share a register): still exact.
        let out = emit(
            x,
            Operand::Const(IrConst::I64(7)),
            IrType::I64,
            &[(1, 20), (3, 20)],
        );
        assert_eq!(out, vec!["sub x20, x20, x20, lsl #3", "neg x20, x20"]);
        // No plan: the multiplier stays.
        let out = emit(x, Operand::Const(IrConst::I64(11)), IrType::I64, &homes);
        assert!(out.iter().any(|l| l.starts_with("mul ")), "{out:?}");
    }

    /// Execute the register-only A64 shapes the multiply paths emit
    /// (`add`/`sub` with an optional `lsl`, immediate `add`/`sub`, `neg`,
    /// `lsl`, register `mov`, `madd`/`msub`) with W-view semantics: a W read
    /// sees bits 31:0, a W write zeroes bits 63:32.
    fn exec(lines: &[String], regs: &mut [u64; 32]) {
        fn reg(tok: &str) -> (usize, bool) {
            let tok = tok.trim();
            let w = tok.starts_with('w');
            let n = tok[1..]
                .parse::<usize>()
                .unwrap_or_else(|_| panic!("register {tok:?}"));
            (n, w)
        }
        fn imm(tok: &str) -> u64 {
            let t = tok.trim().trim_start_matches('#');
            match t.strip_prefix("0x") {
                Some(h) => u64::from_str_radix(h, 16).unwrap_or_else(|_| panic!("imm {tok:?}")),
                None => t.parse::<i64>().unwrap_or_else(|_| panic!("imm {tok:?}")) as u64,
            }
        }
        for line in lines {
            let (mnem, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
            let ops: Vec<&str> = rest.split(',').map(str::trim).collect();
            let (d, w) = reg(ops[0]);
            let mask = if w { u64::from(u32::MAX) } else { u64::MAX };
            let read = |regs: &[u64; 32], tok: &str| regs[reg(tok).0] & mask;
            let shifted = |regs: &[u64; 32], ops: &[&str], at: usize| {
                let v = read(regs, ops[at]);
                match ops.get(at + 1) {
                    Some(sh) => {
                        let amount = imm(sh.trim_start_matches("lsl").trim());
                        (v << amount) & mask
                    }
                    None => v,
                }
            };
            let value = match mnem {
                "add" | "sub" => {
                    let n = read(regs, ops[1]);
                    let m = if ops[2].starts_with('#') {
                        imm(ops[2]) & mask
                    } else {
                        shifted(regs, &ops, 2)
                    };
                    if mnem == "add" {
                        n.wrapping_add(m)
                    } else {
                        n.wrapping_sub(m)
                    }
                }
                "neg" => read(regs, ops[1]).wrapping_neg(),
                "lsl" => read(regs, ops[1]) << imm(ops[2]),
                "mov" => read(regs, ops[1]),
                "madd" | "msub" => {
                    let p = read(regs, ops[1]).wrapping_mul(read(regs, ops[2]));
                    let a = read(regs, ops[3]);
                    if mnem == "madd" {
                        a.wrapping_add(p)
                    } else {
                        a.wrapping_sub(p)
                    }
                }
                _ => panic!("unexpected line {line:?}"),
            };
            regs[d] = value & mask;
        }
    }

    fn emit_fused(
        x: Operand,
        c: Operand,
        acc: Operand,
        ty: IrType,
        subtract: bool,
        homes: &[(u32, u8)],
    ) -> Vec<String> {
        let mut cg = ArmCodegen::new();
        for &(id, phys) in homes {
            cg.reg_assignments.insert(id, PhysReg(phys));
        }
        if subtract {
            cg.emit_int_fused_mul_sub_impl(&x, &c, &acc, &Value(3), ty);
        } else {
            cg.emit_int_fused_mul_add_impl(&x, &c, &acc, &Value(3), ty);
        }
        cg.state
            .out
            .buf
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// `a ± x*c` with a planned constant is two shifted-register
    /// instructions -- executed and compared with the exact product for
    /// every constant in -1100..=1100 (and the plan families up to bit 62),
    /// both widths, both signs, register and immediate addends, and every
    /// placement of the destination (separate, on `x`, on the addend).
    #[test]
    fn fused_multiply_by_planned_constant_is_exact_in_two_instructions() {
        let xs = [
            0u64,
            1,
            3,
            0x7fff_ffff,
            0x8000_0001,
            0xffff_ffff,
            0x1234_5678_9abc_def1,
            u64::MAX,
        ];
        let a_vals = [0u64, 5, 0x8000_0000, u64::MAX - 6];
        let mut planned = 0usize;
        for (ty, width) in [(IrType::I32, 32u32), (IrType::I64, 64)] {
            let mask = if width == 32 {
                u64::from(u32::MAX)
            } else {
                u64::MAX
            };
            let mut constants: Vec<i64> = (-1100..=1100).collect();
            for k in 1..(width.min(62)) {
                constants.push((1i64 << k) + 1);
                constants.push((1i64 << k) - 1);
                constants.push(1 - (1i64 << k));
            }
            for c in constants {
                let c_op = if width == 32 {
                    Operand::Const(IrConst::I32(c as i32))
                } else {
                    Operand::Const(IrConst::I64(c))
                };
                for subtract in [false, true] {
                    // x in x20, a in x22; dest separate, on x, on a.
                    for dest_home in [21u8, 20, 22] {
                        let homes = [(1, 20), (2, 22), (3, dest_home)];
                        let out = emit_fused(
                            Operand::Value(Value(1)),
                            c_op,
                            Operand::Value(Value(2)),
                            ty,
                            subtract,
                            &homes,
                        );
                        let fused = out
                            .iter()
                            .any(|l| l.starts_with("madd ") || l.starts_with("msub "));
                        let signed_c = if subtract { c.wrapping_neg() } else { c } as u64;
                        let expect_plan = mul_shift_add_plan(signed_c, width).is_some();
                        assert_eq!(!fused, expect_plan, "c={c} sub={subtract} {out:?}");
                        if fused {
                            continue;
                        }
                        planned += 1;
                        assert!(out.len() <= 2, "c={c} sub={subtract} {out:?}");
                        for &x in &xs {
                            for &a in &a_vals {
                                let mut regs = [0u64; 32];
                                regs[20] = x & mask;
                                regs[22] = a & mask;
                                let product = (x & mask).wrapping_mul(c as u64);
                                let want = if subtract {
                                    (a & mask).wrapping_sub(product)
                                } else {
                                    (a & mask).wrapping_add(product)
                                } & mask;
                                let mut run = regs;
                                exec(&out, &mut run);
                                assert_eq!(
                                    run[usize::from(dest_home)],
                                    want,
                                    "c={c} sub={subtract} x={x:#x} a={a:#x} {out:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
        // 2769 fused cases today (about 230 constants per width and
        // direction, each tried with three destination homes): a floor well
        // above zero catches a plan table that silently stopped planning.
        assert!(planned > 2000, "plans unexpectedly sparse: {planned}");
    }

    #[test]
    fn fused_multiply_by_constant_shapes() {
        let x = Operand::Value(Value(1));
        let a = Operand::Value(Value(2));
        let homes = [(1, 20), (2, 22), (3, 21)];
        let i64c = |c: i64| Operand::Const(IrConst::I64(c));
        let i32c = |c: i32| Operand::Const(IrConst::I32(c));
        let out = emit_fused(x, i64c(3), a, IrType::I64, false, &homes);
        assert_eq!(out, ["add x21, x20, x20, lsl #1", "add x21, x22, x21"]);
        let out = emit_fused(x, i64c(6), a, IrType::I64, false, &homes);
        assert_eq!(
            out,
            ["add x21, x20, x20, lsl #1", "add x21, x22, x21, lsl #1"]
        );
        let out = emit_fused(x, i32c(7), a, IrType::I32, false, &homes);
        assert_eq!(out, ["sub w21, w20, w20, lsl #3", "sub w21, w22, w21"]);
        // a - x*3 = a + x*(-3).
        let out = emit_fused(x, i64c(3), a, IrType::I64, true, &homes);
        assert_eq!(out, ["sub x21, x20, x20, lsl #2", "add x21, x22, x21"]);
        // The constant on the left is the same product.
        let out = emit_fused(i32c(5), x, a, IrType::I32, false, &homes);
        assert_eq!(out, ["add w21, w20, w20, lsl #2", "add w21, w22, w21"]);
        // The destination is the addend: the product goes to the scratch.
        let out = emit_fused(
            x,
            i64c(9),
            a,
            IrType::I64,
            false,
            &[(1, 20), (2, 22), (3, 22)],
        );
        assert_eq!(out, ["add x2, x20, x20, lsl #3", "add x22, x22, x2"]);
        // A small constant addend is an immediate; a large one, or a plan
        // that needs its own second instruction, keeps the multiplier.
        let out = emit_fused(x, i32c(3), i32c(7), IrType::I32, false, &homes);
        assert_eq!(out, ["add w21, w20, w20, lsl #1", "add w21, w21, #7"]);
        let out = emit_fused(x, i32c(3), i32c(-7), IrType::I32, false, &homes);
        assert_eq!(out, ["add w21, w20, w20, lsl #1", "sub w21, w21, #7"]);
        for (c, addend) in [(3, 5000), (6, 7), (7, 7)] {
            let out = emit_fused(x, i64c(c), i64c(addend), IrType::I64, false, &homes);
            assert!(
                out.iter().any(|l| l.starts_with("madd ")),
                "c={c} a={addend} {out:?}"
            );
        }
        // An FP-homed result is produced in x0 and moved with `fmov`.
        let out = emit_fused(
            x,
            i64c(3),
            a,
            IrType::I64,
            false,
            &[(1, 20), (2, 22), (3, 40)],
        );
        assert_eq!(
            out,
            [
                "add x0, x20, x20, lsl #1",
                "add x0, x22, x0",
                "fmov d16, x0"
            ]
        );
        // No plan (11): `madd` with the constant materialized.
        let out = emit_fused(x, i64c(11), a, IrType::I64, false, &homes);
        assert!(
            out.iter().any(|l| l.starts_with("madd x21, x20, x2, x22")),
            "{out:?}"
        );
    }

    /// The loop hoist's question -- does `x * c` need a register for `c`? --
    /// is answered "no" exactly for the one-instruction plans, in every view
    /// the type's multiplies use, and the emitted multiply agrees: no `mov`,
    /// no `mul`, one shifted `add`/`sub`.
    #[test]
    fn constant_free_multipliers_are_the_one_instruction_plans() {
        for (c, ty, free) in [
            (3i64, IrType::I32, true),
            (9, IrType::U32, true),
            (33, IrType::I64, true),
            (-3, IrType::I64, true),
            (-15, IrType::U32, true),
            (0x8000_0001, IrType::U32, true),
            (0x8000_0001, IrType::I64, true),
            (-3, IrType::I16, true),
            // Two-instruction plans keep the register `madd` reads.
            (6, IrType::I64, false),
            (7, IrType::I32, false),
            (31, IrType::U32, false),
            // No plan, or no plan in the 64-bit view.
            (1000, IrType::I64, false),
            (0xffff_fffd, IrType::I64, false),
            (5, IrType::F64, false),
        ] {
            assert_eq!(mul_needs_no_constant(c as u64, ty), free, "{c} {ty:?}");
            if !free || !matches!(ty, IrType::I32 | IrType::U32 | IrType::I64) {
                continue;
            }
            let homes = [(1u32, 20u8), (3, 21)];
            let out = emit(
                Operand::Value(Value(1)),
                Operand::Const(IrConst::I64(c)),
                ty,
                &homes,
            );
            assert_eq!(out.len(), 1, "x * {c} ({ty:?}): {out:?}");
            assert!(
                out[0].starts_with("add ") || out[0].starts_with("sub "),
                "x * {c} ({ty:?}): {out:?}"
            );
        }
    }
}
