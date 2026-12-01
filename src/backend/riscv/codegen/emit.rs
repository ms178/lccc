use crate::backend::call_abi::{CallAbiConfig, CallArgClass};
use crate::backend::cast::FloatOp;
use crate::backend::common::PtrDirective;
use crate::backend::inline_asm::emit_inline_asm_common;
use crate::backend::regalloc::{PhysReg, RaConfig};
use crate::backend::state::{CodegenState, StackSlot};
use crate::backend::traits::ArchCodegen;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::delegate_to_impl;
use crate::ir::reexports::{
    AtomicOrdering, AtomicRmwOp, BlockId, IntrinsicOp, IrBinOp, IrCmpOp, IrConst, IrFunction,
    Operand, Value,
};
use std::sync::Arc;

/// RISC-V callee-saved registers always available for register allocation.
/// s0 is the frame pointer.
/// These 6 registers are always safe to allocate: s1, s7-s11.
/// PhysReg encoding: 1=s1, 7=s7, 8=s8, 9=s9, 10=s10, 11=s11.
pub(super) const RISCV_CALLEE_SAVED: [PhysReg; 6] = [
    PhysReg(1),
    PhysReg(7),
    PhysReg(8),
    PhysReg(9),
    PhysReg(10),
    PhysReg(11),
];

/// Additional callee-saved registers available for allocation.
/// s2-s6 were originally reserved for call argument staging, but the current
/// three-phase staging strategy uses only caller-saved t3/t4/t5, so all five
/// are now unconditionally available for the register allocator, giving up to
/// 11 callee-saved registers total (vs. 6 without these).
/// PhysReg(2)=s2, PhysReg(3)=s3, PhysReg(4)=s4, PhysReg(5)=s5, PhysReg(6)=s6.
pub(super) const CALL_TEMP_CALLEE_SAVED: [PhysReg; 5] =
    [PhysReg(2), PhysReg(3), PhysReg(4), PhysReg(5), PhysReg(6)];

/// GP physical registers safe as register bases for `const_offset_fold_reg_base_ok`:
/// `s1..s11` (`1..=11`) and caller-saved `a0..a7` (`12..=19`), strictly disjoint
/// from emitter scratch (`t0..t6`) and frame pointer (`s0`).
pub(super) const fn riscv_const_fold_base_reg(reg: PhysReg) -> bool {
    matches!(reg.0, 1..=19)
}

/// Map a PhysReg index to its RISC-V register name.
///
/// The allocator-visible GPR space: 1..=11 are the callee-saved s1–s11,
/// 12..=19 are the caller-saved argument registers a0–a7 (Phase-2 homes;
/// never saved/restored by the prologue).  Emitter scratch (t0–t6, t2 =
/// static chain / indirect-call target) is outside the pool.
pub(super) fn callee_saved_name(reg: PhysReg) -> &'static str {
    match reg.0 {
        1 => "s1",
        2 => "s2",
        3 => "s3",
        4 => "s4",
        5 => "s5",
        6 => "s6",
        7 => "s7",
        8 => "s8",
        9 => "s9",
        10 => "s10",
        11 => "s11",
        12 => "a0",
        13 => "a1",
        14 => "a2",
        15 => "a3",
        16 => "a4",
        17 => "a5",
        18 => "a6",
        19 => "a7",
        _ => unreachable!("invalid RISC-V allocatable register index"),
    }
}

/// Scan inline asm instructions in a function and collect any callee-saved
/// registers that are used via specific constraints, listed in clobbers, or
/// reachable when GP/memory scratch demand overflows `RISCV_GP_SCRATCH`.
pub(super) fn collect_inline_asm_callee_saved_riscv(func: &IrFunction, used: &mut Vec<PhysReg>) {
    const ALL_RISCV_CALLEE_SAVED: [PhysReg; 11] = [
        PhysReg(1),
        PhysReg(2),
        PhysReg(3),
        PhysReg(4),
        PhysReg(5),
        PhysReg(6),
        PhysReg(7),
        PhysReg(8),
        PhysReg(9),
        PhysReg(10),
        PhysReg(11),
    ];
    fn caller_scratch_slot_by_name(name: &str) -> Option<usize> {
        let name = crate::backend::inline_asm::normalize_inline_asm_reg_name(name);
        match name {
            "t0" | "x5" => Some(0),
            "t1" | "x6" => Some(1),
            "t2" | "x7" => Some(2),
            "t3" | "x28" => Some(3),
            "t4" | "x29" => Some(4),
            "t5" | "x30" => Some(5),
            "t6" | "x31" => Some(6),
            "a2" | "x12" => Some(7),
            "a3" | "x13" => Some(8),
            "a4" | "x14" => Some(9),
            "a5" | "x15" => Some(10),
            "a6" | "x16" => Some(11),
            "a7" | "x17" => Some(12),
            "a0" | "x10" => Some(13),
            "a1" | "x11" => Some(14),
            _ => None,
        }
    }
    fn constraint_to_caller_scratch(c: &str) -> Option<usize> {
        if c.starts_with('{') && c.ends_with('}') {
            return caller_scratch_slot_by_name(&c[1..c.len() - 1]);
        }
        caller_scratch_slot_by_name(c)
    }
    crate::backend::stack_layout::collect_inline_asm_callee_saved_with_overflow(
        func,
        used,
        constraint_to_callee_saved_riscv,
        riscv_reg_to_callee_saved,
        constraint_to_caller_scratch,
        caller_scratch_slot_by_name,
        |_| false,
        &ALL_RISCV_CALLEE_SAVED,
        15,
    );
}

/// Map a RISC-V register name to its PhysReg index, if it is callee-saved.
fn riscv_reg_to_callee_saved(name: &str) -> Option<PhysReg> {
    let name = crate::backend::inline_asm::normalize_inline_asm_reg_name(name);
    match name {
        "s1" | "x9" => Some(PhysReg(1)),
        "s2" | "x18" => Some(PhysReg(2)),
        "s3" | "x19" => Some(PhysReg(3)),
        "s4" | "x20" => Some(PhysReg(4)),
        "s5" | "x21" => Some(PhysReg(5)),
        "s6" | "x22" => Some(PhysReg(6)),
        "s7" | "x23" => Some(PhysReg(7)),
        "s8" | "x24" => Some(PhysReg(8)),
        "s9" | "x25" => Some(PhysReg(9)),
        "s10" | "x26" => Some(PhysReg(10)),
        "s11" | "x27" => Some(PhysReg(11)),
        _ => None,
    }
}

/// Check if a constraint string refers to a specific RISC-V callee-saved register.
fn constraint_to_callee_saved_riscv(constraint: &str) -> Option<PhysReg> {
    if constraint.starts_with('{') && constraint.ends_with('}') {
        let reg = &constraint[1..constraint.len() - 1];
        return riscv_reg_to_callee_saved(reg);
    }
    riscv_reg_to_callee_saved(constraint)
}

pub(super) const RISCV_ARG_REGS: [&str; 8] = ["a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7"];

/// RISC-V 64 code generator. Implements the ArchCodegen trait for the shared framework.
/// Uses standard RISC-V calling convention with register allocation for hot values.
pub struct RiscvCodegen {
    pub(crate) state: CodegenState,
    pub(super) current_return_type: IrType,
    /// True when the current function returns a 16-bit half-float (`_Float16`/`__bf16`) in `fa0`.
    pub(super) func_ret_is_f128_sse: bool,
    /// True when the call just emitted returns a 16-bit half-float (`_Float16`/`__bf16`) in `fa0`.
    pub(super) call_ret_is_f128_sse: bool,
    /// Number of named integer params for current variadic function.
    pub(super) va_named_gp_count: usize,
    /// Total bytes of named params that overflow to the caller's stack.
    pub(super) va_named_stack_bytes: usize,
    /// Dest value-ids of Clz/Ctz/Popcount results on ≤32-bit integer types:
    /// provably in [0, 32], so their I32→I64 widening casts need no `sext.w`
    /// (the count emitters leave a non-negative total in a full 64-bit
    /// register -- the branch-free clz/ctz/popcount tails all end in an `andi`
    /// bounded sum; a `lw` of the stored 4-byte value sign-extends a
    /// non-negative value, which is the identity). Per-definition, never propagated
    /// through derived arithmetic (the x86-64 backend's bitop_nonneg_values
    /// transfer).
    pub(super) bitop_nonneg_values: FxHashSet<u32>,
    /// Current frame size (below s0, not including the register save area above s0).
    pub(super) current_frame_size: i64,
    /// Whether the current function is variadic.
    pub(super) is_variadic: bool,
    /// The GP argument registers (bit k = a_k) the call being emitted
    /// passes values in, armed by `emit_call_reg_args_impl` from the
    /// authoritative `CallArgClass` list and published on the call line as
    /// the peephole's `CALL_READS_TAG` annotation.  `None`: a class this
    /// does not model, so the call is published unannotated and the
    /// peephole keeps assuming it reads every caller-saved register.
    pub(super) call_gp_reads: Option<u8>,
    /// The suppressed call's annotation mask (`call_gp_reads`, plus
    /// `CALL_READS_CHAIN`), for the sibling call's tail line
    /// (`emit_return_impl`).
    pub(super) sibcall_reads: Option<u16>,
    /// A `SetStaticChain` wrote t2 for the next call (the IR places it
    /// immediately before the call it serves); taken by
    /// `emit_call_instruction_impl`, which publishes it as
    /// `CALL_READS_CHAIN`.
    pub(super) static_chain_armed: bool,
    /// Scratch register indices for inline asm allocation.
    pub(super) asm_gp_scratch_idx: usize,
    pub(super) asm_fp_scratch_idx: usize,
    /// Callee-saved registers borrowed by inline asm scratch allocation that need
    /// save/restore. When all caller-saved registers are exhausted, the scratch
    /// allocator borrows a callee-saved register, saves it to the stack before
    /// input loading, and restores it after output storing.
    pub(super) asm_borrowed_callee_saved: Vec<String>,
    /// Register allocation results for the current function.
    pub(super) reg_assignments: FxHashMap<u32, PhysReg>,
    /// Which callee-saved registers are used and need save/restore.
    pub(super) used_callee_saved: Vec<PhysReg>,
    /// Whether to suppress linker relaxation (-mno-relax).
    pub(super) no_relax: bool,
    /// Current function (for definition lookups in consumer-side
    /// rematerialisation gates; raw pointer mirrors the x86-64 backend).
    pub(super) current_func: Option<*const IrFunction>,
    /// Frameless-leaf mode: no call points, no stack traffic, zero frame —
    /// the prologue/epilogue (ra/s0 saves, sp adjust, s0 setup) are skipped
    /// entirely and the function is entered and left through `ra` untouched.
    pub(super) frameless_leaf: bool,
    /// Whether the function's only `call` is the hidden dynamic-TLS resolver.
    /// Established with the frame size (which already walks the IR) via
    /// `riscv_call_free_ir(func, true)` and consumed by both the a0 homing and
    /// the RA-only frame gate, so the two can never disagree about what counts
    /// as a call.
    pub(super) tls_resolver_only: bool,
    /// A hidden TLS resolver call needs `ra` saved, but when there are no
    /// stack slots or callee-saved value homes it does not need an s0 frame.
    pub(super) ra_only_frame: bool,
    /// No value slot, alloca or return buffer: the frame is the frame record
    /// and the callee saves alone (set with the frame size).
    pub(super) slot_free: bool,
    /// The frame-pointer-free frame of `fp_less_frame_ok`: ra and the
    /// callee-saved registers, sp-relative, no s0 setup.
    pub(super) fp_less_frame: bool,
    /// The current function returns a flattened float struct in fa0/fa1/a0
    /// (`call_abi::hidden_fp_agg_return`): the s0-relative offset of the
    /// private buffer its hidden return pointer is homed as, and the class.
    pub(super) fp_ret_buffer: Option<(i64, crate::common::types::FpAggClass)>,
}

impl RiscvCodegen {
    pub fn new() -> Self {
        Self::new_with_ra_config(Arc::new(RaConfig::from_process_env()))
    }

    pub(crate) fn new_with_ra_config(ra_config: Arc<RaConfig>) -> Self {
        Self {
            state: CodegenState::new_with_ra_config(ra_config),
            current_return_type: IrType::I64,
            func_ret_is_f128_sse: false,
            call_ret_is_f128_sse: false,
            va_named_gp_count: 0,
            va_named_stack_bytes: 0,
            bitop_nonneg_values: FxHashSet::default(),
            current_frame_size: 0,
            is_variadic: false,
            call_gp_reads: None,
            sibcall_reads: None,
            static_chain_armed: false,
            asm_gp_scratch_idx: 0,
            asm_fp_scratch_idx: 0,
            asm_borrowed_callee_saved: Vec::new(),
            reg_assignments: FxHashMap::default(),
            used_callee_saved: Vec::new(),
            no_relax: false,
            current_func: None,
            frameless_leaf: false,
            tls_resolver_only: false,
            ra_only_frame: false,
            slot_free: false,
            fp_less_frame: false,
            fp_ret_buffer: None,
        }
    }

    /// Disable jump table emission (-fno-jump-tables).
    pub fn set_no_jump_tables(&mut self, enabled: bool) {
        self.state.no_jump_tables = enabled;
    }

    /// Enable position-independent code generation (-fPIC/-fpie).
    pub fn set_pic(&mut self, pic: bool) {
        self.state.pic_mode = pic;
    }

    /// Suppress linker relaxation (-mno-relax).
    pub fn set_no_relax(&mut self, enabled: bool) {
        self.no_relax = enabled;
    }

    /// Apply all relevant options from a `CodegenOptions` struct.
    pub fn apply_options(&mut self, opts: &crate::backend::CodegenOptions) {
        self.state.disable_regalloc = opts.disable_regalloc;
        self.state.apply_tls_options(opts);
        self.set_pic(opts.pic || opts.pie);
        self.state.pie_mode = opts.pie;
        self.set_no_jump_tables(opts.no_jump_tables);
        self.set_no_relax(opts.no_relax);
        self.state.emit_cfi = opts.emit_cfi;
    }

    /// Emit `.option norelax` if -mno-relax is set.
    pub fn emit_pre_directives(&mut self) {
        if self.no_relax {
            self.state.emit(".option norelax");
        }
    }

    /// Load comparison operands into t1 and t2, then sign/zero-extend
    /// sub-64-bit types. Shared by emit_cmp and emit_fused_cmp_branch.
    pub(super) fn emit_cmp_operand_load(&mut self, lhs: &Operand, rhs: &Operand, ty: IrType) {
        self.operand_to_t0(lhs);
        self.state.emit("    mv t1, t0");
        self.operand_to_t0(rhs);
        self.state.emit("    mv t2, t0");
        self.emit_cmp_extend("t1", ty);
        self.emit_cmp_extend("t2", ty);
    }

    /// Put a compare operand in `reg` into the rv64 form its compare type is
    /// compared in: unsigned types zero-extended, signed types sign-extended
    /// from their width; I64/U64/Ptr need nothing.
    /// [`super::comparison::cmp_const_value`] models the same extension for
    /// a constant operand.
    pub(super) fn emit_cmp_extend(&mut self, reg: &str, ty: IrType) {
        match ty {
            IrType::U8 => self
                .state
                .emit_fmt(format_args!("    andi {reg}, {reg}, 0xff")),
            IrType::U16 => {
                self.state
                    .emit_fmt(format_args!("    slli {reg}, {reg}, 48"));
                self.state
                    .emit_fmt(format_args!("    srli {reg}, {reg}, 48"));
            }
            IrType::U32 => {
                self.state
                    .emit_fmt(format_args!("    slli {reg}, {reg}, 32"));
                self.state
                    .emit_fmt(format_args!("    srli {reg}, {reg}, 32"));
            }
            IrType::I8 => {
                self.state
                    .emit_fmt(format_args!("    slli {reg}, {reg}, 56"));
                self.state
                    .emit_fmt(format_args!("    srai {reg}, {reg}, 56"));
            }
            IrType::I16 => {
                self.state
                    .emit_fmt(format_args!("    slli {reg}, {reg}, 48"));
                self.state
                    .emit_fmt(format_args!("    srai {reg}, {reg}, 48"));
            }
            IrType::I32 => self.state.emit_fmt(format_args!("    sext.w {reg}, {reg}")),
            _ => {} // I64/U64/Ptr: no extension needed
        }
    }

    // --- RISC-V helpers ---

    /// Check if an immediate fits in a 12-bit signed field.
    pub(super) fn fits_imm12(val: i64) -> bool {
        (-2048..=2047).contains(&val)
    }

    /// Emit: store `reg` to `offset(s0)`, handling large offsets via t6.
    pub(super) fn emit_store_to_s0(&mut self, reg: &str, offset: i64, store_instr: &str) {
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    {} {}, {}(s0)", store_instr, reg, offset));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state.emit("    add t6, s0, t6");
            self.state
                .emit_fmt(format_args!("    {} {}, 0(t6)", store_instr, reg));
        }
    }

    /// Emit: load from `offset(base)` into `dest`, handling large offsets via t6.
    pub(super) fn emit_load_from_reg(
        state: &mut crate::backend::state::CodegenState,
        dest: &str,
        base: &str,
        offset: i64,
        load_instr: &str,
    ) {
        if Self::fits_imm12(offset) {
            state.emit_fmt(format_args!(
                "    {} {}, {}({})",
                load_instr, dest, offset, base
            ));
        } else {
            state.emit_fmt(format_args!("    li t6, {}", offset));
            state.emit_fmt(format_args!("    add t6, {}, t6", base));
            state.emit_fmt(format_args!("    {} {}, 0(t6)", load_instr, dest));
        }
    }

    /// Emit: load from `offset(s0)` into `reg`, handling large offsets via t6.
    /// A switch-tree constant in the register form the tree compares: a
    /// word sign-extended (what `li` of the 32-bit value builds), a
    /// doubleword as is.
    fn switch_tree_constant(value: i64, ty: IrType) -> i64 {
        if matches!(ty, IrType::I32 | IrType::U32) {
            i64::from(value as i32)
        } else {
            value
        }
    }

    pub(super) fn emit_load_from_s0(&mut self, reg: &str, offset: i64, load_instr: &str) {
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    {} {}, {}(s0)", load_instr, reg, offset));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state.emit("    add t6, s0, t6");
            self.state
                .emit_fmt(format_args!("    {} {}, 0(t6)", load_instr, reg));
        }
    }

    /// Emit: `dest_reg = s0 + offset`, handling large offsets.
    pub(super) fn emit_addi_s0(&mut self, dest_reg: &str, offset: i64) {
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    addi {}, s0, {}", dest_reg, offset));
        } else {
            self.state
                .emit_fmt(format_args!("    li {}, {}", dest_reg, offset));
            self.state
                .emit_fmt(format_args!("    add {}, s0, {}", dest_reg, dest_reg));
        }
    }

    /// Compute the address of an alloca into `dest`, handling over-aligned allocas.
    /// For normal allocas: `dest = s0 + offset`.
    /// For over-aligned allocas: `dest = (s0 + offset + align-1) & -align`.
    ///
    /// The over-aligned form works in `dest` alone: the rounding bias folds
    /// into the frame offset, and the low bits clear with `andi` (whose
    /// 12-bit immediate holds `-align` up to 2048) or a shift pair.  The
    /// old sequence staged both constants in t6 and so destroyed a `dest`
    /// of t6 (the AArch64 twin of this helper faulted that way through
    /// x17: gcc.c-torture execute/pr92904.c).
    pub(super) fn emit_alloca_addr(&mut self, dest: &str, val_id: u32, offset: i64) {
        if let Some(align) = self.state.alloca_over_align(val_id) {
            self.emit_addi_s0(dest, offset + align as i64 - 1);
            if align <= 2048 {
                self.state.emit_fmt(format_args!(
                    "    andi {}, {}, {}",
                    dest,
                    dest,
                    -(align as i64)
                ));
            } else {
                let shift = align.trailing_zeros();
                self.state
                    .emit_fmt(format_args!("    srli {}, {}, {}", dest, dest, shift));
                self.state
                    .emit_fmt(format_args!("    slli {}, {}, {}", dest, dest, shift));
            }
        } else {
            self.emit_addi_s0(dest, offset);
        }
    }

    /// Bias a frame-slot offset by any outstanding stack-pointer adjustment.
    ///
    /// `emit_acc_save` lowers sp by 16 for the duration of an emission that
    /// would otherwise clobber the accumulator, and RISC-V addresses every slot
    /// sp-relative, so offsets computed inside that window must be biased by
    /// the same delta. `emit_addi_sp` (which moves sp itself) is deliberately
    /// NOT biased. The field is zero outside the protected window, so existing
    /// codegen is unchanged.
    #[inline]
    fn slot_offset(&self, offset: i64) -> i64 {
        offset + self.state.out.rsp_frame_size
    }

    /// Emit: store `reg` to `offset(sp)`, handling large offsets via t6.
    pub(super) fn emit_store_to_sp(&mut self, reg: &str, offset: i64, store_instr: &str) {
        let offset = self.slot_offset(offset);
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    {} {}, {}(sp)", store_instr, reg, offset));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state.emit("    add t6, sp, t6");
            self.state
                .emit_fmt(format_args!("    {} {}, 0(t6)", store_instr, reg));
        }
    }

    /// Emit: load from `offset(sp)` into `reg`, handling large offsets via t6.
    pub(super) fn emit_load_from_sp(&mut self, reg: &str, offset: i64, load_instr: &str) {
        let offset = self.slot_offset(offset);
        if Self::fits_imm12(offset) {
            self.state
                .emit_fmt(format_args!("    {} {}, {}(sp)", load_instr, reg, offset));
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", offset));
            self.state.emit("    add t6, sp, t6");
            self.state
                .emit_fmt(format_args!("    {} {}, 0(t6)", load_instr, reg));
        }
    }

    /// Emit: `sp = sp + imm`, handling large immediates via t6.
    pub(super) fn emit_addi_sp(&mut self, imm: i64) {
        if Self::fits_imm12(imm) {
            self.state
                .emit_fmt(format_args!("    addi sp, sp, {}", imm));
        } else if imm > 0 {
            self.state.emit_fmt(format_args!("    li t6, {}", imm));
            self.state.emit("    add sp, sp, t6");
        } else {
            self.state.emit_fmt(format_args!("    li t6, {}", -imm));
            self.state.emit("    sub sp, sp, t6");
        }
    }

    /// Load an operand into t0.
    pub(super) fn operand_to_t0(&mut self, op: &Operand) {
        match op {
            Operand::Const(c) => {
                self.state.reg_cache.invalidate_acc();
                match c {
                    IrConst::I8(v) => self.state.emit_fmt(format_args!("    li t0, {}", v)),
                    IrConst::I16(v) => self.state.emit_fmt(format_args!("    li t0, {}", v)),
                    IrConst::I32(v) => self.state.emit_fmt(format_args!("    li t0, {}", v)),
                    IrConst::I64(v) => self.state.emit_fmt(format_args!("    li t0, {}", v)),
                    IrConst::F32(v) => {
                        let bits = v.to_bits() as u64;
                        self.state
                            .emit_fmt(format_args!("    li t0, {}", bits as i64));
                    }
                    IrConst::D32(v) => {
                        self.state
                            .emit_fmt(format_args!("    li t0, {}", *v as i64));
                    }
                    IrConst::D64(v) => {
                        self.state
                            .emit_fmt(format_args!("    li t0, {}", *v as i64));
                    }
                    IrConst::F64(v) => {
                        let bits = v.to_bits();
                        self.state
                            .emit_fmt(format_args!("    li t0, {}", bits as i64));
                    }
                    IrConst::LongDouble(v, _) => {
                        let bits = v.to_bits();
                        self.state
                            .emit_fmt(format_args!("    li t0, {}", bits as i64));
                    }
                    IrConst::I128(v) => self
                        .state
                        .emit_fmt(format_args!("    li t0, {}", *v as i64)),
                    IrConst::Zero => self.state.emit("    li t0, 0"),
                }
            }
            Operand::Value(v) => {
                let is_alloca = self.state.is_alloca(v.0);
                if self.state.reg_cache.acc_has(v.0, is_alloca) {
                    return;
                }
                if let Some(&reg) = self.reg_assignments.get(&v.0) {
                    let reg_name = callee_saved_name(reg);
                    self.state.emit_fmt(format_args!("    mv t0, {}", reg_name));
                    self.state.reg_cache.set_acc(v.0, false);
                } else if let Some(slot) = self.state.get_slot(v.0) {
                    if is_alloca {
                        self.emit_alloca_addr("t0", v.0, slot.0);
                    } else {
                        self.emit_load_from_s0("t0", slot.0, "ld");
                    }
                    self.state.reg_cache.set_acc(v.0, is_alloca);
                } else if self.state.reg_cache.acc_has(v.0, false)
                    || self.state.reg_cache.acc_has(v.0, true)
                {
                } else {
                    // HARD GATE (ported from x86-64 session 26): a live
                    // operand value with no register home, no stack slot and
                    // no accumulator-cache entry cannot be materialised —
                    // this spot used to emit a silent `li t0, 0`, fabricating
                    // zero and corrupting whatever consumed it (same class
                    // as x86-64's sqlite3KeyInfoAlloc NULL store).  Reaching
                    // here means a producer/consumer handoff is broken; fail
                    // loudly.
                    //
                    // Rematerialisable GlobalAddr defs deliberately have no
                    // home: the address computation is omitted at the
                    // definition and every consumer rebuilds it — rebuild
                    // here (la/lla per the GOT check, mirroring
                    // emit_global_addr_impl).
                    let global_addr_name: Option<String> = self
                        .get_defining_instruction(v.0)
                        .and_then(|inst| match inst {
                            crate::ir::reexports::Instruction::GlobalAddr { name, .. } => {
                                Some(name.clone())
                            }
                            _ => None,
                        });
                    if let Some(name) = global_addr_name {
                        if self.state.needs_got(&name) {
                            self.state.emit_fmt(format_args!("    lga t0, {}", name));
                        } else {
                            self.state.emit_fmt(format_args!("    lla t0, {}", name));
                        }
                        self.state.reg_cache.set_acc(v.0, is_alloca);
                        return;
                    }
                    // Fallback for coalescing failures: a same-size Cast
                    // (U64<->I64 etc) or a Copy whose SOURCE has a home —
                    // materialize the source instead (x86-64
                    // print_cfs_group_stats precedent).
                    //
                    // Float-involving casts are value conversions
                    // (fcvt.d.l / fcvt.l.d), never bit-identical re-labels —
                    // cast_is_bitidentical_nop is the shared predicate the
                    // repo's other same-size-cast folds honor; anything it
                    // rejects still reaches the loud gate below.
                    let fallback_src: Option<Operand> = self
                        .get_defining_instruction(v.0)
                        .and_then(|def_inst| match def_inst {
                            crate::ir::reexports::Instruction::Cast {
                                src,
                                from_ty,
                                to_ty,
                                ..
                            } => {
                                if IrType::cast_is_bitidentical_nop(*from_ty, *to_ty) {
                                    Some(src.clone())
                                } else {
                                    None
                                }
                            }
                            crate::ir::reexports::Instruction::Copy { src, .. } => {
                                Some(src.clone())
                            }
                            _ => None,
                        });
                    if let Some(src_op) = fallback_src {
                        let src_has_home = match &src_op {
                            Operand::Value(src_v) => {
                                self.reg_assignments.contains_key(&src_v.0)
                                    || self.state.get_slot(src_v.0).is_some()
                                    || self
                                        .state
                                        .reg_cache
                                        .acc_has(src_v.0, self.state.is_alloca(src_v.0))
                                    || self
                                        .state
                                        .reg_cache
                                        .sec_has(src_v.0, self.state.is_alloca(src_v.0))
                            }
                            Operand::Const(_) => true,
                        };
                        if src_has_home {
                            self.operand_to_t0(&src_op);
                            self.state.reg_cache.set_acc(v.0, is_alloca);
                            return;
                        }
                    }
                    // Include the tail of the asm emitted so far: the
                    // instruction context around the failure is exactly what
                    // a soundness hunt needs, and it is otherwise lost
                    // because the panic aborts before the .s file is written.
                    let tail: Vec<&str> = {
                        let lines: Vec<&str> = self.state.out.buf.lines().collect();
                        let n = lines.len();
                        lines[n.saturating_sub(30)..].to_vec()
                    };
                    panic!(
                        "riscv64 codegen: operand_to_t0: value {} in function '{}' \
                         has no register home, no stack slot and no acc-cache \
                         entry — refusing to fabricate a value\n\
                         --- last {} asm lines ---\n{}",
                        v.0,
                        self.state.current_func_name,
                        tail.len(),
                        tail.join("\n")
                    );
                }
            }
        }
    }

    /// Store t0 to a value's location (register or stack slot).
    pub(super) fn store_t0_to(&mut self, dest: &Value) {
        if let Some(&reg) = self.reg_assignments.get(&dest.0) {
            let reg_name = callee_saved_name(reg);
            self.state.emit_fmt(format_args!("    mv {}, t0", reg_name));
        } else if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_s0("t0", slot.0, "sd");
        }
        self.state.reg_cache.set_acc(dest.0, false);
    }

    /// Find the instruction that defines `val_id` in the current function.
    /// Consumer-side rematerialisation (operand_to_t0's no-home gate)
    /// depends on this lookup locating slot-less defs — GlobalAddr dests in
    /// particular, whose addresses are deliberately never materialised at
    /// the definition.  Mirrors the x86-64 helper of the same name.
    pub(super) fn get_defining_instruction(
        &self,
        val_id: u32,
    ) -> Option<&crate::ir::reexports::Instruction> {
        let func_ptr = self.current_func?;
        let func = unsafe { &*func_ptr };

        for block in &func.blocks {
            for inst in &block.instructions {
                use crate::ir::reexports::Instruction;
                let dest_id = match inst {
                    Instruction::BinOp { dest, .. } => Some(dest.0),
                    Instruction::UnaryOp { dest, .. } => Some(dest.0),
                    Instruction::Cast { dest, .. } => Some(dest.0),
                    Instruction::GetElementPtr { dest, .. } => Some(dest.0),
                    Instruction::Load { dest, .. } => Some(dest.0),
                    Instruction::Cmp { dest, .. } => Some(dest.0),
                    Instruction::Phi { dest, .. } => Some(dest.0),
                    // GlobalAddr dests must be found: rematerialisable
                    // addresses have deliberately no home, so every
                    // consumer-side rebuild depends on this lookup.
                    Instruction::GlobalAddr { dest, .. } => Some(dest.0),
                    _ => None,
                };

                if dest_id == Some(val_id) {
                    return Some(inst);
                }
            }
        }
        None
    }

    // --- 128-bit integer helpers ---

    /// Load a 128-bit operand into t0 (low) : t1 (high).
    pub(super) fn operand_to_t0_t1(&mut self, op: &Operand) {
        match op {
            Operand::Const(c) => match c {
                IrConst::I128(v) => {
                    let low = *v as u64 as i64;
                    let high = (*v >> 64) as u64 as i64;
                    self.state.emit_fmt(format_args!("    li t0, {}", low));
                    self.state.emit_fmt(format_args!("    li t1, {}", high));
                }
                IrConst::Zero => {
                    self.state.emit("    li t0, 0");
                    self.state.emit("    li t1, 0");
                }
                IrConst::LongDouble(_, f128_bytes) => {
                    // _Float128 carrier constant: the 16 bytes ARE the
                    // value — stage bit-exactly (an f64 conversion here
                    // would integer-reinterpret the binary128 pattern).
                    let lo = u64::from_le_bytes(f128_bytes[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(f128_bytes[8..16].try_into().unwrap());
                    self.state
                        .emit_fmt(format_args!("    li t0, {}", lo as i64));
                    self.state
                        .emit_fmt(format_args!("    li t1, {}", hi as i64));
                }
                _ => {
                    self.operand_to_t0(op);
                    self.state.emit("    li t1, 0");
                }
            },
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    if self.state.is_alloca(v.0) {
                        self.emit_alloca_addr("t0", v.0, slot.0);
                        self.state.emit("    li t1, 0");
                    } else if self.state.is_i128_value(v.0) {
                        self.emit_load_from_s0("t0", slot.0, "ld");
                        self.emit_load_from_s0("t1", slot.0 + 8, "ld");
                    } else if let Some((src_id, offset, is_indirect)) =
                        self.state.get_f128_source(v.0)
                    {
                        // Tracked full-precision F128 value consumed in a
                        // 128-bit context (intrinsic results are typed F128
                        // but their U128-carrier consumers need all 16
                        // bytes); a typed load would zero the high half.
                        if is_indirect {
                            if let Some(ptr_slot) = self.state.get_slot(src_id) {
                                self.emit_load_from_s0("t5", ptr_slot.0, "ld");
                                if offset != 0 {
                                    self.emit_add_offset_to_addr_reg_impl(offset);
                                }
                                self.emit_load_pair_indirect_impl();
                                return;
                            }
                        } else if let Some(src_slot) = self.state.get_slot(src_id) {
                            let base = src_slot.0 + offset;
                            self.emit_load_from_s0("t0", base, "ld");
                            self.emit_load_from_s0("t1", base + 8, "ld");
                            return;
                        }
                        let _ = slot;
                    } else {
                        if let Some(&reg) = self.reg_assignments.get(&v.0) {
                            let reg_name = callee_saved_name(reg);
                            self.state.emit_fmt(format_args!("    mv t0, {}", reg_name));
                        } else {
                            self.emit_load_from_s0("t0", slot.0, "ld");
                        }
                        self.state.emit("    li t1, 0");
                    }
                } else if let Some(&reg) = self.reg_assignments.get(&v.0) {
                    let reg_name = callee_saved_name(reg);
                    self.state.emit_fmt(format_args!("    mv t0, {}", reg_name));
                    self.state.emit("    li t1, 0");
                } else {
                    self.state.emit("    li t0, 0");
                    self.state.emit("    li t1, 0");
                }
            }
        }
    }

    /// Store t0 (low) : t1 (high) to a 128-bit value's stack slot.
    pub(super) fn store_t0_t1_to(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_s0("t0", slot.0, "sd");
            self.emit_store_to_s0("t1", slot.0 + 8, "sd");
        }
    }

    /// Prepare a 128-bit binary operation: load lhs into t3:t4, rhs into t5:t6.
    pub(super) fn prep_i128_binop(&mut self, lhs: &Operand, rhs: &Operand) {
        self.operand_to_t0_t1(lhs);
        self.state.emit("    mv t3, t0");
        self.state.emit("    mv t4, t1");
        self.operand_to_t0_t1(rhs);
        self.state.emit("    mv t5, t0");
        self.state.emit("    mv t6, t1");
    }

    pub(super) fn store_for_type(ty: IrType) -> &'static str {
        match ty {
            IrType::I8 | IrType::U8 => "sb",
            IrType::I16 | IrType::U16 => "sh",
            IrType::I32 | IrType::U32 | IrType::F32 => "sw",
            _ => "sd",
        }
    }

    pub(super) fn load_for_type(ty: IrType) -> &'static str {
        match ty {
            IrType::I8 => "lb",
            IrType::U8 => "lbu",
            IrType::I16 => "lh",
            IrType::U16 => "lhu",
            IrType::I32 => "lw",
            IrType::U32 | IrType::F32 => "lwu",
            _ => "ld",
        }
    }

    /// Load the address of a pointer Value into the given register.
    pub(super) fn load_ptr_to_reg_rv(&mut self, ptr: &Value, reg: &str) {
        if let Some(slot) = self.state.get_slot(ptr.0) {
            if self.state.is_alloca(ptr.0) {
                self.emit_alloca_addr(reg, ptr.0, slot.0);
            } else {
                self.emit_load_from_s0(reg, slot.0, "ld");
            }
        }
    }
}

impl ArchCodegen for RiscvCodegen {
    fn debug_frame_home(&self, slot: crate::backend::state::StackSlot) -> Option<(u8, i64)> {
        // The ordinary prologue sets s0 (DWARF fp, register 8) to the top of
        // the frame and every stack slot is an s0-relative displacement.  The
        // frameless leaf and RA-only TLS frames never establish s0.
        (!self.frameless_leaf && !self.ra_only_frame && !self.fp_less_frame).then_some((8, slot.0))
    }

    /// Provenance markers for user inline-asm bodies: `#APP`/`#NO_APP`, as
    /// GCC emits them.  `#` starts a comment in RISC-V GAS syntax (and in
    /// the built-in assembler), so the markers are invisible to assemblers
    /// and objdump; the text peephole leaves every function holding one
    /// exactly as emitted (`peephole_common::inline_asm_protected_ranges`).
    fn asm_block_markers(&self) -> Option<(&'static str, &'static str)> {
        Some(("#APP", "#NO_APP"))
    }

    fn is_value_reg_assigned(&self, vid: u32) -> bool {
        self.reg_assignments.contains_key(&vid)
    }

    /// Top-level `asm("...")` is user text as well: bracket it so the text
    /// peephole leaves it alone.  The region is always terminated, so no
    /// later compiler instruction inherits the exemption.
    fn emit_toplevel_asm(&mut self, template: &str) {
        let (open, close) = ("#APP", "#NO_APP");
        self.state.emit(open);
        self.state.emit(template);
        self.state.emit(close);
    }

    fn emit_acc_save(&mut self) -> i64 {
        // RISC-V has no push and (unlike AArch64) no pre-indexed store, so the
        // save is `addi` + `sd`. Neither instruction touches a pending
        // compare's state. 16 bytes keeps sp 16-byte aligned and leaves the
        // slot emitters' imm12 range reachable.
        self.state.emit("    addi sp, sp, -16");
        self.state.emit("    sd t0, 0(sp)");
        16
    }

    fn emit_acc_restore(&mut self) {
        self.state.emit("    ld t0, 0(sp)");
        self.state.emit("    addi sp, sp, 16");
    }

    fn state(&mut self) -> &mut CodegenState {
        &mut self.state
    }
    fn state_ref(&self) -> &CodegenState {
        &self.state
    }

    fn mark_volatile_access(&mut self, begin: bool) {
        self.state.emit_fmt(format_args!(
            "    # LCCC_VOLATILE_{}",
            if begin { "BEGIN" } else { "END" }
        ));
    }

    fn ptr_directive(&self) -> PtrDirective {
        PtrDirective::Dword
    }

    fn get_phys_reg_for_value(&self, val_id: u32) -> Option<PhysReg> {
        self.reg_assignments.get(&val_id).copied()
    }

    fn const_offset_fold_reg_base_ok(&self, base: &Value) -> bool {
        if self.state.ra_config.no_folded_index_liveness {
            return false;
        }
        self.reg_assignments
            .get(&base.0)
            .is_some_and(|&phys| riscv_const_fold_base_reg(phys))
    }

    fn emit_reg_to_reg_move(&mut self, src: PhysReg, dest: PhysReg) {
        let s_name = callee_saved_name(src);
        let d_name = callee_saved_name(dest);
        self.state
            .emit_fmt(format_args!("    mv {}, {}", d_name, s_name));
    }

    fn emit_acc_to_phys_reg(&mut self, dest: PhysReg) {
        let d_name = callee_saved_name(dest);
        self.state.emit_fmt(format_args!("    mv {}, t0", d_name));
    }

    fn jump_mnemonic(&self) -> &'static str {
        "j"
    }
    fn trap_instruction(&self) -> &'static str {
        "ebreak"
    }

    fn peephole_for_metric(&self, text: String) -> String {
        crate::backend::riscv::codegen::peephole::peephole_optimize(text)
    }

    /// Dual-layout metric pair: the metric peephole is a free `text -> text`
    /// function, so both candidates can be evaluated concurrently by the shared
    /// scheduler (policy, counters and instrument labels live there).
    fn peephole_pair_for_metric(&self, first: String, second: String) -> (String, String) {
        crate::backend::metric_pair::run_metric_pair(
            "riscv64",
            first,
            second,
            crate::backend::riscv::codegen::peephole::peephole_optimize,
        )
    }

    /// `select(c, base + 1, base)` lowers to `seqz`/`snez` + `add[w]`
    /// instead of a branch around a copy (`comparison.rs`).
    fn supports_conditional_increment_select(&self) -> bool {
        true
    }

    /// `addw` sign-extends, so the fused increment reproduces the unfused
    /// `addw` + select only when Add and Select have one width: a U32 Add
    /// under a 64-bit Select (zero-extended arms) stays a plain select.
    fn accepts_conditional_increment_widths(
        &self,
        increment_ty: IrType,
        select_ty: IrType,
    ) -> bool {
        increment_ty.size() == select_ty.size()
    }

    fn emit_branch(&mut self, label: &str) {
        self.state.emit_fmt(format_args!("    jump {}, t6", label));
    }

    fn emit_branch_to_block(&mut self, block: BlockId) {
        // Fall-through elision, mirroring the shared default: RISC-V block
        // code has sequential fall-through semantics between adjacent
        // emitted blocks, so a `jump` to the physically next label is dead.
        // An empty address-taken block must still keep a distinct address.
        if self.state.next_block_label == Some(block)
            && !self.state.fallthrough_would_alias_observable_label()
        {
            self.state.branch_elided_into_next_block = true;
            return;
        }
        let out = &mut self.state.out;
        out.write_str("    jump .LBB");
        out.write_u64(block.0 as u64);
        out.write_str(", t6");
        out.newline();
    }

    fn emit_branch_nonzero(&mut self, label: &str) {
        let skip = self.state.fresh_label("skip");
        self.state.emit_fmt(format_args!("    beqz t0, {}", skip));
        self.state.emit_fmt(format_args!("    jump {}, t6", label));
        self.state.emit_fmt(format_args!("{}:", skip));
    }

    fn emit_jump_indirect(&mut self) {
        self.state.emit("    jr t0");
    }

    fn emit_switch(
        &mut self,
        val: &Operand,
        cases: &[(i64, BlockId)],
        default: &BlockId,
        ty: IrType,
    ) {
        if matches!(ty, IrType::I128 | IrType::U128) && !cases.is_empty() {
            self.emit_switch_wide(val, cases, default, Self::switch_branch_unless_high);
        } else {
            self.emit_switch_by_density(val, cases, default, ty);
        }
    }

    fn emit_switch_case_branch(&mut self, case_val: i64, label: &str, ty: IrType) {
        let skip = self.state.fresh_label("sw_skip");
        let use_32bit = matches!(
            ty,
            IrType::I32 | IrType::U32 | IrType::I16 | IrType::U16 | IrType::I8 | IrType::U8
        );
        if use_32bit {
            // Sign-extend both values to match; li already sign-extends on RV64
            self.state
                .emit_fmt(format_args!("    li t1, {}", case_val as i32 as i64));
            self.state.emit("    sext.w t2, t0");
            self.state
                .emit_fmt(format_args!("    bne t2, t1, {}", skip));
        } else {
            self.state.emit_fmt(format_args!("    li t1, {}", case_val));
            self.state
                .emit_fmt(format_args!("    bne t0, t1, {}", skip));
        }
        self.state.emit_fmt(format_args!("    jump {}, t6", label));
        self.state.emit_fmt(format_args!("{}:", skip));
    }

    fn supports_switch_tree(&self, ty: IrType) -> bool {
        matches!(
            ty,
            IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64 | IrType::Ptr
        )
    }

    fn emit_switch_tree_load(&mut self, val: &Operand, ty: IrType) {
        self.operand_to_t0(val);
        if matches!(ty, IrType::I32 | IrType::U32) {
            // Every compare reads the word sign-extended once, as `li`
            // builds the case constants (a U32 value lives zero-extended;
            // sign extension keeps equality and the unsigned order alike).
            // The chain extends into t2 at every case instead.
            self.state.emit("    sext.w t0, t0");
            self.state.reg_cache.invalidate_acc();
        }
    }

    fn emit_switch_tree_eq(&mut self, value: i64, label: &str, ty: IrType) {
        let value = Self::switch_tree_constant(value, ty);
        let skip = self.state.fresh_label("sw_skip");
        if value == 0 {
            self.state.emit_fmt(format_args!("    bnez t0, {skip}"));
        } else {
            self.state.emit_fmt(format_args!("    li t1, {value}"));
            self.state.emit_fmt(format_args!("    bne t0, t1, {skip}"));
        }
        self.state.emit_fmt(format_args!("    jump {label}, t6"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_tree_below(&mut self, pivot: i64, label: &str, ty: IrType) {
        let pivot = Self::switch_tree_constant(pivot, ty);
        let unsigned = ty.is_unsigned() || ty == IrType::Ptr;
        let skip = self.state.fresh_label("sw_skip");
        if pivot == 0 && !unsigned {
            self.state.emit_fmt(format_args!("    bgez t0, {skip}"));
        } else {
            let op = if unsigned { "bgeu" } else { "bge" };
            self.state.emit_fmt(format_args!("    li t1, {pivot}"));
            self.state.emit_fmt(format_args!("    {op} t0, t1, {skip}"));
        }
        self.state.emit_fmt(format_args!("    jump {label}, t6"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_tree_below_or_eq(&mut self, pivot: i64, below: &str, equal: &str, ty: IrType) {
        // The pivot `below` loaded into t1 serves the equality test too.
        let value = Self::switch_tree_constant(pivot, ty);
        self.emit_switch_tree_below(pivot, below, ty);
        let skip = self.state.fresh_label("sw_skip");
        if value == 0 && !(ty.is_unsigned() || ty == IrType::Ptr) {
            self.state.emit_fmt(format_args!("    bnez t0, {skip}"));
        } else {
            self.state.emit_fmt(format_args!("    bne t0, t1, {skip}"));
        }
        self.state.emit_fmt(format_args!("    jump {equal}, t6"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_tree_range(&mut self, lo: i64, hi: i64, label: &str, ty: IrType) {
        // `lo <= x <= hi` as `(x - lo) <=u (hi - lo)`.  A word difference
        // is the sign extension of the 32-bit one, which compares like it
        // against a span below 2^31 (a cluster is a list of case values);
        // a wider span zero-extends it first.
        let word = matches!(ty, IrType::I32 | IrType::U32);
        let (lo, hi) = (
            Self::switch_tree_constant(lo, ty),
            Self::switch_tree_constant(hi, ty),
        );
        let span = if word {
            i64::from((hi as i32).wrapping_sub(lo as i32) as u32)
        } else {
            hi.wrapping_sub(lo)
        };
        let w = if word { "w" } else { "" };
        match lo.checked_neg().filter(|d| (-2048..=2047).contains(d)) {
            Some(d) => self.state.emit_fmt(format_args!("    addi{w} t2, t0, {d}")),
            None => {
                self.state.emit_fmt(format_args!("    li t2, {lo}"));
                self.state.emit_fmt(format_args!("    sub{w} t2, t0, t2"));
            }
        }
        if word && span > i64::from(i32::MAX) {
            self.state.emit("    slli t2, t2, 32");
            self.state.emit("    srli t2, t2, 32");
        }
        let skip = self.state.fresh_label("sw_skip");
        self.state.emit_fmt(format_args!("    li t1, {span}"));
        self.state.emit_fmt(format_args!("    bltu t1, t2, {skip}"));
        self.state.emit_fmt(format_args!("    jump {label}, t6"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_jump_table(
        &mut self,
        val: &Operand,
        cases: &[(i64, BlockId)],
        default: &BlockId,
        _ty: IrType,
    ) {
        use crate::backend::traits::build_jump_table;
        let (table, min_val, range) = build_jump_table(cases, default);
        let table_label = self.state.fresh_label("jt");
        let default_label = default.as_label();

        self.operand_to_t0(val);

        if min_val != 0 {
            if let Some(delta) = min_val
                .checked_neg()
                .filter(|delta| (-2048..=2047).contains(delta))
            {
                self.state
                    .emit_fmt(format_args!("    addi t0, t0, {delta}"));
            } else {
                // In particular, -i64::MIN is not representable. Subtracting
                // the materialized base avoids both a debug overflow and a
                // wrapped immediate while preserving modulo-2^64 indexing.
                self.state.emit_fmt(format_args!("    li t1, {min_val}"));
                self.state.emit("    sub t0, t0, t1");
            }
        }
        let range_ok = self.state.fresh_label("range_ok");
        self.state.emit_fmt(format_args!("    li t1, {}", range));
        self.state
            .emit_fmt(format_args!("    bltu t0, t1, {}", range_ok));
        self.state
            .emit_fmt(format_args!("    jump {}, t6", default_label));
        self.state.emit_fmt(format_args!("{}:", range_ok));

        self.state
            .emit_fmt(format_args!("    lla t1, {}", table_label));
        self.state.emit("    slli t0, t0, 2");
        self.state.emit("    add t1, t1, t0");
        self.state.emit("    lw t0, 0(t1)");
        self.state
            .emit_fmt(format_args!("    lla t1, {}", table_label));
        self.state.emit("    add t1, t1, t0");
        self.state.emit("    jr t1");

        self.state.emit(".section .rodata");
        self.state.emit(".align 2");
        self.state.emit_fmt(format_args!("{}:", table_label));
        for target in &table {
            let target_label = target.as_label();
            self.state
                .emit_fmt(format_args!("    .word {} - {}", target_label, table_label));
        }
        self.state.restore_current_text_section();
        self.state.reg_cache.invalidate_all();
    }

    // ---- Standard trait methods (kept inline - arch-specific) ----
    fn emit_load_operand(&mut self, op: &Operand) {
        self.operand_to_t0(op)
    }
    fn emit_store_result(&mut self, dest: &Value) {
        self.store_t0_to(dest)
    }
    fn emit_save_acc(&mut self) {
        self.state.emit("    mv t3, t0");
    }
    fn emit_typed_store_indirect(&mut self, instr: &'static str, _ty: IrType) {
        // The value rides the accumulator (t0) per the emit_store_default
        // contract (emit_load_operand -> operand_to_t0); t3 is the SAVED-acc
        // scratch and holds an unrelated value here. Storing t3 wrote
        // garbage for every indirect store whose value wasn't explicitly
        // saved first (observed: F64 array element stores on riscv64).
        self.state.emit_fmt(format_args!("    {} t0, 0(t5)", instr));
    }
    fn emit_typed_load_indirect(&mut self, instr: &'static str) {
        self.state.emit_fmt(format_args!("    {} t0, 0(t5)", instr));
    }
    fn emit_add_secondary_to_acc(&mut self) {
        self.state.emit("    add t0, t1, t0");
    }
    fn emit_gep_add_const_to_acc(&mut self, offset: i64) {
        if offset != 0 {
            self.emit_add_imm_to_acc_impl(offset);
        }
    }
    fn emit_acc_to_secondary(&mut self) {
        self.state.emit("    mv t1, t0");
    }
    fn emit_reg_to_acc(&mut self, reg: PhysReg) {
        self.state
            .emit_fmt(format_args!("    mv t0, {}", callee_saved_name(reg)));
        // t0 no longer holds whatever the cache recorded.  x86-64, i686 and
        // ARM all invalidate here; riscv64 predated that discipline, so the
        // default emit_gep's general path (`emit_reg_to_acc(base);
        // emit_acc_to_secondary(); emit_load_operand(offset)`) hit a stale
        // acc entry for the OFFSET and skipped its load — the address became
        // base+base and every deref of the computed pointer went through a
        // wild doubled address (gcc.c-torture pr113787 / pr36034-2 SIGSEGV
        // at -O2, same signature as ARM's hash_table table[h]+table[h]).
        self.state.reg_cache.invalidate_acc();
    }
    fn emit_reg_to_secondary(&mut self, reg: PhysReg) {
        // Single home->secondary move: staging a register-resident GEP base
        // must not pass through the accumulator, which may still hold the
        // live offset the very next emit_load_operand needs (see the trait
        // default for the full rationale).  t1 is an untracked scratch in
        // the riscv64 cache, so no invalidation is needed here.
        self.state
            .emit_fmt(format_args!("    mv t1, {}", callee_saved_name(reg)));
    }
    fn emit_reg_to_addr(&mut self, reg: PhysReg) {
        self.state
            .emit_fmt(format_args!("    mv t5, {}", callee_saved_name(reg)));
    }
    fn emit_memcpy_store_dest_from_acc(&mut self) {
        self.state.emit("    mv t1, t5");
    }
    fn emit_memcpy_store_src_from_acc(&mut self) {
        self.state.emit("    mv t2, t5");
    }
    fn emit_call_store_i128_result(&mut self, _dest: &Value) {
        unreachable!("RISC-V uses custom emit_call_store_result");
    }
    fn emit_call_store_f128_result(&mut self, _dest: &Value) {
        unreachable!("RISC-V uses custom emit_call_store_result");
    }
    fn emit_call_move_f32_to_acc(&mut self) {
        self.state.emit("    fmv.x.w t0, fa0");
    }
    fn emit_call_move_f64_to_acc(&mut self) {
        self.state.emit("    fmv.x.d t0, fa0");
    }
    fn current_return_type(&self) -> IrType {
        self.current_return_type
    }
    fn set_call_ret_is_f128_sse(&mut self, is_f128: bool) {
        self.call_ret_is_f128_sse = is_f128;
    }
    fn emit_get_return_f128_second(&mut self, _dest: &Value) {}
    fn emit_set_return_f128_second(&mut self, _src: &Operand) {}
    fn emit_va_arg_struct(
        &mut self,
        _dest_ptr: &Value,
        _va_list_ptr: &Value,
        _size: usize,
        _align: usize,
    ) {
        panic!("VaArgStruct should not be emitted for RISC-V target");
    }

    // ---- ALU with different impl names ----
    fn emit_int_clz(&mut self, ty: IrType) {
        self.emit_clz(ty)
    }
    fn emit_int_ctz(&mut self, ty: IrType) {
        self.emit_ctz(ty)
    }
    fn emit_int_bswap(&mut self, ty: IrType) {
        self.emit_bswap(ty)
    }
    fn emit_int_popcount(&mut self, ty: IrType) {
        self.emit_popcount(ty)
    }
    fn emit_int_parity(&mut self, ty: IrType) {
        self.emit_parity(ty)
    }

    // ---- Float binop body uses different name ----
    fn emit_float_binop_impl(&mut self, mnemonic: &str, ty: IrType) {
        self.emit_float_binop_body(mnemonic, ty)
    }

    // ---- Inline asm / intrinsics ----
    fn emit_inline_asm(
        &mut self,
        template: &str,
        outputs: &[(String, Value, Option<String>)],
        inputs: &[(String, Operand, Option<String>)],
        clobbers: &[String],
        operand_types: &[IrType],
        goto_labels: &[(String, BlockId)],
        input_symbols: &[Option<String>],
    ) {
        let markers = self.asm_block_markers();
        emit_inline_asm_common(
            self,
            template,
            outputs,
            inputs,
            clobbers,
            operand_types,
            goto_labels,
            input_symbols,
            markers,
        );
        // Restore any callee-saved registers that were borrowed by the scratch
        // allocator. These were saved to the stack before input loading and need
        // to be restored now that all output stores are complete.
        // Entries are "saved:<reg>" after the save was emitted in load_input_to_reg.
        let borrowed = std::mem::take(&mut self.asm_borrowed_callee_saved);
        if !borrowed.is_empty() {
            for entry in borrowed.iter().rev() {
                if let Some(reg) = entry.strip_prefix("saved:") {
                    self.state.emit_fmt(format_args!("    ld {}, 0(sp)", reg));
                    self.state.emit("    addi sp, sp, 16");
                }
            }
        }
    }
    fn emit_intrinsic(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        self.emit_intrinsic_rv(dest, op, dest_ptr, args);
    }

    // All remaining methods delegate to self.method_name_impl(args...)
    delegate_to_impl! {
        // prologue
        fn calculate_stack_space(&mut self, func: &IrFunction) -> i64 => calculate_stack_space_impl;
        fn aligned_frame_size(&self, raw_space: i64) -> i64 => aligned_frame_size_impl;
        fn emit_prologue(&mut self, func: &IrFunction, frame_size: i64) => emit_prologue_impl;
        fn emit_epilogue(&mut self, frame_size: i64) => emit_epilogue_impl;
        fn emit_store_params(&mut self, func: &IrFunction) => emit_store_params_impl;
        fn emit_param_ref(&mut self, dest: &Value, param_idx: usize, ty: IrType) => emit_param_ref_impl;
        fn emit_epilogue_and_ret(&mut self, frame_size: i64) => emit_epilogue_and_ret_impl;
        fn store_instr_for_type(&self, ty: IrType) -> &'static str => store_instr_for_type_impl;
        fn load_instr_for_type(&self, ty: IrType) -> &'static str => load_instr_for_type_impl;
        // memory
        fn emit_store(&mut self, val: &Operand, ptr: &Value, ty: IrType) => emit_store_impl;
        fn emit_load(&mut self, dest: &Value, ptr: &Value, ty: IrType) => emit_load_impl;
        fn emit_store_with_const_offset(&mut self, val: &Operand, base: &Value, offset: i64, ty: IrType) => emit_store_with_const_offset_impl;
        fn emit_load_with_const_offset(&mut self, dest: &Value, base: &Value, offset: i64, ty: IrType) => emit_load_with_const_offset_impl;
        fn emit_typed_store_to_slot(&mut self, instr: &'static str, ty: IrType, slot: StackSlot) => emit_typed_store_to_slot_impl;
        fn emit_typed_load_from_slot(&mut self, instr: &'static str, slot: StackSlot) => emit_typed_load_from_slot_impl;
        fn emit_load_ptr_from_slot(&mut self, slot: StackSlot, val_id: u32) => emit_load_ptr_from_slot_impl;
        fn emit_add_offset_to_addr_reg(&mut self, offset: i64) => emit_add_offset_to_addr_reg_impl;
        fn emit_slot_addr_to_secondary(&mut self, slot: StackSlot, is_alloca: bool, val_id: u32) => emit_slot_addr_to_secondary_impl;
        fn emit_gep_direct_const(&mut self, slot: StackSlot, offset: i64) => emit_gep_direct_const_impl;
        fn emit_gep_indirect_const(&mut self, slot: StackSlot, offset: i64, val_id: u32) => emit_gep_indirect_const_impl;
        fn emit_add_imm_to_acc(&mut self, imm: i64) => emit_add_imm_to_acc_impl;
        fn emit_round_up_acc_to_16(&mut self) => emit_round_up_acc_to_16_impl;
        fn emit_sub_sp_by_acc(&mut self) => emit_sub_sp_by_acc_impl;
        fn emit_mov_sp_to_acc(&mut self) => emit_mov_sp_to_acc_impl;
        fn emit_mov_acc_to_sp(&mut self) => emit_mov_acc_to_sp_impl;
        fn emit_align_acc(&mut self, align: usize) => emit_align_acc_impl;
        fn emit_memcpy_load_dest_addr(&mut self, slot: StackSlot, is_alloca: bool, val_id: u32) => emit_memcpy_load_dest_addr_impl;
        fn emit_memcpy_load_src_addr(&mut self, slot: StackSlot, is_alloca: bool, val_id: u32) => emit_memcpy_load_src_addr_impl;
        fn emit_alloca_aligned_addr(&mut self, slot: StackSlot, val_id: u32) => emit_alloca_aligned_addr_impl;
        fn emit_alloca_aligned_addr_to_acc(&mut self, slot: StackSlot, val_id: u32) => emit_alloca_aligned_addr_to_acc_impl;
        fn emit_memcpy_impl(&mut self, size: usize) => emit_memcpy_impl_impl;
        // alu
        fn emit_float_neg(&mut self, ty: IrType) => emit_float_neg_impl;
        fn emit_int_neg(&mut self, ty: IrType) => emit_int_neg_impl;
        fn emit_int_not(&mut self, ty: IrType) => emit_int_not_impl;
        fn emit_int_binop(&mut self, dest: &Value, op: IrBinOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_int_binop_impl;
        fn emit_copy_i128(&mut self, dest: &Value, src: &Operand) => emit_copy_i128_impl;
        // comparison
        fn emit_float_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_float_cmp_impl;
        fn emit_f128_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand) => emit_f128_cmp_impl;
        fn emit_int_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_int_cmp_impl;
        fn emit_fused_cmp_branch(&mut self, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType, true_label: &str, false_label: &str) => emit_fused_cmp_branch_impl;
        fn emit_select(&mut self, dest: &Value, cond: &Operand, true_val: &Operand, false_val: &Operand, ty: IrType) => emit_select_impl;
        fn emit_conditional_increment_select(&mut self, dest: &Value, cond: &Operand, base: &Operand, increment_on_true: bool, ty: IrType) => emit_conditional_increment_select_impl;
        fn emit_fused_cmp_conditional_increment_select(&mut self, op: IrCmpOp, lhs: &Operand, rhs: &Operand, cmp_ty: IrType, base: &Operand, increment_on_true: bool, dest: &Value, sel_ty: IrType) => emit_fused_cmp_conditional_increment_select_impl;
        // GNU C nested-function direct static-chain calls.
        fn emit_get_static_chain(&mut self, dest: &Value) => emit_get_static_chain_impl;
        fn emit_set_static_chain(&mut self, src: &Operand) => emit_set_static_chain_impl;
        // GNU C nested-function trampolines + non-local goto.
        fn emit_init_trampoline(&mut self, buffer: &Value, chain: &Operand, func: &str) => emit_init_trampoline_impl;
        fn emit_nonlocal_goto_save(&mut self, frame: &Value, rbp_off: i64, rsp_off: i64) => emit_nonlocal_goto_save_impl;
        fn emit_nonlocal_goto(&mut self, chain: &Operand, up: usize, rbp_off: i64, rsp_off: i64, label: &str) => emit_nonlocal_goto_impl;
        // calls
        fn call_abi_config(&self) -> CallAbiConfig => call_abi_config_impl;
        fn emit_call_compute_stack_space(&self, arg_classes: &[CallArgClass], arg_types: &[IrType], struct_arg_aligns: &[Option<usize>], _struct_arg_classes: &[Vec<crate::common::types::EightbyteClass>], struct_arg_is_f128_sse: &[bool]) -> usize => emit_call_compute_stack_space_impl;
        fn emit_call_f128_pre_convert(&mut self, args: &[Operand], arg_classes: &[CallArgClass], arg_types: &[IrType], stack_arg_space: usize) -> usize => emit_call_f128_pre_convert_impl;
        fn emit_call_stack_args(&mut self, args: &[Operand], arg_classes: &[CallArgClass], arg_types: &[IrType], stack_arg_space: usize, fptr_spill: usize, f128_temp_space: usize, struct_arg_aligns: &[Option<usize>], _struct_arg_classes: &[Vec<crate::common::types::EightbyteClass>], _struct_arg_is_f128_sse: &[bool]) -> i64 => emit_call_stack_args_impl;
        fn emit_call_reg_args(&mut self, args: &[Operand], arg_classes: &[CallArgClass], arg_types: &[IrType], total_sp_adjust: i64, f128_temp_space: usize, stack_arg_space: usize, struct_arg_fp_agg_classes: &[Option<crate::common::types::FpAggClass>]) => emit_call_reg_args_impl;
        fn emit_call_instruction(&mut self, direct_name: Option<&str>, func_ptr: Option<&Operand>, indirect: bool, stack_arg_space: usize) => emit_call_instruction_impl;
        fn emit_call_cleanup(&mut self, stack_arg_space: usize, f128_temp_space: usize, indirect: bool) => emit_call_cleanup_impl;
        fn emit_call_store_result(&mut self, dest: &Value, return_type: IrType) => emit_call_store_result_impl;
        fn arm_sibcall_candidate(&mut self, info: &crate::ir::reexports::CallInfo) => riscv_sibcall_candidate_impl;
        fn emit_call_store_fp_agg_return(&mut self, buffer: &Operand, class: crate::common::types::FpAggClass, dest: Option<&Value>) => emit_call_store_fp_agg_return_impl;
        // globals
        fn emit_global_addr(&mut self, dest: &Value, name: &str) => emit_global_addr_impl;
        fn emit_label_addr(&mut self, dest: &Value, label: &str) => emit_label_addr_impl;
        fn emit_tls_global_addr(&mut self, dest: &Value, name: &str) => emit_tls_global_addr_impl;
        // cast
        fn emit_cast_instrs(&mut self, from_ty: IrType, to_ty: IrType) => emit_cast_instrs_impl;
        fn emit_cast(&mut self, dest: &Value, src: &Operand, from_ty: IrType, to_ty: IrType) => emit_cast_impl;
        // variadic
        fn emit_va_arg(&mut self, dest: &Value, va_list_ptr: &Value, result_ty: IrType) => emit_va_arg_impl;
        fn emit_va_start(&mut self, va_list_ptr: &Value) => emit_va_start_impl;
        fn emit_va_copy(&mut self, dest_ptr: &Value, src_ptr: &Value) => emit_va_copy_impl;
        // returns
        fn emit_return(&mut self, val: Option<&Operand>, frame_size: i64) => emit_return_impl;
        fn emit_return_i128_to_regs(&mut self) => emit_return_i128_to_regs_impl;
        fn emit_return_f128_to_reg(&mut self) => emit_return_f128_to_reg_impl;
        fn emit_return_f32_to_reg(&mut self) => emit_return_f32_to_reg_impl;
        fn emit_return_f64_to_reg(&mut self) => emit_return_f64_to_reg_impl;
        fn emit_return_int_to_reg(&mut self) => emit_return_int_to_reg_impl;
        fn emit_get_return_f64_second(&mut self, dest: &Value) => emit_get_return_f64_second_impl;
        fn emit_set_return_f64_second(&mut self, src: &Operand) => emit_set_return_f64_second_impl;
        fn emit_get_return_f32_second(&mut self, dest: &Value) => emit_get_return_f32_second_impl;
        fn emit_set_return_f32_second(&mut self, src: &Operand) => emit_set_return_f32_second_impl;
        // atomics
        fn emit_atomic_rmw(&mut self, dest: &Value, op: AtomicRmwOp, ptr: &Operand, val: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_rmw_impl;
        fn emit_atomic_cmpxchg(&mut self, dest: &Value, ptr: &Operand, expected: &Operand, desired: &Operand, ty: IrType, ordering: AtomicOrdering, failure_ordering: AtomicOrdering, returns_bool: bool) => emit_atomic_cmpxchg_impl;
        fn emit_atomic_load(&mut self, dest: &Value, ptr: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_load_impl;
        fn emit_atomic_store(&mut self, ptr: &Operand, val: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_store_impl;
        fn emit_fence(&mut self, ordering: AtomicOrdering) => emit_fence_impl;
        // float ops
        fn emit_float_binop(&mut self, dest: &Value, op: FloatOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_float_binop_impl;
        fn emit_f128_neg(&mut self, dest: &Value, src: &Operand) => emit_f128_neg_impl;
        // i128 ops
        fn emit_load_acc_pair(&mut self, op: &Operand) => emit_load_acc_pair_impl;
        fn emit_store_acc_pair(&mut self, dest: &Value) => emit_store_acc_pair_impl;
        fn emit_store_pair_to_slot(&mut self, slot: StackSlot) => emit_store_pair_to_slot_impl;
        fn emit_load_pair_from_slot(&mut self, slot: StackSlot) => emit_load_pair_from_slot_impl;
        fn emit_save_acc_pair(&mut self) => emit_save_acc_pair_impl;
        fn emit_store_pair_indirect(&mut self) => emit_store_pair_indirect_impl;
        fn emit_load_pair_indirect(&mut self) => emit_load_pair_indirect_impl;
        fn emit_i128_neg(&mut self) => emit_i128_neg_impl;
        fn emit_i128_not(&mut self) => emit_i128_not_impl;
        fn emit_sign_extend_acc_high(&mut self) => emit_sign_extend_acc_high_impl;
        fn emit_zero_acc_high(&mut self) => emit_zero_acc_high_impl;
        fn emit_i128_prep_binop(&mut self, lhs: &Operand, rhs: &Operand) => emit_i128_prep_binop_impl;
        fn emit_i128_add(&mut self) => emit_i128_add_impl;
        fn emit_i128_sub(&mut self) => emit_i128_sub_impl;
        fn emit_i128_mul(&mut self) => emit_i128_mul_impl;
        fn emit_i128_and(&mut self) => emit_i128_and_impl;
        fn emit_i128_or(&mut self) => emit_i128_or_impl;
        fn emit_i128_xor(&mut self) => emit_i128_xor_impl;
        fn emit_i128_shl(&mut self) => emit_i128_shl_impl;
        fn emit_i128_lshr(&mut self) => emit_i128_lshr_impl;
        fn emit_i128_ashr(&mut self) => emit_i128_ashr_impl;
        fn emit_i128_prep_shift_lhs(&mut self, lhs: &Operand) => emit_i128_prep_shift_lhs_impl;
        fn emit_i128_shl_const(&mut self, amount: u32) => emit_i128_shl_const_impl;
        fn emit_i128_lshr_const(&mut self, amount: u32) => emit_i128_lshr_const_impl;
        fn emit_i128_ashr_const(&mut self, amount: u32) => emit_i128_ashr_const_impl;
        fn emit_i128_divrem_call(&mut self, func_name: &str, lhs: &Operand, rhs: &Operand) => emit_i128_divrem_call_impl;
        fn emit_i128_store_result(&mut self, dest: &Value) => emit_i128_store_result_impl;
        fn emit_i128_to_float_call(&mut self, src: &Operand, from_signed: bool, to_ty: IrType) => emit_i128_to_float_call_impl;
        fn emit_float_to_i128_call(&mut self, src: &Operand, to_signed: bool, from_ty: IrType) => emit_float_to_i128_call_impl;
        fn emit_store_f128_xmm0(&mut self, dest: &Value) => emit_store_f128_a0_a1_result;
        fn emit_i128_cmp_eq(&mut self, is_ne: bool) => emit_i128_cmp_eq_impl;
        fn emit_i128_cmp_ordered(&mut self, op: IrCmpOp) => emit_i128_cmp_ordered_impl;
        fn emit_i128_cmp_store_result(&mut self, dest: &Value) => emit_i128_cmp_store_result_impl;
    }
}

impl Default for RiscvCodegen {
    fn default() -> Self {
        Self::new()
    }
}
