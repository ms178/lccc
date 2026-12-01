use super::asm_emitter::ARM_GP_SCRATCH;
use crate::backend::call_abi::ParamClass;
use crate::backend::call_abi::{CallAbiConfig, CallArgClass};
use crate::backend::common::PtrDirective;
use crate::backend::generation::ParamAllocaIndex;
use crate::backend::inline_asm::emit_inline_asm_common;
use crate::backend::regalloc::{PhysReg, RaConfig};
use crate::backend::state::{CodegenState, StackSlot};
use crate::backend::traits::ArchCodegen;
use crate::common::fp_contract::FpContract;
use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::common::types::IrType;
use crate::delegate_to_impl;
use crate::ir::reexports::{
    AtomicOrdering, AtomicRmwOp, BlockId, Instruction, IntrinsicOp, IrBinOp, IrCmpOp, IrConst,
    IrFunction, Operand, Value,
};
use std::sync::Arc;

/// Callee-saved registers available for register allocation: x19-x28.
/// x29=fp and x30=lr are excluded because the prologue owns them.
pub(super) const ARM_CALLEE_SAVED: [PhysReg; 10] = [
    PhysReg(19),
    PhysReg(20),
    PhysReg(21),
    PhysReg(22),
    PhysReg(23),
    PhysReg(24),
    PhysReg(25),
    PhysReg(26),
    PhysReg(27),
    PhysReg(28),
];

/// Caller-saved registers available for register allocation: x4-x8, x13, x14.
///
/// These are a subset of the AAPCS64 "corruptible" registers (x9-x15).
/// We exclude x9 (primary address register), x10 (memcpy source, secondary
/// scratch), x11 (memcpy loop counter), x12 (memcpy byte transfer), x15
/// (F128 large-offset scratch), and x16/x17/x18 (IP0/IP1/platform-reserved).
///
/// x13 and x14 have NO hardcoded scratch uses in the codegen. They only
/// appear in ARM_TMP_REGS (call argument staging) and ARM_GP_SCRATCH
/// (inline assembly scratch pool). Since caller-saved allocation only assigns
/// values whose live ranges do NOT span any call, the call staging use is safe.
/// Functions with inline assembly have the caller-saved pool disabled entirely.
pub(super) const ARM_CALLER_SAVED: [PhysReg; 7] = [
    PhysReg(4),
    PhysReg(5),
    PhysReg(6),
    PhysReg(7),
    PhysReg(8),
    PhysReg(13),
    PhysReg(14),
];

/// GP physical registers safe as register bases for `const_offset_fold_reg_base_ok`:
/// all allocator-managed GP homes (`x4..x8`, `x13..x14`, `x19..x28`), strictly
/// disjoint from accumulator/staging (`x0..x3`), address/memcpy/F128/IP scratch
/// (`x9..x12`, `x15..x18`), frame/link (`x29..x30`), and FP/NEON (`32..=55`).
pub(super) const fn arm_const_fold_base_reg(reg: PhysReg) -> bool {
    matches!(reg.0, 4..=8 | 13..=14 | 19..=28)
}

pub(super) fn callee_saved_name(reg: PhysReg) -> &'static str {
    match reg.0 {
        // Caller-saved registers
        0 => "x0",
        1 => "x1",
        2 => "x2",
        3 => "x3",
        4 => "x4",
        5 => "x5",
        6 => "x6",
        7 => "x7",
        8 => "x8",
        9 => "x9",
        10 => "x10",
        11 => "x11",
        12 => "x12",
        13 => "x13",
        14 => "x14",
        15 => "x15",
        // The remaining real AArch64 general-purpose registers. They are
        // outside the allocator's pools (IP0/IP1, platform, FP, LR), but an
        // explicit register variable or a scratch path can still name one;
        // naming it is always valid, whereas the old `unreachable!` aborted
        // the compile. Keep the GP id space total over x0..x30.
        16 => "x16",
        17 => "x17",
        18 => "x18",
        // Callee-saved registers
        19 => "x19",
        20 => "x20",
        21 => "x21",
        22 => "x22",
        23 => "x23",
        24 => "x24",
        25 => "x25",
        26 => "x26",
        27 => "x27",
        28 => "x28",
        29 => "x29",
        30 => "x30",
        // 31 is xzr/sp (not a writable GP home) and 32..55 are FP/SIMD ids
        // handled by `is_arm_fp_phys` + `arm_fp_name`. Reaching here is an
        // internal invariant violation: fail loudly with the offending id.
        _ => unreachable!("invalid ARM register index {}", reg.0),
    }
}

pub(super) fn callee_saved_name_32(reg: PhysReg) -> &'static str {
    match reg.0 {
        // Caller-saved registers
        0 => "w0",
        1 => "w1",
        2 => "w2",
        3 => "w3",
        4 => "w4",
        5 => "w5",
        6 => "w6",
        7 => "w7",
        8 => "w8",
        9 => "w9",
        10 => "w10",
        11 => "w11",
        12 => "w12",
        13 => "w13",
        14 => "w14",
        15 => "w15",
        16 => "w16",
        17 => "w17",
        18 => "w18",
        // Callee-saved registers
        19 => "w19",
        20 => "w20",
        21 => "w21",
        22 => "w22",
        23 => "w23",
        24 => "w24",
        25 => "w25",
        26 => "w26",
        27 => "w27",
        28 => "w28",
        29 => "w29",
        30 => "w30",
        _ => unreachable!("invalid ARM register index {}", reg.0),
    }
}

pub(super) fn is_arm_fp_phys(reg: PhysReg) -> bool {
    // 40..=55 map to v16..v31 (d16..d31); 32..=38 map to d8..d14 — the
    // callee-saved FP registers (d15/v15 is scratch in the FMA intrinsic path,
    // so it is not allocated).
    (32..=38).contains(&reg.0) || (40..=55).contains(&reg.0)
}

pub(super) fn arm_fp_name(reg: PhysReg, ty: IrType) -> String {
    let number = reg.0 - 24; // allocator IDs 40..55 map to v16..v31
    if ty == IrType::F32 {
        format!("s{}", number)
    } else {
        format!("d{}", number)
    }
}

/// 128-bit NEON view of an allocated FP/SIMD register (allocator IDs 40..55
/// map to v16..v31).  Used for vector values holding full 128-bit lanes.
pub(super) fn arm_vector_name(reg: PhysReg) -> String {
    format!("v{}", reg.0 - 24)
}

/// Check if a register name is an AArch64 floating-point/SIMD register
/// (s0-s31, d0-d31, v0-v31, q0-q31).
/// This avoids false positives for "sp" (stack pointer) which starts with 's'.
pub(super) fn is_arm_fp_reg(reg: &str) -> bool {
    if let Some(suffix) = reg
        .strip_prefix('d')
        .or_else(|| reg.strip_prefix('s'))
        .or_else(|| reg.strip_prefix('v'))
        .or_else(|| reg.strip_prefix('q'))
    {
        !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    }
}

/// Map IrBinOp to AArch64 mnemonic for simple ALU ops.
pub(super) fn arm_alu_mnemonic(op: IrBinOp) -> &'static str {
    match op {
        IrBinOp::Add => "add",
        IrBinOp::Sub => "sub",
        IrBinOp::And => "and",
        IrBinOp::Or => "orr",
        IrBinOp::Xor => "eor",
        IrBinOp::Mul => "mul",
        IrBinOp::Shl => "lsl",
        IrBinOp::AShr => "asr",
        IrBinOp::LShr => "lsr",
        _ => unreachable!("unsupported ALU op for arm_alu_mnemonic: {:?}", op),
    }
}

/// Map an IrCmpOp to its AArch64 integer condition code suffix.
pub(super) fn arm_int_cond_code(op: IrCmpOp) -> &'static str {
    match op {
        IrCmpOp::Eq => "eq",
        IrCmpOp::Ne => "ne",
        IrCmpOp::Slt => "lt",
        IrCmpOp::Sle => "le",
        IrCmpOp::Sgt => "gt",
        IrCmpOp::Sge => "ge",
        IrCmpOp::Ult => "lo",
        IrCmpOp::Ule => "ls",
        IrCmpOp::Ugt => "hi",
        IrCmpOp::Uge => "hs",
    }
}

/// Return the inverted AArch64 condition code suffix.
pub(super) fn arm_invert_cond_code(cc: &str) -> &'static str {
    match cc {
        "eq" => "ne",
        "ne" => "eq",
        "lt" => "ge",
        "ge" => "lt",
        "gt" => "le",
        "le" => "gt",
        "lo" => "hs",
        "hs" => "lo",
        "hi" => "ls",
        "ls" => "hi",
        "mi" => "pl",
        "pl" => "mi",
        "vs" => "vc",
        "vc" => "vs",
        _ => unreachable!("unknown ARM condition code: {}", cc),
    }
}

/// AArch64 code generator. Implements the ArchCodegen trait for the shared framework.
/// Uses AAPCS64 calling convention with stack-based allocation.
pub struct ArmCodegen {
    pub(crate) state: CodegenState,
    /// Actual IR value widths for typed register-offset addressing. Rebuilt
    /// per function; an X-register home alone does not prove 64 valid bits.
    pub(super) value_types: FxHashMap<u32, IrType>,
    /// FP contraction contract; gates fmadd fusion (see supports_fused_float_mul_add).
    pub(super) fp_contract: crate::common::fp_contract::FpContract,
    /// `CCC_NO_PREFETCH` (see `CodegenOptions::no_prefetch`).
    pub(super) no_prefetch: bool,
    /// Frame size for the current function (needed for epilogue in terminators).
    pub(super) current_frame_size: i64,
    pub(super) current_return_type: IrType,
    /// Current function returns a _Float128 carried in IrType::U128 (the
    /// lowering's integer carrier). AAPCS64 puts it in Q0 exactly like
    /// long double; without this flag the return falls to the x0:x1
    /// integer-pair path.
    pub(super) func_ret_is_f128_sse: bool,
    /// The call just emitted returns a _Float128 carrier (ret_is_f128_sse
    /// from the CallInfo). The result arrives in Q0; the result store must
    /// take the 16-byte path instead of the x0:x1 pair.
    pub(super) call_ret_is_f128_sse: bool,
    /// The GP argument registers (bit N = xN, N <= 8) the call being emitted
    /// passes values in, armed by `emit_call_reg_args_impl` from the
    /// authoritative `CallArgClass` list, widened by the x8 setup of a
    /// memory-returned result, and published on the call line as the
    /// peephole's `CALL_READS_TAG` annotation.  `None`: not armed (an
    /// unmodeled class), so the call is published unannotated and the
    /// peephole assumes it reads all of x0-x8.
    pub(super) call_gp_reads: Option<u16>,
    /// The significant width (8, 16 or 32 bits; 0 = all 64) of the integer
    /// argument in each of x0-x7 for the call being emitted, armed beside
    /// `call_gp_reads` and published with it (`peephole::late`): AAPCS64
    /// callees ignore the bits above a narrow argument, so an extension
    /// that only the call reads is dead.
    pub(super) call_gp_narrow: [u8; 8],
    /// For variadic functions: offset from SP where the GP register save area starts (x0-x7).
    pub(super) va_gp_save_offset: i64,
    /// For variadic functions: offset from SP where the FP register save area starts (q0-q7).
    pub(super) va_fp_save_offset: i64,
    /// Number of named (non-variadic) GP params for current variadic function.
    pub(super) va_named_gp_count: usize,
    /// Number of named (non-variadic) FP params for current variadic function.
    pub(super) va_named_fp_count: usize,
    /// Total bytes of named (non-variadic) params passed on the stack.
    /// This includes all stack-passed scalars, F128, I128, and structs with alignment.
    pub(super) va_named_stack_bytes: usize,
    /// The current function returns an aggregate in SIMD registers (an
    /// AAPCS64 HFA/HVA/short vector, `call_abi::hidden_fp_agg_return`):
    /// the sp-relative offset of the private buffer its hidden return
    /// pointer is homed as, and the result's class.
    pub(super) fp_ret_buffer: Option<(i64, crate::common::types::FpAggClass)>,
    /// Dest value-ids of Clz/Ctz/Popcount results on ≤32-bit integer types:
    /// provably in [0, 32] (bit 31 clear), and the emitters write them with
    /// W-register instructions (which zero the upper 32 bits of the X
    /// register). Their I32→I64 widening casts therefore need no `sxtw` —
    /// the value in the X register is already the correct zero-extended
    /// (and, being non-negative, sign-extension-identical) 64-bit result.
    /// Per-definition, never propagated through derived arithmetic (the
    /// x86-64 backend's bitop_nonneg_values transfer).
    pub(super) bitop_nonneg_values: FxHashSet<u32>,
    /// Unsigned 8/16/32-bit results of atomic loads, RMWs and compare-
    /// exchanges: `atomics.rs` produces them with a W-register load-acquire
    /// or load-exclusive, which zeroes bits 63..width, and canonicalizes
    /// nothing for unsigned types.  Their zero-extending casts are the
    /// identity (`u64 f(u32 *p) { return __sync_val_compare_and_swap(...); }`
    /// paid a `mov w0, w0`).
    pub(super) atomic_zext_values: FxHashSet<u32>,
    /// Same-block div/rem pair fusion (compute_i686_divrem_pairs with the
    /// AArch64 target): dest value-ids of TAIL instructions — they emit
    /// nothing because the HEAD's sdiv+msub dual-store wrote their result.
    pub(super) divrem_tail_dests: FxHashSet<u32>,
    /// Head dest value-id -> partner (tail) dest value-id.
    pub(super) divrem_head_partners: FxHashMap<u32, u32>,
    /// Scratch register index for inline asm GP register allocation
    pub(super) asm_scratch_idx: usize,
    /// Scratch register index for inline asm FP register allocation
    pub(super) asm_fp_scratch_idx: usize,
    /// Register allocator: value ID -> physical callee-saved register.
    pub(super) reg_assignments: FxHashMap<u32, PhysReg>,
    /// F64 loop-memory phi values explicitly selected for FP allocation.
    pub(super) loop_promoted_f64_values: Vec<Value>,
    /// Which callee-saved registers are actually used (for save/restore).
    pub(super) used_callee_saved: Vec<PhysReg>,
    /// SP offset where callee-saved registers are stored.
    pub(super) callee_save_offset: i64,
    /// Which callee-saved FP registers (d8-d14, allocator IDs 32-38) are
    /// actually used by the FP allocator (for save/restore).
    pub(super) used_fp_callee_saved: Vec<PhysReg>,
    /// SP offset where callee-saved FP registers are stored.
    pub(super) fp_callee_save_offset: i64,
    /// For large stack frames: reserved for future x19 frame base optimization.
    /// Currently always None (optimization disabled due to correctness issue).
    pub(super) frame_base_offset: Option<i64>,
    /// Whether -mgeneral-regs-only is set. Compiler-generated instructions must
    /// not use any FP/SIMD registers. Variadic prologues skip q0-q7 and va_start
    /// sets __vr_offs=0 (no FP register save area available).
    pub(super) general_regs_only: bool,
    /// Exact AAPCS64 fixed-register conditional-increment leaf: no stack frame,
    /// no callee saves, parameters stay in x0..x7, result stays in x0.
    pub(super) conditional_increment_leaf: bool,
    /// Byte width of the fixed leaf plan's condition (see
    /// `conditional_increment_leaf_plan`): a parameter condition stays in
    /// its ABI register, so its test must read exactly that many bytes.
    pub(super) conditional_increment_leaf_condition_bytes: usize,
    /// Call-free leaf with nothing to keep in memory: no frame record, no
    /// callee saves, x30 holds the return address up to the `ret` and the
    /// CFA stays `sp + 0` (see `frameless_leaf_ok`).
    pub(super) frameless_leaf: bool,
    /// Index of the parameter that arrives in x0 and is captured only by
    /// its own ParamRef, while that ParamRef has not been emitted yet (see
    /// `emit_param_ref_impl`).
    pub(super) x0_param_pending: Option<usize>,
}

impl ArmCodegen {
    pub fn new() -> Self {
        Self::new_with_ra_config(Arc::new(RaConfig::from_process_env()))
    }

    pub(crate) fn new_with_ra_config(ra_config: Arc<RaConfig>) -> Self {
        Self {
            state: CodegenState::new_with_ra_config(ra_config),
            value_types: FxHashMap::default(),
            fp_contract: crate::common::fp_contract::FpContract::default(),
            no_prefetch: false,
            current_frame_size: 0,
            current_return_type: IrType::I64,
            func_ret_is_f128_sse: false,
            call_ret_is_f128_sse: false,
            call_gp_reads: None,
            call_gp_narrow: [0; 8],
            va_gp_save_offset: 0,
            va_fp_save_offset: 0,
            va_named_gp_count: 0,
            va_named_fp_count: 0,
            va_named_stack_bytes: 0,
            fp_ret_buffer: None,
            bitop_nonneg_values: FxHashSet::default(),
            atomic_zext_values: FxHashSet::default(),
            divrem_tail_dests: FxHashSet::default(),
            divrem_head_partners: FxHashMap::default(),
            asm_scratch_idx: 0,
            asm_fp_scratch_idx: 0,
            reg_assignments: FxHashMap::default(),
            loop_promoted_f64_values: Vec::new(),
            used_callee_saved: Vec::new(),
            callee_save_offset: 0,
            used_fp_callee_saved: Vec::new(),
            fp_callee_save_offset: 0,
            frame_base_offset: None,
            general_regs_only: false,
            conditional_increment_leaf: false,
            conditional_increment_leaf_condition_bytes: 8,
            frameless_leaf: false,
            x0_param_pending: None,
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

    /// Set general-regs-only mode (-mgeneral-regs-only).
    /// When true, FP/SIMD registers are not used in variadic prologues.
    pub fn set_general_regs_only(&mut self, enabled: bool) {
        self.general_regs_only = enabled;
    }

    /// Apply all relevant options from a `CodegenOptions` struct.
    pub fn apply_options(&mut self, opts: &crate::backend::CodegenOptions) {
        self.state.disable_regalloc = opts.disable_regalloc;
        self.state.apply_tls_options(opts);
        self.set_pic(opts.pic || opts.pie);
        self.state.pie_mode = opts.pie;
        self.set_no_jump_tables(opts.no_jump_tables);
        self.set_general_regs_only(opts.general_regs_only);
        self.state.emit_cfi = opts.emit_cfi;
        self.fp_contract = opts.fp_contract;
        self.no_prefetch = opts.no_prefetch;
    }

    /// Get the physical register assigned to an operand (if it's a Value with a register).
    pub(super) fn operand_reg(&self, op: &Operand) -> Option<PhysReg> {
        match op {
            Operand::Value(v) => self.reg_assignments.get(&v.0).copied(),
            _ => None,
        }
    }

    /// Whether a nonzero test of `cond` must read only the W view: its value
    /// is 32 bits wide or narrower. AAPCS64 leaves the bits of x[n] above an
    /// argument's or a result's width unspecified (C.16 and the result
    /// rules) -- `int f(int a, int b, long k) { return g(a, b, k); }` is a
    /// bare `b g` from GCC and Clang, so g's third argument carries k's upper
    /// half, and an `int` result may return one -- so the X view of such a
    /// value is not its value. Narrower values are canonical in their W view
    /// (the parameter, cast and load producers extend them), so `cbnz wN` /
    /// `cmp wN, #0` is exact and costs what the X form did. A constant is
    /// materialized exactly, and a value of unknown type keeps the X test.
    pub(super) fn cond_is_w_view(&self, cond: &Operand) -> bool {
        match cond {
            Operand::Value(v) => self
                .value_types
                .get(&v.0)
                .is_some_and(|ty| ty.is_integer() && ty.size() <= 4),
            Operand::Const(_) => false,
        }
    }

    /// Get the physical register assigned to a destination value.
    pub(super) fn dest_reg(&self, dest: &Value) -> Option<PhysReg> {
        self.reg_assignments.get(&dest.0).copied()
    }

    /// Load an operand into a specific callee-saved register.
    pub(super) fn operand_to_callee_reg(&mut self, op: &Operand, reg: PhysReg) {
        let reg_name = callee_saved_name(reg);
        match op {
            Operand::Const(_) => {
                self.operand_to_x0(op);
                self.state
                    .emit_fmt(format_args!("    mov {}, x0", reg_name));
            }
            Operand::Value(v) => {
                match self.reg_assignments.get(&v.0).copied() {
                    // An FP-homed source (d8-d14 / d16-d31, possible since
                    // call-spanning F64 values allocate to the FP pool) has
                    // no GP alias — callee_saved_name panics on it. Stage
                    // through x0 (operand_to_x0 fmovs FP homes correctly).
                    Some(src_reg) if !is_arm_fp_phys(src_reg) => {
                        if src_reg.0 != reg.0 {
                            let src_name = callee_saved_name(src_reg);
                            self.state
                                .emit_fmt(format_args!("    mov {}, {}", reg_name, src_name));
                        }
                    }
                    _ => {
                        self.operand_to_x0(op);
                        self.state
                            .emit_fmt(format_args!("    mov {}, x0", reg_name));
                    }
                }
            }
        }
    }

    /// Try to extract an immediate value suitable for ARM imm12 encoding.
    pub(super) fn const_as_imm12(op: &Operand) -> Option<i64> {
        match op {
            Operand::Const(c) => {
                let val = match c {
                    IrConst::I8(v) => *v as i64,
                    IrConst::I16(v) => *v as i64,
                    IrConst::I32(v) => *v as i64,
                    IrConst::I64(v) => *v,
                    IrConst::Zero => 0,
                    _ => return None,
                };
                // ARM add/sub imm12: 0..4095
                if (0..=4095).contains(&val) {
                    Some(val)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Extract an integer constant and check whether it is encodable as an
    /// AArch64 logical immediate for the requested register width.
    pub(super) fn const_as_logical_imm(op: &Operand, width: u32) -> Option<u64> {
        let raw = match op {
            Operand::Const(IrConst::I8(v)) => *v as u8 as u64,
            Operand::Const(IrConst::I16(v)) => *v as u16 as u64,
            Operand::Const(IrConst::I32(v)) => *v as u32 as u64,
            Operand::Const(IrConst::I64(v)) => *v as u64,
            Operand::Const(IrConst::Zero) => 0,
            _ => return None,
        };
        let value = if width == 32 {
            raw & u32::MAX as u64
        } else {
            raw
        };
        if value == 0
            || value
                == if width == 32 {
                    u32::MAX as u64
                } else {
                    u64::MAX
                }
        {
            return None;
        }

        // Logical immediates are a rotated run of ones in a power-of-two-sized
        // element, replicated to fill the register.
        for element_width in [2u32, 4, 8, 16, 32, 64] {
            if element_width > width {
                break;
            }
            let element_mask = if element_width == 64 {
                u64::MAX
            } else {
                (1u64 << element_width) - 1
            };
            let element = value & element_mask;
            let mut replicated = 0u64;
            let mut bit = 0;
            while bit < width {
                replicated |= element << bit;
                bit += element_width;
            }
            let register_mask = if width == 32 {
                u32::MAX as u64
            } else {
                u64::MAX
            };
            if replicated != value || element == 0 || element == element_mask {
                continue;
            }
            for ones in 1..element_width {
                let run = (1u64 << ones) - 1;
                for rotation in 0..element_width {
                    let rotated = if rotation == 0 {
                        run
                    } else {
                        ((run >> rotation) | (run << (element_width - rotation))) & element_mask
                    };
                    if rotated == element {
                        return Some(value & register_mask);
                    }
                }
            }
        }
        None
    }

    /// If `op` is a constant that is a power of two, return its log2 (shift amount).
    pub(super) fn const_as_power_of_2(op: &Operand) -> Option<u32> {
        match op {
            Operand::Const(c) => {
                let val: u64 = match c {
                    IrConst::I8(v) => *v as u8 as u64,
                    IrConst::I16(v) => *v as u16 as u64,
                    IrConst::I32(v) => *v as u32 as u64,
                    IrConst::I64(v) => *v as u64,
                    IrConst::Zero => return None,
                    _ => return None,
                };
                if val > 0 && val.is_power_of_two() {
                    Some(val.trailing_zeros())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Pre-scan all inline asm instructions in a function to predict which
    /// callee-saved registers will be needed as scratch registers.
    ///
    /// The inline asm scratch allocator (`assign_scratch_reg`) walks through
    /// `ARM_GP_SCRATCH` = [x9..x15, x19, x20, x21], skipping registers that
    /// appear in the clobber/excluded list. When enough caller-saved scratch regs
    /// (x9-x15) are clobbered, the allocator falls through to callee-saved
    /// registers (x19, x20, x21). These must be saved/restored in the prologue,
    /// but the prologue is emitted before inline asm codegen runs. This function
    /// simulates the allocation to discover the callee-saved registers early.
    pub(super) fn prescan_inline_asm_callee_saved(
        func: &IrFunction,
        used_callee_saved: &mut Vec<PhysReg>,
    ) {
        fn maybe_push_callee_saved(reg_name: &str, used: &mut Vec<PhysReg>) {
            let clean = crate::backend::inline_asm::normalize_inline_asm_reg_name(reg_name);
            let num_opt = clean
                .strip_prefix('x')
                .or_else(|| clean.strip_prefix('w'))
                .or_else(|| clean.strip_prefix('r'))
                .and_then(|s| s.parse::<u8>().ok());
            if let Some(n) = num_opt {
                if (19..=28).contains(&n) {
                    let phys = PhysReg(n);
                    if !used.contains(&phys) {
                        used.push(phys);
                    }
                }
            }
        }

        for block in &func.blocks {
            for instr in &block.instructions {
                if let Instruction::InlineAsm {
                    outputs,
                    inputs,
                    clobbers,
                    ..
                } = instr
                {
                    // Build excluded set: clobber registers + specific constraint regs
                    let mut excluded: Vec<String> = Vec::new();
                    for clobber in clobbers {
                        let clean =
                            crate::backend::inline_asm::normalize_inline_asm_reg_name(clobber);
                        if clean == "cc" || clean == "memory" {
                            continue;
                        }
                        maybe_push_callee_saved(clean, used_callee_saved);
                        excluded.push(clean.to_string());
                        if let Some(suffix) = clean.strip_prefix('w') {
                            if suffix.chars().all(|c| c.is_ascii_digit()) {
                                excluded.push(format!("x{}", suffix));
                            }
                        } else if let Some(suffix) = clean.strip_prefix('x') {
                            if suffix.chars().all(|c| c.is_ascii_digit()) {
                                excluded.push(format!("w{}", suffix));
                            }
                        } else if let Some(suffix) = clean.strip_prefix('r') {
                            if suffix.chars().all(|c| c.is_ascii_digit()) {
                                if let Ok(n) = suffix.parse::<u32>() {
                                    if n <= 30 {
                                        excluded.push(format!("x{}", n));
                                        excluded.push(format!("w{}", n));
                                    }
                                }
                            }
                        }
                    }

                    // Count GP scratch registers needed:
                    // 1. GpReg operands (outputs + inputs that are "r" type, not tied, not specific)
                    // 2. Memory operands that need indirection (non-alloca pointers get a scratch reg)
                    let mut gp_scratch_needed = 0usize;

                    for (constraint, _, _) in outputs {
                        let c = constraint.trim_start_matches(['=', '+', '&', '%']);
                        if c.starts_with('{') && c.ends_with('}') {
                            let reg_name = &c[1..c.len() - 1];
                            let normalized =
                                super::asm_emitter::normalize_aarch64_register(reg_name);
                            maybe_push_callee_saved(&normalized, used_callee_saved);
                            excluded.push(normalized);
                        } else if c == "m" || c == "Q" || c.contains('Q') || c.contains('m') {
                            gp_scratch_needed += 1;
                        } else if c == "w" || c.starts_with("@cc") {
                            // FP register or condition flag, doesn't consume GP scratch
                        } else if !c.is_empty() && c.chars().all(|ch| ch.is_ascii_digit()) {
                            // Tied operand, doesn't need its own scratch
                        } else {
                            gp_scratch_needed += 1;
                        }
                    }

                    // Count "+" read-write outputs that generate synthetic inputs.
                    let num_plus = outputs.iter().filter(|(c, _, _)| c.contains('+')).count();
                    for (constraint, _, _) in outputs.iter() {
                        if constraint.contains('+') {
                            let c = constraint.trim_start_matches(['=', '+', '&', '%']);
                            if c != "m"
                                && c != "Q"
                                && !c.contains('Q')
                                && !c.contains('m')
                                && c != "w"
                                && !c.starts_with("@cc")
                                && !(c.starts_with('{') && c.ends_with('}'))
                                && (!c.chars().all(|ch| ch.is_ascii_digit()) || c.is_empty())
                            {
                                gp_scratch_needed += 1;
                            }
                        }
                    }

                    for (i, (constraint, val, _)) in inputs.iter().enumerate() {
                        if i < num_plus {
                            continue;
                        }
                        let c = constraint.trim_start_matches(['=', '+', '&', '%']);
                        if c.starts_with('{') && c.ends_with('}') {
                            let reg_name = &c[1..c.len() - 1];
                            let normalized =
                                super::asm_emitter::normalize_aarch64_register(reg_name);
                            maybe_push_callee_saved(&normalized, used_callee_saved);
                            excluded.push(normalized);
                        } else if c == "m" || c == "Q" || c.contains('Q') || c.contains('m') {
                            gp_scratch_needed += 1;
                        } else if c == "w" || c.starts_with("@cc") {
                            // FP register or condition flag
                        } else if !c.is_empty() && c.chars().all(|ch| ch.is_ascii_digit()) {
                            // Tied operand
                        } else {
                            let is_const = matches!(val, Operand::Const(_));
                            let has_imm_alt = c.contains('i') || c.contains('I') || c.contains('n');
                            if !(is_const && has_imm_alt) {
                                gp_scratch_needed += 1;
                            }
                        }
                    }

                    // Simulate walking through ARM_GP_SCRATCH, skipping excluded regs.
                    // If scratch demand reaches callee-saved x19..x28, mark all x19..x28
                    // so RA withholds them and prologue/epilogue saves/restores them.
                    let mut scratch_idx = 0;
                    let mut assigned = 0;
                    let mut overflowed_into_callee_saved = false;
                    while assigned < gp_scratch_needed && scratch_idx < ARM_GP_SCRATCH.len() {
                        let reg = ARM_GP_SCRATCH[scratch_idx];
                        scratch_idx += 1;
                        if excluded.iter().any(|e| {
                            e == reg
                                || reg
                                    .strip_prefix('x')
                                    .is_some_and(|n| e.strip_prefix('w') == Some(n))
                        }) {
                            continue;
                        }
                        assigned += 1;
                        if let Some(n) = reg.strip_prefix('x').and_then(|s| s.parse::<u8>().ok()) {
                            if (19..=28).contains(&n) {
                                overflowed_into_callee_saved = true;
                            }
                        }
                    }
                    if overflowed_into_callee_saved || assigned < gp_scratch_needed {
                        for n in 19u8..=28 {
                            let phys = PhysReg(n);
                            if !used_callee_saved.contains(&phys) {
                                used_callee_saved.push(phys);
                            }
                        }
                    }
                }
            }
        }
        // Sort for deterministic prologue/epilogue emission
        used_callee_saved.sort_by_key(|r| r.0);
    }

    /// Restore callee-saved registers before epilogue.
    pub(super) fn emit_restore_callee_saved(&mut self) {
        let used_regs = self.used_callee_saved.clone();
        let base = self.callee_save_offset;
        let n = used_regs.len();
        let mut i = 0;
        while i + 1 < n {
            let r1 = callee_saved_name(used_regs[i]);
            let r2 = callee_saved_name(used_regs[i + 1]);
            let offset = base + (i as i64) * 8;
            self.emit_ldp_from_sp(r1, r2, offset);
            i += 2;
        }
        if i < n {
            let r = callee_saved_name(used_regs[i]);
            let offset = base + (i as i64) * 8;
            self.emit_load_from_sp(r, offset, "ldr");
        }

        // Restore callee-saved FP registers (d8-d14).
        let used_fp = self.used_fp_callee_saved.clone();
        let fp_base = self.fp_callee_save_offset;
        let m = used_fp.len();
        let mut j = 0;
        while j + 1 < m {
            let r1 = format!("d{}", used_fp[j].0 - 24);
            let r2 = format!("d{}", used_fp[j + 1].0 - 24);
            let offset = fp_base + (j as i64) * 8;
            self.emit_ldp_from_sp(&r1, &r2, offset);
            j += 2;
        }
        if j < m {
            let r = format!("d{}", used_fp[j].0 - 24);
            let offset = fp_base + (j as i64) * 8;
            self.emit_load_from_sp(&r, offset, "ldr");
        }
    }

    /// Normalize an integer constant to the exact bit pattern compared by the
    /// AArch64 instruction. Narrow compares execute in W registers, so signed
    /// values are sign-extended and unsigned values are zero-extended to 32
    /// bits. This distinction is essential for `(unsigned short)-2`: its
    /// compare value is 0x0000fffe, not the 32-bit -2 pattern 0xfffffffe.
    /// The right operand of an integer compare in x0.  An integer constant
    /// takes the comparison type's normalization, not its storage variant's
    /// signed reading.  A floating-point constant stands for its bit
    /// pattern -- a folded type pun such as `union { double d; u64 u; }`
    /// compares the bits as `U64` -- which the operand loader materializes
    /// exactly; it was an internal error ("integer comparison constant must
    /// normalize").
    fn load_cmp_rhs_to_x0(&mut self, rhs: &Operand, ty: IrType) {
        match rhs {
            Operand::Const(c) => match Self::normalized_cmp_const(c, ty) {
                Some(value) => self.emit_load_imm64("x0", value as i64),
                None => self.operand_to_x0(rhs),
            },
            Operand::Value(_) => self.operand_to_x0(rhs),
        }
    }

    fn normalized_cmp_const(c: &IrConst, ty: IrType) -> Option<u64> {
        if !ty.is_integer() && ty != IrType::Ptr {
            return None;
        }
        let bits = (ty.size() * 8) as u32;
        if bits == 0 || bits > 64 {
            return None;
        }
        let mask = if bits == 64 {
            u128::from(u64::MAX)
        } else {
            (1u128 << bits) - 1
        };
        let truncated = (c.to_i128()? as u128) & mask;
        if ty.is_signed() {
            let sign_bit = 1u128 << (bits - 1);
            let signed = if truncated & sign_bit != 0 {
                (truncated | !mask) as i128
            } else {
                truncated as i128
            };
            if bits <= 32 {
                Some((signed as i32 as u32) as u64)
            } else {
                Some(signed as i64 as u64)
            }
        } else {
            Some(truncated as u64)
        }
    }

    /// Check for the unshifted immediate form of CMP (0..=4095).
    /// CMP immediate in one of the two AArch64 encodable forms:
    /// `#imm12` (0..=4095) or `#imm12, LSL #12` (nonzero multiples of
    /// 4096 up to 0xFFF000). Returns (imm12, shift). The shifted form
    /// kills a movz/movk materialisation + register compare for the
    /// page-aligned constant family (4096, 65536, 0x1000*k).
    fn const_as_cmp_imm12(c: &IrConst, ty: IrType) -> Option<(u64, u32)> {
        let value = Self::normalized_cmp_const(c, ty)?;
        if value <= 4095 {
            return Some((value, 0));
        }
        if value <= 0xFFF000 && value & 0xFFF == 0 {
            return Some((value >> 12, 12));
        }
        None
    }

    /// Check whether CMN with an imm12 is bit-exact at the actual machine
    /// compare width. Testing the full-width two's-complement relation avoids
    /// treating a narrow unsigned 0xfffe as 32-bit -2.
    fn const_as_cmn_imm12(c: &IrConst, ty: IrType) -> Option<(u64, u32)> {
        let value = Self::normalized_cmp_const(c, ty)?;
        let negated = if ty.size() <= 4 {
            (value as u32).wrapping_neg() as u64
        } else {
            value.wrapping_neg()
        };
        if (1..=4095).contains(&negated) {
            return Some((negated, 0));
        }
        if negated != 0 && negated <= 0xFFF000 && negated & 0xFFF == 0 {
            return Some((negated >> 12, 12));
        }
        None
    }

    /// Get the register name for a Value if it has a register assignment.
    /// Returns (64-bit name, 32-bit name) pair.
    /// [`Self::value_reg_name`] for the sibling codegen modules.
    pub(super) fn value_reg_name_pub(&self, v: &Value) -> Option<(&'static str, &'static str)> {
        self.value_reg_name(v)
    }

    fn value_reg_name(&self, v: &Value) -> Option<(&'static str, &'static str)> {
        self.reg_assignments
            .get(&v.0)
            // Integer bit-pattern comparisons can consume an FP-homed value
            // after a bitcast. It has no x/w register alias: use the existing
            // operand materialization fallback (FMOV), never index the GP table.
            .filter(|&&reg| !is_arm_fp_phys(reg))
            .map(|&reg| (callee_saved_name(reg), callee_saved_name_32(reg)))
    }

    /// Emit the integer comparison preamble.
    /// Optimized paths:
    ///   1. reg vs #imm12 → `cmp wN/xN, #imm` (1 instruction)
    ///   2. reg vs #neg_imm12 → `cmn wN/xN, #imm` (1 instruction)
    ///   3. reg vs reg → `cmp wN/xN, wM/xM` (1 instruction)
    ///   4. fallback → load lhs→x1, rhs→x0, `cmp w1/x1, w0/x0`
    ///      Used by both emit_cmp and emit_fused_cmp_branch.
    pub(super) fn emit_int_cmp_insn(&mut self, lhs: &Operand, rhs: &Operand, ty: IrType) {
        // AArch64 has no byte/halfword compare. For an IR compare whose type is
        // I8/U8/I16/U16, compare the low subword after the correct
        // sign/zero-extension. Using the 32-bit register name directly is
        // wrong when the producer is a packed/wide value: gcc torture
        // 20171008-1 compared a struct's c1 byte but the register also held
        // uninitialized c2..c4 bits, so `cmp wN,#0` spuriously aborted.
        if matches!(ty, IrType::I8 | IrType::U8 | IrType::I16 | IrType::U16) {
            let ext = match ty {
                IrType::I8 => "sxtb",
                IrType::U8 => "uxtb",
                IrType::I16 => "sxth",
                IrType::U16 => "uxth",
                _ => unreachable!(),
            };
            if let Operand::Value(lv) = lhs {
                if let Some((_x, w)) = self.value_reg_name(lv) {
                    self.state.emit_fmt(format_args!("    {} w1, {}", ext, w));
                } else {
                    self.operand_to_x0(lhs);
                    self.state.emit_fmt(format_args!("    {} w1, w0", ext));
                }
            } else {
                self.operand_to_x0(lhs);
                self.state.emit_fmt(format_args!("    {} w1, w0", ext));
            }
            // A narrow compare against a constant needs no register for the
            // constant: the extended value in w1 and an imm12 (or its negation,
            // through `cmn`) are the whole compare.  Materializing the constant
            // through x0 and extending it again cost two instructions of the
            // six this shape used to spend.  Only the (value, const) order is
            // folded here; an ordering predicate with the constant on the left
            // needs a swapped condition code, which the caller owns.
            if let Operand::Const(c) = rhs {
                if let Some((imm, sh)) = Self::const_as_cmp_imm12(c, ty) {
                    let suffix = if sh == 12 { ", lsl #12" } else { "" };
                    self.state
                        .emit_fmt(format_args!("    cmp w1, #{}{}", imm, suffix));
                    return;
                }
                if let Some((imm, sh)) = Self::const_as_cmn_imm12(c, ty) {
                    let suffix = if sh == 12 { ", lsl #12" } else { "" };
                    self.state
                        .emit_fmt(format_args!("    cmn w1, #{}{}", imm, suffix));
                    return;
                }
            }
            if let Operand::Value(rv) = rhs {
                if let Some((_x, w)) = self.value_reg_name(rv) {
                    self.state.emit_fmt(format_args!("    {} w0, {}", ext, w));
                } else {
                    self.operand_to_x0(rhs);
                    self.state.emit_fmt(format_args!("    {} w0, w0", ext));
                }
            } else {
                self.operand_to_x0(rhs);
                self.state.emit_fmt(format_args!("    {} w0, w0", ext));
            }
            self.state.emit("    cmp w1, w0");
            return;
        }

        let use_32bit = ty == IrType::I32 || ty == IrType::U32;

        // Try optimized path: lhs in register, rhs is immediate
        if let Operand::Value(lv) = lhs {
            if let Some((lhs_x, lhs_w)) = self.value_reg_name(lv) {
                let lhs_reg = if use_32bit { lhs_w } else { lhs_x };

                // cmp reg, #imm12
                if let Operand::Const(c) = rhs {
                    if let Some((imm, sh)) = Self::const_as_cmp_imm12(c, ty) {
                        let suffix = if sh == 12 { ", lsl #12" } else { "" };
                        self.state
                            .emit_fmt(format_args!("    cmp {}, #{}{}", lhs_reg, imm, suffix));
                        return;
                    }
                    // cmn reg, #imm12 (for negative constants)
                    if let Some((imm, sh)) = Self::const_as_cmn_imm12(c, ty) {
                        let suffix = if sh == 12 { ", lsl #12" } else { "" };
                        self.state
                            .emit_fmt(format_args!("    cmn {}, #{}{}", lhs_reg, imm, suffix));
                        return;
                    }
                }

                // cmp reg, reg
                if let Operand::Value(rv) = rhs {
                    if let Some((rhs_x, rhs_w)) = self.value_reg_name(rv) {
                        let rhs_reg = if use_32bit { rhs_w } else { rhs_x };
                        self.state
                            .emit_fmt(format_args!("    cmp {}, {}", lhs_reg, rhs_reg));
                        return;
                    }
                }

                // lhs in register, rhs needs loading into x0. Constants must
                // use comparison-type normalization rather than their storage
                // variant's signed interpretation.
                self.load_cmp_rhs_to_x0(rhs, ty);
                if use_32bit {
                    self.state.emit_fmt(format_args!("    cmp {}, w0", lhs_reg));
                } else {
                    self.state.emit_fmt(format_args!("    cmp {}, x0", lhs_reg));
                }
                return;
            }
        }

        // Try: lhs needs loading, rhs in register
        if let Operand::Value(rv) = rhs {
            if let Some((rhs_x, rhs_w)) = self.value_reg_name(rv) {
                self.operand_to_x0(lhs);
                let rhs_reg = if use_32bit { rhs_w } else { rhs_x };
                if use_32bit {
                    self.state.emit_fmt(format_args!("    cmp w0, {}", rhs_reg));
                } else {
                    self.state.emit_fmt(format_args!("    cmp x0, {}", rhs_reg));
                }
                return;
            }
        }

        // Try: lhs in x0 (accumulator), rhs is immediate
        if let Operand::Const(c) = rhs {
            if let Some((imm, sh)) = Self::const_as_cmp_imm12(c, ty) {
                let suffix = if sh == 12 { ", lsl #12" } else { "" };
                self.operand_to_x0(lhs);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    cmp w0, #{}{}", imm, suffix));
                } else {
                    self.state
                        .emit_fmt(format_args!("    cmp x0, #{}{}", imm, suffix));
                }
                return;
            }
            if let Some((imm, sh)) = Self::const_as_cmn_imm12(c, ty) {
                let suffix = if sh == 12 { ", lsl #12" } else { "" };
                self.operand_to_x0(lhs);
                if use_32bit {
                    self.state
                        .emit_fmt(format_args!("    cmn w0, #{}{}", imm, suffix));
                } else {
                    self.state
                        .emit_fmt(format_args!("    cmn x0, #{}{}", imm, suffix));
                }
                return;
            }
        }

        // Fallback: load both into x0/x1
        self.operand_to_x0(lhs);
        self.state.emit("    mov x1, x0");
        self.load_cmp_rhs_to_x0(rhs, ty);
        if use_32bit {
            self.state.emit("    cmp w1, w0");
        } else {
            self.state.emit("    cmp x1, x0");
        }
    }

    // --- AArch64 large-offset helpers ---

    /// Emit a large immediate subtraction from sp. Uses x17 (IP1) as scratch.
    pub(super) fn emit_sub_sp(&mut self, n: i64) {
        if n == 0 {
            return;
        }
        if n <= 4095 {
            self.state.emit_fmt(format_args!("    sub sp, sp, #{}", n));
        } else {
            self.emit_load_imm64("x17", n);
            self.state.emit("    sub sp, sp, x17");
        }
    }

    /// Emit a large immediate addition to sp. Uses x17 (IP1) as scratch.
    pub(super) fn emit_add_sp(&mut self, n: i64) {
        if n == 0 {
            return;
        }
        if n <= 4095 {
            self.state.emit_fmt(format_args!("    add sp, sp, #{}", n));
        } else {
            self.emit_load_imm64("x17", n);
            self.state.emit("    add sp, sp, x17");
        }
    }

    /// Get the access size in bytes for an AArch64 load/store instruction and register.
    /// For str/ldr, the access size depends on the register:
    /// w registers = 4 bytes, x registers = 8 bytes,
    /// s (single-precision float) = 4 bytes, d (double-precision float) = 8 bytes,
    /// q (SIMD/quad) = 16 bytes.
    fn access_size_for_instr(instr: &str, reg: &str) -> i64 {
        match instr {
            "strb" | "ldrb" | "ldrsb" => 1,
            "strh" | "ldrh" | "ldrsh" => 2,
            "ldrsw" => 4,
            "str" | "ldr" => {
                if reg.starts_with('w') || reg.starts_with('s') {
                    4
                } else if reg.starts_with('h') {
                    2
                } else if reg.starts_with('b') {
                    1
                } else if reg.starts_with('q') {
                    16
                } else {
                    // x registers and d registers are both 8 bytes
                    8
                }
            }
            _ => 1, // conservative default
        }
    }

    /// Check if an offset is valid for unsigned immediate addressing on AArch64.
    /// The unsigned offset is a 12-bit field scaled by access size: max = 4095 * access_size.
    /// The offset must also be naturally aligned to the access size.
    pub(super) fn is_valid_imm_offset(offset: i64, instr: &str, reg: &str) -> bool {
        if offset < 0 {
            return false;
        }
        let access_size = Self::access_size_for_instr(instr, reg);
        let max_offset = 4095 * access_size;
        offset <= max_offset && offset % access_size == 0
    }

    /// Bias a frame-slot offset by any outstanding stack-pointer adjustment.
    ///
    /// `emit_acc_save` lowers sp by 16 for the duration of an emission that
    /// would otherwise clobber the accumulator. Every slot is addressed
    /// sp-relative (or x19-relative, where x19 was captured from the *unshifted*
    /// sp), so offsets computed inside that window must be biased by the same
    /// delta. Frames that address through x29 (dynamic alloca) are unaffected
    /// by a push and must NOT be biased.
    ///
    /// The field is zero everywhere else, so this is a no-op outside the
    /// protected window and existing codegen is unchanged.
    #[inline]
    fn slot_offset(&self, offset: i64) -> i64 {
        if self.state.has_dyn_alloca {
            offset
        } else {
            offset + self.state.out.rsp_frame_size
        }
    }

    /// Emit store to [base, #offset], handling large offsets.
    /// For large frames with x19 as frame base register, tries x19-relative addressing
    /// before falling back to the expensive movz+movk+add sequence.
    pub(super) fn emit_store_to_sp(&mut self, reg: &str, offset: i64, instr: &str) {
        let offset = self.slot_offset(offset);
        // When DynAlloca is present, use x29 (frame pointer) as base.
        let base = if self.state.has_dyn_alloca {
            "x29"
        } else {
            "sp"
        };
        if Self::is_valid_imm_offset(offset, instr, reg) {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                instr, reg, base, offset
            ));
        } else if let Some(fb_offset) = self.frame_base_offset {
            // Try x19-relative addressing (x19 = sp + frame_base_offset)
            let rel_offset = offset - fb_offset;
            if Self::is_valid_imm_offset(rel_offset, instr, reg) {
                self.state.emit_fmt(format_args!(
                    "    {} {}, [x19, #{}]",
                    instr, reg, rel_offset
                ));
            } else {
                self.load_large_imm("x17", offset);
                self.state
                    .emit_fmt(format_args!("    add x17, {}, x17", base));
                self.state
                    .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
            }
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add x17, {}, x17", base));
            self.state
                .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
        }
    }

    /// Emit load from [base, #offset], handling large offsets.
    /// For large frames with x19 as frame base register, tries x19-relative addressing.
    pub(super) fn emit_load_from_sp(&mut self, reg: &str, offset: i64, instr: &str) {
        let offset = self.slot_offset(offset);
        let base = if self.state.has_dyn_alloca {
            "x29"
        } else {
            "sp"
        };
        if Self::is_valid_imm_offset(offset, instr, reg) {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                instr, reg, base, offset
            ));
        } else if let Some(fb_offset) = self.frame_base_offset {
            let rel_offset = offset - fb_offset;
            if Self::is_valid_imm_offset(rel_offset, instr, reg) {
                self.state.emit_fmt(format_args!(
                    "    {} {}, [x19, #{}]",
                    instr, reg, rel_offset
                ));
            } else {
                self.load_large_imm("x17", offset);
                self.state
                    .emit_fmt(format_args!("    add x17, {}, x17", base));
                self.state
                    .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
            }
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add x17, {}, x17", base));
            self.state
                .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
        }
    }

    /// Emit store to [sp, #offset] using the REAL sp register, even when alloca is present.
    /// Used for storing into dynamically-allocated call stack arg areas that live at the
    /// current sp, NOT in the frame (x29-relative).
    pub(super) fn emit_store_to_raw_sp(&mut self, reg: &str, offset: i64, instr: &str) {
        if Self::is_valid_imm_offset(offset, instr, reg) {
            self.state
                .emit_fmt(format_args!("    {} {}, [sp, #{}]", instr, reg, offset));
        } else {
            self.load_large_imm("x17", offset);
            self.state.emit("    add x17, sp, x17");
            self.state
                .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
        }
    }

    /// Emit `stp reg1, reg2, [base, #offset]` handling large offsets.
    /// Uses x19 frame base for large frames when possible.
    pub(super) fn emit_stp_to_sp(&mut self, reg1: &str, reg2: &str, offset: i64) {
        let offset = self.slot_offset(offset);
        let base = if self.state.has_dyn_alloca {
            "x29"
        } else {
            "sp"
        };
        // stp supports signed offsets in [-512, 504] range (multiples of 8)
        if (-512..=504).contains(&offset) {
            self.state.emit_fmt(format_args!(
                "    stp {}, {}, [{}, #{}]",
                reg1, reg2, base, offset
            ));
        } else if let Some(fb_offset) = self.frame_base_offset {
            let rel = offset - fb_offset;
            if (-512..=504).contains(&rel) {
                self.state
                    .emit_fmt(format_args!("    stp {}, {}, [x19, #{}]", reg1, reg2, rel));
            } else {
                self.load_large_imm("x17", offset);
                self.state
                    .emit_fmt(format_args!("    add x17, {}, x17", base));
                self.state
                    .emit_fmt(format_args!("    stp {}, {}, [x17]", reg1, reg2));
            }
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add x17, {}, x17", base));
            self.state
                .emit_fmt(format_args!("    stp {}, {}, [x17]", reg1, reg2));
        }
    }

    pub(super) fn emit_ldp_from_sp(&mut self, reg1: &str, reg2: &str, offset: i64) {
        let offset = self.slot_offset(offset);
        let base = if self.state.has_dyn_alloca {
            "x29"
        } else {
            "sp"
        };
        if (-512..=504).contains(&offset) {
            self.state.emit_fmt(format_args!(
                "    ldp {}, {}, [{}, #{}]",
                reg1, reg2, base, offset
            ));
        } else if let Some(fb_offset) = self.frame_base_offset {
            let rel = offset - fb_offset;
            if (-512..=504).contains(&rel) {
                self.state
                    .emit_fmt(format_args!("    ldp {}, {}, [x19, #{}]", reg1, reg2, rel));
            } else {
                self.load_large_imm("x17", offset);
                self.state
                    .emit_fmt(format_args!("    add x17, {}, x17", base));
                self.state
                    .emit_fmt(format_args!("    ldp {}, {}, [x17]", reg1, reg2));
            }
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add x17, {}, x17", base));
            self.state
                .emit_fmt(format_args!("    ldp {}, {}, [x17]", reg1, reg2));
        }
    }

    /// Emit `add dest, sp, #offset` handling large offsets.
    /// Uses x19 frame base when available, falls back to x17 scratch.
    pub(super) fn emit_add_sp_offset(&mut self, dest: &str, offset: i64) {
        let offset = self.slot_offset(offset);
        let base = if self.state.has_dyn_alloca {
            "x29"
        } else {
            "sp"
        };
        if (0..=4095).contains(&offset) {
            self.state
                .emit_fmt(format_args!("    add {}, {}, #{}", dest, base, offset));
        } else if let Some(fb_offset) = self.frame_base_offset {
            let rel = offset - fb_offset;
            if (0..=4095).contains(&rel) {
                self.state
                    .emit_fmt(format_args!("    add {}, x19, #{}", dest, rel));
            } else if (-4095..0).contains(&rel) {
                self.state
                    .emit_fmt(format_args!("    sub {}, x19, #{}", dest, -rel));
            } else {
                self.load_large_imm("x17", offset);
                self.state
                    .emit_fmt(format_args!("    add {}, {}, x17", dest, base));
            }
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add {}, {}, x17", dest, base));
        }
    }

    /// Compute the address of an alloca into `dest`, handling over-aligned allocas.
    /// For normal allocas: `dest = sp + offset`.
    /// For over-aligned allocas: `dest = (sp + offset + align-1) & -align`.
    /// `offset` is the raw stack slot offset (already adjusted for call setup if needed).
    ///
    /// The rounding bias folds into the frame offset and `-align` is a
    /// logical immediate for every power of two, so the over-aligned form is
    /// two instructions and needs no scratch register.  It used to stage
    /// both constants in x17, which overwrote a `dest` of x17 -- the base
    /// register of by-value aggregate arguments and of binary128 accesses --
    /// with the mask, so the copy read from address `-align`
    /// (gcc.c-torture execute/pr92904.c at -O1: a union with a 32-byte
    /// aligned member passed to a variadic function).
    pub(super) fn emit_alloca_addr(&mut self, dest: &str, val_id: u32, offset: i64) {
        if let Some(align) = self.state.alloca_over_align(val_id) {
            self.emit_add_sp_offset(dest, offset + align as i64 - 1);
            self.state.emit_fmt(format_args!(
                "    and {}, {}, #{}",
                dest,
                dest,
                -(align as i64)
            ));
        } else {
            self.emit_add_sp_offset(dest, offset);
        }
    }

    /// Emit `add dest, x29, #offset` handling large offsets.
    /// Uses x17 (IP1) as scratch for offsets > 4095.
    pub(super) fn emit_add_fp_offset(&mut self, dest: &str, offset: i64) {
        if (0..=4095).contains(&offset) {
            self.state
                .emit_fmt(format_args!("    add {}, x29, #{}", dest, offset));
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add {}, x29, x17", dest));
        }
    }

    /// Emit load from an arbitrary base register with offset, handling large offsets via x17.
    /// For offsets that exceed the ARM64 unsigned immediate range, materializes the
    /// effective address into x17 and loads from [x17].
    pub(super) fn emit_load_from_reg(&mut self, dest: &str, base: &str, offset: i64, instr: &str) {
        if Self::is_valid_imm_offset(offset, instr, dest) {
            self.state.emit_fmt(format_args!(
                "    {} {}, [{}, #{}]",
                instr, dest, base, offset
            ));
        } else {
            self.load_large_imm("x17", offset);
            self.state
                .emit_fmt(format_args!("    add x17, {}, x17", base));
            self.state
                .emit_fmt(format_args!("    {} {}, [x17]", instr, dest));
        }
    }

    /// Load an immediate into a register using the most efficient sequence.
    /// Handles all 64-bit values including negatives via MOVZ/MOVK or MOVN/MOVK.
    pub(super) fn load_large_imm(&mut self, reg: &str, val: i64) {
        self.emit_load_imm64(reg, val);
    }

    /// Load a 64-bit immediate value into a register using movz/movn + movk sequence.
    /// Uses MOVN (move-not) for values where most halfwords are 0xFFFF, which
    /// gives shorter sequences for negative numbers and large values.
    /// `cmp acc, #value` -- or `cmn` for a negated 12-bit immediate, or
    /// the value materialized in `scratch` -- as the switch compares need
    /// (GCC 16.2 and Clang 23.1.5 use the immediate forms).
    fn emit_cmp_imm_or_reg(&mut self, acc: &str, scratch: &str, value: i64) {
        if (0..=4095).contains(&value) {
            self.state.emit_fmt(format_args!("    cmp {acc}, #{value}"));
        } else if (-4095..0).contains(&value) {
            self.state
                .emit_fmt(format_args!("    cmn {acc}, #{}", -value));
        } else {
            self.emit_load_imm64(scratch, value);
            self.state
                .emit_fmt(format_args!("    cmp {acc}, {scratch}"));
        }
    }

    pub(super) fn emit_load_imm64(&mut self, reg: &str, val: i64) {
        let bits = val as u64;
        if bits == 0 {
            self.state.emit_fmt(format_args!("    mov {}, #0", reg));
            return;
        }
        if bits == 0xFFFFFFFF_FFFFFFFF {
            // All-ones: MOVN reg, #0 produces NOT(0) = 0xFFFFFFFFFFFFFFFF
            self.state.emit_fmt(format_args!("    movn {}, #0", reg));
            return;
        }

        // Extract 16-bit halfwords
        let hw: [u16; 4] = [
            (bits & 0xffff) as u16,
            ((bits >> 16) & 0xffff) as u16,
            ((bits >> 32) & 0xffff) as u16,
            ((bits >> 48) & 0xffff) as u16,
        ];

        // Count how many halfwords are 0x0000 vs 0xFFFF to pick MOVZ vs MOVN
        let zeros = hw.iter().filter(|&&h| h == 0x0000).count();
        let ones = hw.iter().filter(|&&h| h == 0xFFFF).count();

        if ones > zeros {
            // Use MOVN (move-not) strategy: start with all-ones, patch non-0xFFFF halfwords
            // MOVN sets the register to NOT(imm16 << shift)
            let mut first = true;
            for (i, &h) in hw.iter().enumerate() {
                if h != 0xFFFF {
                    let shift = i * 16;
                    let not_h = (!h) as u64 & 0xffff;
                    if first {
                        if shift == 0 {
                            self.state
                                .emit_fmt(format_args!("    movn {}, #{}", reg, not_h));
                        } else {
                            self.state.emit_fmt(format_args!(
                                "    movn {}, #{}, lsl #{}",
                                reg, not_h, shift
                            ));
                        }
                        first = false;
                    } else if shift == 0 {
                        self.state
                            .emit_fmt(format_args!("    movk {}, #{}", reg, h as u64));
                    } else {
                        self.state.emit_fmt(format_args!(
                            "    movk {}, #{}, lsl #{}",
                            reg, h as u64, shift
                        ));
                    }
                }
            }
        } else {
            // Use MOVZ (move-zero) strategy: start with all-zeros, patch non-0x0000 halfwords
            let mut first = true;
            for (i, &h) in hw.iter().enumerate() {
                if h != 0x0000 {
                    let shift = i * 16;
                    if first {
                        if shift == 0 {
                            self.state
                                .emit_fmt(format_args!("    movz {}, #{}", reg, h as u64));
                        } else {
                            self.state.emit_fmt(format_args!(
                                "    movz {}, #{}, lsl #{}",
                                reg, h as u64, shift
                            ));
                        }
                        first = false;
                    } else if shift == 0 {
                        self.state
                            .emit_fmt(format_args!("    movk {}, #{}", reg, h as u64));
                    } else {
                        self.state.emit_fmt(format_args!(
                            "    movk {}, #{}, lsl #{}",
                            reg, h as u64, shift
                        ));
                    }
                }
            }
        }
    }

    /// Emit function prologue: allocate stack and save fp/lr.
    pub(super) fn emit_prologue_arm(&mut self, frame_size: i64) {
        const PAGE_SIZE: i64 = 4096;
        if frame_size > 0 && frame_size <= 504 {
            self.state
                .emit_fmt(format_args!("    stp x29, x30, [sp, #-{}]!", frame_size));
            if self.state.emit_cfi {
                self.state
                    .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x29, -{}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x30, -{}", frame_size - 8));
            }
        } else if frame_size > PAGE_SIZE {
            // Stack probing: for large frames, touch each page so the kernel
            // can grow the stack mapping. Without this, a single large sub
            // can skip guard pages and cause a segfault.
            let probe_label = self.state.fresh_label("stack_probe");
            self.emit_load_imm64("x17", frame_size);
            self.state.emit_fmt(format_args!("{}:", probe_label));
            self.state
                .emit_fmt(format_args!("    sub sp, sp, #{}", PAGE_SIZE));
            self.state.emit("    str xzr, [sp]");
            self.state
                .emit_fmt(format_args!("    sub x17, x17, #{}", PAGE_SIZE));
            self.state
                .emit_fmt(format_args!("    cmp x17, #{}", PAGE_SIZE));
            self.state
                .emit_fmt(format_args!("    b.hi {}", probe_label));
            self.state.emit("    sub sp, sp, x17");
            self.state.emit("    str xzr, [sp]");
            self.state.emit("    stp x29, x30, [sp]");
            if self.state.emit_cfi {
                self.state
                    .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x29, -{}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x30, -{}", frame_size - 8));
            }
        } else {
            self.emit_sub_sp(frame_size);
            self.state.emit("    stp x29, x30, [sp]");
            if self.state.emit_cfi {
                self.state
                    .emit_fmt(format_args!("    .cfi_def_cfa_offset {}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x29, -{}", frame_size));
                self.state
                    .emit_fmt(format_args!("    .cfi_offset x30, -{}", frame_size - 8));
            }
        }
        self.state.emit("    mov x29, sp");
        if self.state.emit_cfi {
            self.state.emit("    .cfi_def_cfa_register x29");
        }
    }

    /// Emit function epilogue: restore fp/lr and deallocate stack.
    pub(super) fn emit_epilogue_arm(&mut self, frame_size: i64) {
        if self.state.has_dyn_alloca {
            // DynAlloca modified SP at runtime; restore from frame pointer.
            self.state.emit("    mov sp, x29");
        }
        if frame_size > 0 && frame_size <= 504 {
            self.state
                .emit_fmt(format_args!("    ldp x29, x30, [sp], #{}", frame_size));
        } else {
            self.state.emit("    ldp x29, x30, [sp]");
            self.emit_add_sp(frame_size);
        }
    }

    /// Load an operand into x0.
    pub(super) fn operand_to_x0(&mut self, op: &Operand) {
        match op {
            Operand::Const(c) => {
                self.state.reg_cache.invalidate_acc();
                match c {
                    IrConst::I8(v) => self.state.emit_fmt(format_args!("    mov x0, #{}", v)),
                    IrConst::I16(v) => self.state.emit_fmt(format_args!("    mov x0, #{}", v)),
                    IrConst::I32(v) => {
                        if *v >= -65536 && *v <= 65535 {
                            self.state.emit_fmt(format_args!("    mov x0, #{}", v));
                        } else {
                            // Sign-extend to 64-bit before loading into x0.
                            // Using the i64 path ensures negative I32 values get
                            // proper sign extension (upper 32 bits = 0xFFFFFFFF).
                            self.emit_load_imm64("x0", *v as i64);
                        }
                    }
                    IrConst::D32(v) => {
                        // BID bit pattern, zero-extended: values through
                        // imm16 are one `mov` (the movz alias); anything
                        // larger needs the movz/movk sequence (which also
                        // finds the single-`movn` form where it applies) —
                        // a bare `mov x0, #N` past 65535 is unencodable
                        // and GAS rejects it. Garden-variety decimal
                        // literals all exceed it (2.0DF = 0x32000014).
                        if *v <= 65535 {
                            self.state.emit_fmt(format_args!("    mov x0, #{}", v));
                        } else {
                            self.emit_load_imm64("x0", *v as i64);
                        }
                    }
                    IrConst::D64(v) => {
                        self.emit_load_imm64("x0", *v as i64);
                    }
                    IrConst::I64(v) => {
                        if *v >= -65536 && *v <= 65535 {
                            self.state.emit_fmt(format_args!("    mov x0, #{}", v));
                        } else {
                            self.emit_load_imm64("x0", *v);
                        }
                    }
                    IrConst::F32(v) => self.emit_load_imm64("x0", v.to_bits() as i64),
                    IrConst::F64(v) => self.emit_load_imm64("x0", v.to_bits() as i64),
                    IrConst::LongDouble(v, _) => self.emit_load_imm64("x0", v.to_bits() as i64),
                    IrConst::I128(v) => self.emit_load_imm64("x0", *v as i64), // truncate to 64-bit
                    IrConst::Zero => self.state.emit("    mov x0, #0"),
                }
            }
            Operand::Value(v) => {
                let is_alloca = self.state.is_alloca(v.0);
                if self.state.reg_cache.acc_has(v.0, is_alloca) {
                    return; // Cache hit — x0 already holds this value.
                }
                // Check for callee-saved register assignment.
                if let Some(&reg) = self.reg_assignments.get(&v.0) {
                    if is_arm_fp_phys(reg) {
                        self.state
                            .emit_fmt(format_args!("    fmov x0, d{}", reg.0 - 24));
                    } else {
                        let reg_name = callee_saved_name(reg);
                        self.state
                            .emit_fmt(format_args!("    mov x0, {}", reg_name));
                    }
                    self.state.reg_cache.set_acc(v.0, false);
                    return;
                }
                if let Some(slot) = self.state.get_slot(v.0) {
                    if is_alloca {
                        self.emit_alloca_addr("x0", v.0, slot.0);
                    } else {
                        self.emit_load_from_sp("x0", slot.0, "ldr");
                    }
                    self.state.reg_cache.set_acc(v.0, is_alloca);
                } else if self.state.reg_cache.acc_has(v.0, false)
                    || self.state.reg_cache.acc_has(v.0, true)
                {
                    // Value has no slot or register but is in the accumulator cache
                    // (skip-slot optimization: immediately-consumed values stay in x0).
                } else {
                    // There is no location left to reload this value from: it has
                    // no callee-saved register, no stack slot, and it is not in
                    // the accumulator.  x0 was clobbered while this value's only
                    // home was x0.
                    //
                    // This used to emit `mov x0, #0`, which turned the loss into
                    // a *silent miscompile*: `sha256_transform`'s checksum lost its
                    // `state[3]` term on AArch64 and produced a wrong digest that
                    // still passed the kernel's own known-answer self-check
                    // (BUG-2026-09-09).  A wrong binary is worse than a stopped
                    // compile, so this is now a hard internal error — the driver
                    // reports it as `ccc: internal error`.
                    //
                    // The staging order that used to reach here is fixed in
                    // `stage_operands_acc_first` (see alu.rs); reaching this point
                    // means a new path clobbers the accumulator too early.
                    panic!(
                        "AArch64: value v{} has no register assignment, no stack slot, and \
                         is not in the accumulator — its only home was x0 and x0 was \
                         clobbered (BUG-2026-09-09). Refusing to emit a materialised zero.",
                        v.0
                    );
                }
            }
        }
    }

    /// Store x0 to a value's destination (register or stack slot).
    pub(super) fn store_x0_to(&mut self, dest: &Value) {
        if let Some(&reg) = self.reg_assignments.get(&dest.0) {
            // Value has a callee-saved register: store only to register, skip stack.
            if is_arm_fp_phys(reg) {
                self.state
                    .emit_fmt(format_args!("    fmov d{}, x0", reg.0 - 24));
            } else {
                let reg_name = callee_saved_name(reg);
                self.state
                    .emit_fmt(format_args!("    mov {}, x0", reg_name));
            }
        } else if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_sp("x0", slot.0, "str");
        }
        self.state.reg_cache.set_acc(dest.0, false);
    }

    /// `store_x0_to` followed by dropping the accumulator entry — but ONLY
    /// when the value actually reached a durable home.
    ///
    /// When `dest` has neither a register assignment nor a stack slot, x0 is
    /// its sole home: invalidating the accumulator there orphans the value,
    /// and the next `operand_to_x0(dest)` has nothing left to reload it from
    /// (it used to emit `mov x0, #0` and silently miscompile). `fannkuch.c`
    /// at -Os reached exactly that state through `emit_load_indexed_impl`,
    /// whose `ldrsw x0, […]` produced a value with no other home.
    ///
    /// Use this (not `store_x0_to` + `invalidate_acc`) wherever the caller
    /// treats x0 as pure scratch after the store.
    pub(super) fn store_x0_to_and_release(&mut self, dest: &Value) {
        let homed =
            self.reg_assignments.contains_key(&dest.0) || self.state.get_slot(dest.0).is_some();
        self.store_x0_to(dest);
        if homed {
            self.state.reg_cache.invalidate_acc();
        }
    }

    // --- 128-bit integer helpers ---
    // Convention: 128-bit values use x0 (low 64 bits) and x1 (high 64 bits).
    // Stack slots for 128-bit values are 16 bytes: slot(sp) = low, slot+8(sp) = high.

    /// Load a 128-bit operand into x0 (low) : x1 (high).
    pub(super) fn operand_to_x0_x1(&mut self, op: &Operand) {
        match op {
            Operand::Const(c) => {
                match c {
                    IrConst::I128(v) => {
                        let low = *v as u64;
                        let high = (*v >> 64) as u64;
                        self.emit_load_imm64("x0", low as i64);
                        self.emit_load_imm64("x1", high as i64);
                    }
                    IrConst::Zero => {
                        self.state.emit("    mov x0, #0");
                        self.state.emit("    mov x1, #0");
                    }
                    IrConst::LongDouble(_, f128_bytes) => {
                        // _Float128 carrier constant: the 16 bytes ARE the
                        // value — stage bit-exactly (an f64 conversion here
                        // would integer-reinterpret the binary128 pattern).
                        let lo = u64::from_le_bytes(f128_bytes[0..8].try_into().unwrap());
                        let hi = u64::from_le_bytes(f128_bytes[8..16].try_into().unwrap());
                        self.emit_load_imm64("x0", lo as i64);
                        self.emit_load_imm64("x1", hi as i64);
                    }
                    _ => {
                        // Other consts: load into x0, zero-extend high half
                        self.operand_to_x0(op);
                        self.state.emit("    mov x1, #0");
                    }
                }
            }
            Operand::Value(v) => {
                if let Some(slot) = self.state.get_slot(v.0) {
                    if self.state.is_alloca(v.0) {
                        // Alloca: address, not a 128-bit value itself
                        self.emit_alloca_addr("x0", v.0, slot.0);
                        self.state.emit("    mov x1, #0");
                    } else if self.state.is_i128_value(v.0) {
                        // 128-bit value in 16-byte stack slot
                        self.emit_load_from_sp("x0", slot.0, "ldr");
                        self.emit_load_from_sp("x1", slot.0 + 8, "ldr");
                    } else if let Some((src_id, offset, is_indirect)) =
                        self.state.get_f128_source(v.0)
                    {
                        // Tracked full-precision F128 value consumed in a
                        // 128-bit context (F128Neg/F128Fabs/F128Copysign
                        // results are typed F128 but their U128-carrier
                        // consumers need all 16 bytes). Loading by value
                        // type here would fetch 8 bytes and zero the high
                        // half, silently truncating the carrier (observed:
                        // -a == -1.5F128 failed in f128_softfloat).
                        if is_indirect {
                            if let Some(ptr_slot) = self.state.get_slot(src_id) {
                                self.emit_load_from_sp("x9", ptr_slot.0, "ldr");
                                if offset != 0 {
                                    self.emit_add_offset_to_addr_reg_impl(offset);
                                }
                                self.emit_load_pair_indirect_impl();
                                return;
                            }
                        } else if let Some(src_slot) = self.state.get_slot(src_id) {
                            let base = src_slot.0 + offset;
                            self.emit_load_from_sp("x0", base, "ldr");
                            self.emit_load_from_sp("x1", base + 8, "ldr");
                            return;
                        }
                        // Tracker entry without a usable slot: fall through
                        // to the typed load below.
                        let _ = slot;
                    } else {
                        // Non-i128 value (e.g. shift amount): load 8 bytes, zero high
                        // Check register allocation first, since register-allocated values
                        // may not have their stack slot written.
                        if let Some(&reg) = self.reg_assignments.get(&v.0) {
                            let reg_name = callee_saved_name(reg);
                            self.state
                                .emit_fmt(format_args!("    mov x0, {}", reg_name));
                        } else {
                            self.emit_load_from_sp("x0", slot.0, "ldr");
                        }
                        self.state.emit("    mov x1, #0");
                    }
                } else {
                    // No stack slot: check register allocation
                    if let Some(&reg) = self.reg_assignments.get(&v.0) {
                        let reg_name = callee_saved_name(reg);
                        self.state
                            .emit_fmt(format_args!("    mov x0, {}", reg_name));
                        self.state.emit("    mov x1, #0");
                    } else {
                        self.state.emit("    mov x0, #0");
                        self.state.emit("    mov x1, #0");
                    }
                }
            }
        }
    }

    /// Store x0 (low) : x1 (high) to a 128-bit value's stack slot.
    pub(super) fn store_x0_x1_to(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_sp("x0", slot.0, "str");
            self.emit_store_to_sp("x1", slot.0 + 8, "str");
        }
    }

    /// Prepare a 128-bit binary operation: load lhs into x2:x3, rhs into x4:x5.
    /// (Uses x0:x1 as temporaries during loading.)
    pub(super) fn prep_i128_binop(&mut self, lhs: &Operand, rhs: &Operand) {
        self.operand_to_x0_x1(lhs);
        self.state.emit("    mov x2, x0");
        self.state.emit("    mov x3, x1");
        self.operand_to_x0_x1(rhs);
        self.state.emit("    mov x4, x0");
        self.state.emit("    mov x5, x1");
    }

    // emit_i128_binop and emit_i128_cmp use the shared default implementations
    // via ArchCodegen trait defaults, with per-op primitives defined in the trait impl above.

    pub(super) fn str_for_type(ty: IrType) -> &'static str {
        match ty {
            IrType::I8 | IrType::U8 => "strb",
            IrType::I16 | IrType::U16 => "strh",
            // D32 rides the 32-bit arm: a 32-bit carrier is a 32-bit
            // carrier — moves never interpret the bits (cf. `reg_for_type`
            // and `load_instr_for_type_impl`, which classify D32 identically).
            IrType::I32 | IrType::U32 | IrType::F32 | IrType::D32 => "str", // 32-bit store with w register
            _ => "str", // 64-bit store with x register
        }
    }

    /// Get the appropriate register name for a given base and type.
    pub(super) fn reg_for_type(base: &str, ty: IrType) -> &'static str {
        let use_w = matches!(
            ty,
            IrType::I8
                | IrType::U8
                | IrType::I16
                | IrType::U16
                | IrType::I32
                | IrType::U32
                | IrType::F32
                // D32 views through w registers exactly like U32: moves
                // only, zero-extending (cf. `str_for_type`).
                | IrType::D32
        );
        match base {
            "x0" => {
                if use_w {
                    "w0"
                } else {
                    "x0"
                }
            }
            "x1" => {
                if use_w {
                    "w1"
                } else {
                    "x1"
                }
            }
            "x2" => {
                if use_w {
                    "w2"
                } else {
                    "x2"
                }
            }
            "x3" => {
                if use_w {
                    "w3"
                } else {
                    "x3"
                }
            }
            "x4" => {
                if use_w {
                    "w4"
                } else {
                    "x4"
                }
            }
            "x5" => {
                if use_w {
                    "w5"
                } else {
                    "x5"
                }
            }
            "x6" => {
                if use_w {
                    "w6"
                } else {
                    "x6"
                }
            }
            "x7" => {
                if use_w {
                    "w7"
                } else {
                    "x7"
                }
            }
            "x8" => {
                if use_w {
                    "w8"
                } else {
                    "x8"
                }
            }
            _ => "x0",
        }
    }

    /// Parse a load instruction token into the actual ARM instruction and destination register.
    /// ARM's "ldr" instruction is width-polymorphic (the register determines access width),
    /// so load_instr_for_type returns "ldr32"/"ldr64" tokens to distinguish 32-bit from 64-bit.
    pub(super) fn arm_parse_load(instr: &'static str) -> (&'static str, &'static str) {
        match instr {
            "ldr32" => ("ldr", "w0"),
            "ldr64" => ("ldr", "x0"),
            "ldrb" | "ldrh" => (instr, "w0"),
            // ldrsb, ldrsh, ldrsw all sign-extend into x0
            _ => (instr, "x0"),
        }
    }

    /// Like arm_parse_load but returns the w/x variant of the given register number
    /// instead of hardcoded x0/w0. Used when x0 must not be clobbered.
    pub(super) fn arm_parse_load_to_reg(
        instr: &'static str,
        xreg: &'static str,
        wreg: &'static str,
    ) -> (&'static str, &'static str) {
        match instr {
            "ldr32" => ("ldr", wreg),
            "ldr64" => ("ldr", xreg),
            "ldrb" | "ldrh" => (instr, wreg),
            // ldrsb, ldrsh, ldrsw all sign-extend into the x-width register
            _ => (instr, xreg),
        }
    }

    // --- Intrinsic helpers (NEON) ---

    /// Load the address represented by a pointer Value into the given register.
    /// For alloca values, computes the address; for others, loads the stored pointer.
    pub(super) fn load_ptr_to_reg(&mut self, ptr: &Value, reg: &str) {
        if let Some(slot) = self.state.get_slot(ptr.0) {
            if self.state.is_alloca(ptr.0) {
                self.emit_alloca_addr(reg, ptr.0, slot.0);
            } else {
                self.emit_load_from_sp(reg, slot.0, "ldr");
            }
        }
    }

    // ── Call register arg helpers ───────────────────────────────────────────

    /// Load an operand into the given destination register, accounting for SP adjustment.
    /// When `needs_adjusted_load` is true, values must be loaded from adjusted stack offsets
    /// or callee-saved registers (since SP has been modified for stack args).
    pub(super) fn emit_load_arg_to_reg(
        &mut self,
        arg: &Operand,
        dest: &str,
        slot_adjust: i64,
        extra_sp_adj: i64,
        needs_adjusted_load: bool,
    ) {
        if needs_adjusted_load || extra_sp_adj > 0 {
            match arg {
                Operand::Value(v) => {
                    if let Some(&reg) = self.reg_assignments.get(&v.0) {
                        if is_arm_fp_phys(reg) {
                            self.state
                                .emit_fmt(format_args!("    fmov {}, d{}", dest, reg.0 - 24));
                        } else {
                            self.state.emit_fmt(format_args!(
                                "    mov {}, {}",
                                dest,
                                callee_saved_name(reg)
                            ));
                        }
                    } else if let Some(slot) = self.state.get_slot(v.0) {
                        let adjusted = slot.0 + slot_adjust + extra_sp_adj;
                        if self.state.is_alloca(v.0) {
                            self.emit_alloca_addr(dest, v.0, adjusted);
                        } else {
                            self.emit_load_from_sp(dest, adjusted, "ldr");
                        }
                    } else {
                        self.state.emit_fmt(format_args!("    mov {}, #0", dest));
                    }
                }
                Operand::Const(_) => {
                    self.operand_to_x0(arg);
                    if dest != "x0" {
                        self.state.emit_fmt(format_args!("    mov {}, x0", dest));
                    }
                }
            }
        } else {
            // For Value operands, load directly into dest to avoid clobbering x0.
            // The operand_to_x0 path unconditionally uses x0 as scratch, which
            // can destroy previously-loaded argument registers (e.g., when struct
            // arguments are reordered in a call like check(y, x)).
            match arg {
                Operand::Value(v) => {
                    if let Some(&reg) = self.reg_assignments.get(&v.0) {
                        if is_arm_fp_phys(reg) {
                            self.state
                                .emit_fmt(format_args!("    fmov {}, d{}", dest, reg.0 - 24));
                        } else {
                            self.state.emit_fmt(format_args!(
                                "    mov {}, {}",
                                dest,
                                callee_saved_name(reg)
                            ));
                        }
                    } else if let Some(slot) = self.state.get_slot(v.0) {
                        if self.state.is_alloca(v.0) {
                            self.emit_alloca_addr(dest, v.0, slot.0);
                        } else {
                            self.emit_load_from_sp(dest, slot.0, "ldr");
                        }
                    } else {
                        self.state.emit_fmt(format_args!("    mov {}, #0", dest));
                    }
                }
                Operand::Const(_) => {
                    self.operand_to_x0(arg);
                    if dest != "x0" {
                        self.state.emit_fmt(format_args!("    mov {}, x0", dest));
                    }
                }
            }
        }
    }

    /// Phase 2a: Load GP integer register args into temp registers (x9-x16).
    pub(super) fn emit_call_gp_to_temps(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        slot_adjust: i64,
        needs_adjusted_load: bool,
    ) {
        let mut gp_tmp_idx = 0usize;
        for (i, arg) in args.iter().enumerate() {
            if !matches!(arg_classes[i], CallArgClass::IntReg { .. }) {
                continue;
            }
            if gp_tmp_idx >= 8 {
                break;
            }
            self.emit_load_arg_to_reg(arg, "x0", slot_adjust, 0, needs_adjusted_load);
            self.state
                .emit_fmt(format_args!("    mov {}, x0", ARM_TMP_REGS[gp_tmp_idx]));
            gp_tmp_idx += 1;
        }
    }

    /// Phase 2b: Load FP register args, handling F128 via temp stack + __extenddftf2.
    pub(super) fn emit_call_fp_reg_args(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        arg_types: &[IrType],
        slot_adjust: i64,
        needs_adjusted_load: bool,
    ) {
        let fp_reg_assignments: Vec<(usize, usize)> = args
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                matches!(
                    arg_classes[*i],
                    CallArgClass::FloatReg { .. } | CallArgClass::F128Reg { .. }
                )
            })
            .map(|(i, _)| {
                let reg_idx = match arg_classes[i] {
                    CallArgClass::FloatReg { reg_idx } | CallArgClass::F128Reg { reg_idx } => {
                        reg_idx
                    }
                    _ => 0,
                };
                (i, reg_idx)
            })
            .collect();

        let f128_var_count: usize = fp_reg_assignments
            .iter()
            .filter(|&&(arg_i, _)| {
                matches!(arg_classes[arg_i], CallArgClass::F128Reg { .. })
                    && matches!(&args[arg_i], Operand::Value(_))
            })
            .count();
        let f128_temp_space_aligned = (f128_var_count * 16 + 15) & !15;
        if f128_temp_space_aligned > 0 {
            self.emit_sub_sp(f128_temp_space_aligned as i64);
        }

        let extra_sp_adj = f128_temp_space_aligned as i64;
        let f128_temp_slots = self.emit_call_f128_var_args(
            args,
            arg_classes,
            arg_types,
            &fp_reg_assignments,
            slot_adjust,
            extra_sp_adj,
            needs_adjusted_load,
        );

        self.emit_call_f128_const_args(args, arg_classes, &fp_reg_assignments);

        for &(reg_i, temp_off) in &f128_temp_slots {
            self.state
                .emit_fmt(format_args!("    ldr q{}, [sp, #{}]", reg_i, temp_off));
        }
        if f128_temp_space_aligned > 0 {
            self.emit_add_sp(f128_temp_space_aligned as i64);
        }

        for &(arg_i, reg_i) in &fp_reg_assignments {
            if matches!(arg_classes[arg_i], CallArgClass::F128Reg { .. }) {
                continue;
            }
            let arg_ty = if arg_i < arg_types.len() {
                Some(arg_types[arg_i])
            } else {
                None
            };
            if self.emit_fp_arg_direct(
                &args[arg_i],
                arg_ty,
                reg_i,
                slot_adjust,
                needs_adjusted_load,
            ) {
                continue;
            }
            self.emit_load_arg_to_reg(&args[arg_i], "x0", slot_adjust, 0, needs_adjusted_load);
            if arg_ty == Some(IrType::F32) || arg_ty == Some(IrType::U16) {
                self.state.emit_fmt(format_args!("    fmov s{}, w0", reg_i));
            } else {
                self.state.emit_fmt(format_args!("    fmov d{}, x0", reg_i));
            }
        }
    }

    /// Stage an `f32`/`f64` register argument straight into `d{reg}`/`s{reg}`
    /// when its source allows: an FP home (`fmov d0, d16`), a general home
    /// (`fmov d0, x5`), a frame slot (`ldr d0, [sp, #off]`) or +0.0
    /// (`movi d0, #0`).  The generic path bounced every FP argument
    /// through x0 (`ldr x0, [sp, #16]; fmov d0, x0`, `fmov x0, d17; fmov
    /// d0, x0`).  No FP home is ever v0-v7 and x0 is not touched, so the
    /// order of the FP argument writes cannot clobber a later source (the
    /// GP arguments sit in their temporaries meanwhile).  `false` leaves
    /// the argument to the generic path (constants, `_Float16`).
    fn emit_fp_arg_direct(
        &mut self,
        arg: &Operand,
        arg_ty: Option<IrType>,
        reg: usize,
        slot_adjust: i64,
        needs_adjusted_load: bool,
    ) -> bool {
        let single = match arg_ty {
            Some(IrType::F32) => true,
            Some(IrType::F64) => false,
            _ => return false,
        };
        let fp = if single { 's' } else { 'd' };
        match arg {
            Operand::Value(v) if !self.state.is_alloca(v.0) => {
                if let Some(&home) = self.reg_assignments.get(&v.0) {
                    if is_arm_fp_phys(home) {
                        self.state
                            .emit_fmt(format_args!("    fmov {fp}{reg}, {fp}{}", home.0 - 24));
                    } else {
                        let gpr = if single {
                            callee_saved_name_32(home)
                        } else {
                            callee_saved_name(home)
                        };
                        self.state
                            .emit_fmt(format_args!("    fmov {fp}{reg}, {gpr}"));
                    }
                    return true;
                }
                let Some(slot) = self.state.get_slot(v.0) else {
                    return false;
                };
                let offset = if needs_adjusted_load {
                    slot.0 + slot_adjust
                } else {
                    slot.0
                };
                self.emit_load_from_sp(&format!("{fp}{reg}"), offset, "ldr");
                true
            }
            Operand::Const(IrConst::F64(c)) if !single && c.to_bits() == 0 => {
                self.state.emit_fmt(format_args!("    movi d{reg}, #0"));
                true
            }
            Operand::Const(IrConst::F32(c)) if single && c.to_bits() == 0 => {
                self.state.emit_fmt(format_args!("    movi d{reg}, #0"));
                true
            }
            _ => false,
        }
    }

    /// Convert F128 variable args to full-precision f128, saving to temp stack.
    pub(super) fn emit_call_f128_var_args(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        arg_types: &[IrType],
        fp_reg_assignments: &[(usize, usize)],
        slot_adjust: i64,
        extra_sp_adj: i64,
        needs_adjusted_load: bool,
    ) -> Vec<(usize, usize)> {
        let mut f128_temp_idx = 0usize;
        let mut f128_temp_slots: Vec<(usize, usize)> = Vec::new();
        for &(arg_i, reg_i) in fp_reg_assignments {
            if !matches!(arg_classes[arg_i], CallArgClass::F128Reg { .. }) {
                continue;
            }
            if let Operand::Value(v) = &args[arg_i] {
                let temp_off = f128_temp_idx * 16;
                let mut loaded_full =
                    self.try_load_f128_full_precision(v.0, slot_adjust + extra_sp_adj, temp_off);

                // _Float128 lowered to the IrType::U128 carrier carries 16
                // REAL bytes in its own slot even though no f128 source
                // tracking vouches for it (U128 loads/stores do not feed
                // the tracker). Load directly instead of taking the
                // __extenddftf2 fallback, which would fabricate the value
                // from the low qword reinterpreted as a double.
                if !loaded_full && arg_i < arg_types.len() && arg_types[arg_i] == IrType::U128 {
                    if let Some(slot) = self.state.get_slot(v.0) {
                        let adj = slot.0 + slot_adjust + extra_sp_adj;
                        self.emit_load_from_sp("q0", adj, "ldr");
                        self.state
                            .emit_fmt(format_args!("    str q0, [sp, #{}]", temp_off));
                        loaded_full = true;
                    }
                }

                if !loaded_full {
                    self.emit_load_arg_to_reg(
                        &args[arg_i],
                        "x0",
                        slot_adjust,
                        extra_sp_adj,
                        needs_adjusted_load || extra_sp_adj > 0,
                    );
                    self.state.emit("    fmov d0, x0");
                    self.state.emit("    stp x9, x10, [sp, #-16]!");
                    self.state.emit("    bl __extenddftf2");
                    self.state.emit("    ldp x9, x10, [sp], #16");
                    self.state
                        .emit_fmt(format_args!("    str q0, [sp, #{}]", temp_off));
                }

                f128_temp_slots.push((reg_i, temp_off));
                f128_temp_idx += 1;
            }
        }
        f128_temp_slots
    }

    /// Try to load a full-precision f128 value via f128 tracking. Returns true if successful.
    pub(super) fn try_load_f128_full_precision(
        &mut self,
        value_id: u32,
        adjusted_slot_base: i64,
        temp_off: usize,
    ) -> bool {
        if let Some((src_id, offset, is_indirect)) = self.state.get_f128_source(value_id) {
            if !is_indirect {
                if let Some(src_slot) = self.state.get_slot(src_id) {
                    let adj = src_slot.0 + offset + adjusted_slot_base;
                    self.emit_load_from_sp("q0", adj, "ldr");
                    self.state
                        .emit_fmt(format_args!("    str q0, [sp, #{}]", temp_off));
                    return true;
                }
            } else if let Some(src_slot) = self.state.get_slot(src_id) {
                let adj = src_slot.0 + adjusted_slot_base;
                self.emit_load_from_sp("x17", adj, "ldr");
                if offset != 0 {
                    if offset > 0 && offset <= 4095 {
                        self.state
                            .emit_fmt(format_args!("    add x17, x17, #{}", offset));
                    } else {
                        self.load_large_imm("x16", offset);
                        self.state.emit("    add x17, x17, x16");
                    }
                }
                self.state.emit("    ldr q0, [x17]");
                self.state
                    .emit_fmt(format_args!("    str q0, [sp, #{}]", temp_off));
                return true;
            }
        }
        false
    }

    /// Load F128 constants directly into target Q registers using full f128 bytes.
    pub(super) fn emit_call_f128_const_args(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        fp_reg_assignments: &[(usize, usize)],
    ) {
        for &(arg_i, reg_i) in fp_reg_assignments {
            if !matches!(arg_classes[arg_i], CallArgClass::F128Reg { .. }) {
                continue;
            }
            if let Operand::Const(c) = &args[arg_i] {
                let bytes = match c {
                    IrConst::LongDouble(_, f128_bytes) => *f128_bytes,
                    // _Float128 lowered to the IrType::U128 carrier: the
                    // I128 constant IS the IEEE binary128 bit pattern.
                    // Stage it bit-exactly — a to_f64() here would
                    // integer-convert the pattern and fabricate a huge
                    // value out of 1.5L's bits (observed: ident(1.5F128)).
                    IrConst::I128(bits) => bits.to_le_bytes(),
                    _ => {
                        let f64_val = c.to_f64().unwrap_or(0.0);
                        crate::ir::reexports::f64_to_f128_bytes(f64_val)
                    }
                };
                let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                self.emit_load_imm64("x0", lo as i64);
                self.emit_load_imm64("x1", hi as i64);
                self.state.emit("    stp x0, x1, [sp, #-16]!");
                self.state
                    .emit_fmt(format_args!("    ldr q{}, [sp]", reg_i));
                self.state.emit("    add sp, sp, #16");
            }
        }
    }

    /// Phase 3: Move GP int args from temp regs to actual arg registers.
    /// Phase 3: move each staged scalar to the register the classifier gave
    /// it.  The register comes from the class itself: re-deriving it with a
    /// running count dropped the AAPCS64 C.8 even-register skip of a
    /// 16-byte-aligned composite, so in `f(int a, struct N n, int b)` (N
    /// with a 16-aligned member) `b` went to x3 -- which the pair load of
    /// `n` into x2/x3 then overwrote -- while every callee, LCCC's own
    /// included, read x4.
    pub(super) fn emit_call_move_temps_to_arg_regs(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
    ) {
        let staged = arg_classes
            .iter()
            .take(args.len())
            .filter_map(|class| match *class {
                CallArgClass::IntReg { reg_idx } => Some(reg_idx),
                _ => None,
            })
            .take(ARM_TMP_REGS.len());
        for (gp_tmp_idx, reg_idx) in staged.enumerate() {
            if let Some(arg_reg) = ARM_ARG_REGS.get(reg_idx) {
                self.state.emit_fmt(format_args!(
                    "    mov {}, {}",
                    arg_reg, ARM_TMP_REGS[gp_tmp_idx]
                ));
            }
        }
    }

    /// Phase 3b: Load i128 register pair args into paired arg registers.
    pub(super) fn emit_call_i128_reg_args(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        slot_adjust: i64,
        needs_adjusted_load: bool,
    ) {
        for (i, arg) in args.iter().enumerate() {
            if let CallArgClass::I128RegPair { base_reg_idx } = arg_classes[i] {
                match arg {
                    Operand::Value(v) => {
                        if let Some(slot) = self.state.get_slot(v.0) {
                            let adj = if needs_adjusted_load {
                                slot.0 + slot_adjust
                            } else {
                                slot.0
                            };
                            if self.state.is_alloca(v.0) {
                                self.emit_alloca_addr(ARM_ARG_REGS[base_reg_idx], v.0, adj);
                                self.state.emit_fmt(format_args!(
                                    "    mov {}, #0",
                                    ARM_ARG_REGS[base_reg_idx + 1]
                                ));
                            } else {
                                self.emit_load_from_sp(ARM_ARG_REGS[base_reg_idx], adj, "ldr");
                                self.emit_load_from_sp(
                                    ARM_ARG_REGS[base_reg_idx + 1],
                                    adj + 8,
                                    "ldr",
                                );
                            }
                        }
                    }
                    Operand::Const(c) => {
                        if let IrConst::I128(v) = c {
                            self.emit_load_imm64(ARM_ARG_REGS[base_reg_idx], *v as u64 as i64);
                            self.emit_load_imm64(
                                ARM_ARG_REGS[base_reg_idx + 1],
                                (*v >> 64) as u64 as i64,
                            );
                        } else {
                            self.operand_to_x0(arg);
                            if base_reg_idx != 0 {
                                self.state.emit_fmt(format_args!(
                                    "    mov {}, x0",
                                    ARM_ARG_REGS[base_reg_idx]
                                ));
                            }
                            self.state.emit_fmt(format_args!(
                                "    mov {}, #0",
                                ARM_ARG_REGS[base_reg_idx + 1]
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Phase 3c: Load struct-by-value register args. Loads pointer into x17,
    /// then reads struct data from [x17] into arg regs.
    pub(super) fn emit_call_struct_byval_reg_args(
        &mut self,
        args: &[Operand],
        arg_classes: &[CallArgClass],
        slot_adjust: i64,
        needs_adjusted_load: bool,
    ) {
        for (i, arg) in args.iter().enumerate() {
            if let CallArgClass::StructByValReg { base_reg_idx, size } = arg_classes[i] {
                let regs_needed = if size <= 8 { 1 } else { 2 };
                self.emit_load_arg_to_reg(arg, "x17", slot_adjust, 0, needs_adjusted_load);
                self.state.emit_fmt(format_args!(
                    "    ldr {}, [x17]",
                    ARM_ARG_REGS[base_reg_idx]
                ));
                if regs_needed > 1 {
                    self.state.emit_fmt(format_args!(
                        "    ldr {}, [x17, #8]",
                        ARM_ARG_REGS[base_reg_idx + 1]
                    ));
                }
            }
        }
    }

    /// Resolve param alloca to (slot, type) for parameter `i`.
    /// Store `reg` into a parameter alloca home slot: over-aligned (>16)
    /// allocas have a padded slot and every reader resolves the EFFECTIVE
    /// align_up'd address — the capture must target it too or the incoming
    /// value desyncs from its readers by the alignment pad. `over_aligned`
    /// reports whether x11 currently holds that effective base (computed
    /// once per parameter in the capture loops); `instr` is the store
    /// mnemonic (str/strb/strh, or str qN for the 16-byte F128 form).
    pub(super) fn emit_param_home_store_impl(
        &mut self,
        over_aligned: bool,
        instr: &str,
        reg: &str,
        slot: StackSlot,
        off: i64,
    ) {
        if over_aligned {
            if off == 0 {
                self.state
                    .emit_fmt(format_args!("    {} {}, [x11]", instr, reg));
            } else if (0..=4095).contains(&off) {
                self.state
                    .emit_fmt(format_args!("    {} {}, [x11, #{}]", instr, reg, off));
            } else {
                self.load_large_imm("x17", off);
                self.state.emit("    add x17, x11, x17");
                self.state
                    .emit_fmt(format_args!("    {} {}, [x17]", instr, reg));
            }
        } else {
            self.emit_store_to_sp(reg, slot.0 + off, instr);
        }
    }

    pub(super) fn resolve_param_slot(
        &self,
        param_homes: &ParamAllocaIndex,
        i: usize,
    ) -> Option<(StackSlot, IrType, Value)> {
        let (dest, ty) = param_homes.get(i)?;
        let slot = self.state.get_slot(dest.0)?;
        Some((slot, ty, dest))
    }

    /// Save variadic function registers to save areas.
    pub(super) fn emit_save_variadic_regs(&mut self) {
        let gp_base = self.va_gp_save_offset;
        for i in (0..8).step_by(2) {
            let offset = gp_base + (i as i64) * 8;
            self.emit_stp_to_sp(&format!("x{}", i), &format!("x{}", i + 1), offset);
        }
        if !self.general_regs_only {
            let fp_base = self.va_fp_save_offset;
            for i in (0..8).step_by(2) {
                let offset = fp_base + (i as i64) * 16;
                self.emit_stp_to_sp(&format!("q{}", i), &format!("q{}", i + 1), offset);
            }
        }
    }

    /// Phase 1: Store GP register params to alloca slots.
    pub(super) fn emit_store_gp_params(
        &mut self,
        func: &IrFunction,
        param_homes: &ParamAllocaIndex,
        param_classes: &[ParamClass],
    ) {
        // AArch64 ABI: when a function uses sret, the hidden pointer comes in x8
        // (not x0). All other GP register params shift down by one so that the
        // first real argument is in x0 instead of x1.
        let sret_shift = if self.state.uses_sret { 1usize } else { 0 };

        for (i, _) in func.params.iter().enumerate() {
            let class = param_classes[i];
            if !class.uses_gp_reg() {
                continue;
            }

            let (slot, ty, dest_val) = match self.resolve_param_slot(param_homes, i) {
                Some(v) => v,
                None => continue,
            };
            // Over-aligned (>16) param allocas: the slot is padded and
            // every reader resolves the EFFECTIVE align_up'd address; the
            // capture must target it too or the incoming value desyncs
            // from its readers by the alignment pad. x11 holds the
            // effective base for the whole arm (x9/x10 are the per-arm
            // staging registers).
            let over_aligned = self
                .state
                .alloca_over_align(dest_val.0)
                .filter(|&a| a > 16)
                .is_some();
            if over_aligned {
                self.emit_alloca_addr("x11", dest_val.0, slot.0);
            }

            match class {
                ParamClass::IntReg { reg_idx } => {
                    if sret_shift > 0 && reg_idx == 0 && i == 0 {
                        // sret pointer: comes in x8 on AArch64
                        self.emit_param_home_store_impl(over_aligned, "str", "x8", slot, 0);
                    } else {
                        let actual_idx = if reg_idx >= sret_shift {
                            reg_idx - sret_shift
                        } else {
                            reg_idx
                        };
                        let store_instr = Self::str_for_type(ty);
                        let reg = Self::reg_for_type(ARM_ARG_REGS[actual_idx], ty);
                        self.emit_param_home_store_impl(over_aligned, store_instr, reg, slot, 0);
                    }
                }
                ParamClass::I128RegPair { base_reg_idx } => {
                    let actual_idx = if base_reg_idx >= sret_shift {
                        base_reg_idx - sret_shift
                    } else {
                        base_reg_idx
                    };
                    self.emit_param_home_store_impl(
                        over_aligned,
                        "str",
                        ARM_ARG_REGS[actual_idx],
                        slot,
                        0,
                    );
                    self.emit_param_home_store_impl(
                        over_aligned,
                        "str",
                        ARM_ARG_REGS[actual_idx + 1],
                        slot,
                        8,
                    );
                }
                ParamClass::StructByValReg { base_reg_idx, size } => {
                    let actual_idx = if base_reg_idx >= sret_shift {
                        base_reg_idx - sret_shift
                    } else {
                        base_reg_idx
                    };
                    self.emit_param_home_store_impl(
                        over_aligned,
                        "str",
                        ARM_ARG_REGS[actual_idx],
                        slot,
                        0,
                    );
                    if size > 8 {
                        self.emit_param_home_store_impl(
                            over_aligned,
                            "str",
                            ARM_ARG_REGS[actual_idx + 1],
                            slot,
                            8,
                        );
                    }
                }
                ParamClass::LargeStructByRefReg { reg_idx, size } => {
                    let actual_idx = if reg_idx >= sret_shift {
                        reg_idx - sret_shift
                    } else {
                        reg_idx
                    };
                    let src_reg = ARM_ARG_REGS[actual_idx];
                    let n_dwords = size.div_ceil(8);
                    for qi in 0..n_dwords {
                        let src_off = (qi * 8) as i64;
                        self.emit_load_from_reg("x9", src_reg, src_off, "ldr");
                        self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, src_off);
                    }
                }
                _ => {}
            }
        }
    }

    /// Phase 2: Store FP register params to alloca slots.
    /// Store the FP-register params (`FloatReg`, and `F128FpReg` long
    /// doubles) into their homes.
    ///
    /// Uses x9/w9 as scratch instead of x0/w0 to avoid clobbering GP argument
    /// registers (x0-x7) that may not have been spilled yet (e.g. when mem2reg
    /// promoted their allocas and emit_param_ref will read them later).  A
    /// long double goes from its q-register to its 16-byte home, which is its
    /// full-precision source (`track_f128_self`); nothing reads an f64
    /// approximation of it, so no `__trunctfdf2` call (and no save area to
    /// protect v0-v7 from that call) is needed.
    pub(super) fn emit_store_fp_params(
        &mut self,
        func: &IrFunction,
        param_homes: &ParamAllocaIndex,
        param_classes: &[ParamClass],
    ) {
        for (i, _) in func.params.iter().enumerate() {
            let (reg_idx, is_f128) = match param_classes[i] {
                ParamClass::FloatReg { reg_idx } => (reg_idx, false),
                ParamClass::F128FpReg { reg_idx } => (reg_idx, true),
                _ => continue,
            };
            let (slot, ty, dest_val) = match self.resolve_param_slot(param_homes, i) {
                Some(v) => v,
                None => continue,
            };
            let over_aligned = self
                .state
                .alloca_over_align(dest_val.0)
                .filter(|&a| a > 16)
                .is_some();
            if over_aligned {
                self.emit_alloca_addr("x11", dest_val.0, slot.0);
            }
            if is_f128 {
                let q = format!("q{}", reg_idx);
                self.emit_param_home_store_impl(over_aligned, "str", &q, slot, 0);
                self.state.track_f128_self(dest_val.0);
                continue;
            }
            if ty == IrType::U16 {
                self.state
                    .emit_fmt(format_args!("    fmov w9, s{}", reg_idx));
                self.state.emit("    and w9, w9, #0xffff");
            } else if ty == IrType::F32 {
                self.state
                    .emit_fmt(format_args!("    fmov w9, s{}", reg_idx));
            } else {
                self.state
                    .emit_fmt(format_args!("    fmov x9, d{}", reg_idx));
            }
            self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 0);
        }
    }

    /// Phase 3: Store stack-passed params to alloca slots.
    /// Uses x9/w9 as scratch instead of x0/w0 to avoid clobbering GP argument
    /// registers (x0-x7) that may not have been spilled yet (e.g. when mem2reg
    /// promoted their allocas and emit_param_ref will read them later).
    pub(super) fn emit_store_stack_params(
        &mut self,
        func: &IrFunction,
        param_homes: &ParamAllocaIndex,
        param_classes: &[ParamClass],
    ) {
        let frame_size = self.incoming_stack_base();
        for (i, _) in func.params.iter().enumerate() {
            let class = param_classes[i];
            if !class.is_stack() {
                continue;
            }

            let (slot, ty, dest_val) = match self.resolve_param_slot(param_homes, i) {
                Some(v) => v,
                None => continue,
            };
            let over_aligned = self
                .state
                .alloca_over_align(dest_val.0)
                .filter(|&a| a > 16)
                .is_some();
            if over_aligned {
                self.emit_alloca_addr("x11", dest_val.0, slot.0);
            }

            match class {
                ParamClass::StructStack { offset, size }
                | ParamClass::LargeStructStack { offset, size } => {
                    let caller_offset = frame_size + offset;
                    for qi in 0..size.div_ceil(8) {
                        let off = qi as i64 * 8;
                        self.emit_load_from_sp("x9", caller_offset + off, "ldr");
                        self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, off);
                    }
                }
                ParamClass::F128Stack { offset } => {
                    let caller_offset = frame_size + offset;
                    self.emit_load_from_sp("x9", caller_offset, "ldr");
                    self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 0);
                    self.emit_load_from_sp("x9", caller_offset + 8, "ldr");
                    self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 8);
                    self.state.track_f128_self(dest_val.0);
                }
                ParamClass::I128Stack { offset } => {
                    let caller_offset = frame_size + offset;
                    self.emit_load_from_sp("x9", caller_offset, "ldr");
                    self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 0);
                    self.emit_load_from_sp("x9", caller_offset + 8, "ldr");
                    self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 8);
                }
                ParamClass::StackScalar { offset } => {
                    let caller_offset = frame_size + offset;
                    // Load from caller stack with extending load, then store
                    // full 64 bits so the slot is valid for any later ldr.
                    // Use x9/w9 to avoid clobbering GP argument registers.
                    let load_instr = self.load_instr_for_type_impl(ty);
                    let (arm_load, dest_reg) = Self::arm_parse_load_to_reg(load_instr, "x9", "w9");
                    self.emit_load_from_sp(dest_reg, caller_offset, arm_load);
                    self.emit_param_home_store_impl(over_aligned, "str", "x9", slot, 0);
                }
                ParamClass::LargeStructByRefStack { offset, size } => {
                    let caller_offset = frame_size + offset;
                    self.emit_load_from_sp("x9", caller_offset, "ldr");
                    for qi in 0..size.div_ceil(8) {
                        let off = (qi * 8) as i64;
                        self.emit_load_from_reg("x10", "x9", off, "ldr");
                        self.emit_param_home_store_impl(over_aligned, "str", "x10", slot, off);
                    }
                }
                _ => {}
            }
        }
    }
}

pub(super) const ARM_ARG_REGS: [&str; 8] = ["x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7"];
const ARM_TMP_REGS: [&str; 8] = ["x9", "x10", "x11", "x12", "x13", "x14", "x15", "x16"];

impl ArchCodegen for ArmCodegen {
    fn debug_frame_home(&self, slot: crate::backend::state::StackSlot) -> Option<(u8, i64)> {
        // Ordinary AAPCS64 frames keep x29 == the body's sp, and stack slots
        // are offsets from that sp.  The frameless/conditional-increment leaf
        // plans deliberately never establish x29, so they have no proven home.
        (!self.frameless_leaf && !self.conditional_increment_leaf).then_some((29, slot.0))
    }

    /// Provenance markers for user inline-asm bodies: `#APP`/`#NO_APP`.
    /// `#` starts a comment in this target's GAS syntax, so the markers are
    /// invisible to the assembler, to objdump, and to this backend's text
    /// peephole alike; downstream scanners (the -mno-sse /
    /// -mgeneral-regs-only SIMD guard) use them to exempt user-authored
    /// text from the compiler-generated code policy.
    fn asm_block_markers(&self) -> Option<(&'static str, &'static str)> {
        Some(super::asm_emitter::USER_ASM_MARKERS)
    }

    fn is_value_reg_assigned(&self, vid: u32) -> bool {
        self.reg_assignments.contains_key(&vid)
    }

    fn emit_acc_save(&mut self) -> i64 {
        // AArch64 has no push. The pre-indexed store is a single instruction
        // that both lowers sp and stores x0, and it does not touch the flags,
        // so a pending fused-Cmp handshake survives. 16 bytes keeps sp 16-byte
        // aligned as AAPCS64 requires.
        //
        // NOTE: this moves sp by 16, so the caller bumps `out.rsp_frame_size`
        // for the duration. Slot references only need to honour that field
        // when they are sp-based (`emit_load_from_sp` / `emit_store_to_sp` /
        // `emit_alloca_addr`); frames that address through x29 (dynamic
        // alloca) or the x19 frame base are unaffected by a push, exactly as
        // the x86 RBP-frame case is.
        self.state.emit("    str x0, [sp, #-16]!");
        // Without a frame record the CFA is sp-relative, so the push moves
        // it; with one it is x29-relative and the push is invisible to the
        // unwinder.
        if self.frameless_leaf && self.state.emit_cfi {
            self.state.emit("    .cfi_adjust_cfa_offset 16");
        }
        16
    }

    fn emit_acc_restore(&mut self) {
        self.state.emit("    ldr x0, [sp], #16");
        if self.frameless_leaf && self.state.emit_cfi {
            self.state.emit("    .cfi_adjust_cfa_offset -16");
        }
    }

    fn fp_contract(&self) -> crate::common::fp_contract::FpContract {
        self.fp_contract
    }

    fn supports_fused_float_mul_add(&self) -> bool {
        // AArch64 fmadd is a contraction (single rounding); same contract
        // gate as x86's vfmadd231 fusion.
        self.fp_contract == FpContract::Fast
    }
    fn supports_shifted_logical(&self) -> bool {
        true
    }
    fn supports_indexed_addr(&self) -> bool {
        true
    }

    fn const_offset_fold_reg_base_ok(&self, base: &Value) -> bool {
        if self.state.ra_config.no_folded_index_liveness {
            return false;
        }
        self.reg_assignments
            .get(&base.0)
            .is_some_and(|&phys| arm_const_fold_base_reg(phys))
    }

    /// AArch64 mirror of `indexed_addr` + the `emit_load/store_indexed`
    /// `disp == 0` gate, consulted by `can_indexed_addr_fold` before the
    /// GEP's emission is skipped and its offset chain declared dead.
    ///
    /// AArch64 addressing has no `base + index<<scale + imm` form, so a
    /// peeled PF-06 displacement forces the wrapper to refuse (folding
    /// anyway would DROP the displacement — a miscompile), and there is no
    /// frame-anchored form: a slot-homed alloca base must refuse too.  The
    /// shared predicate accepts alloca-Direct bases on every backend, so
    /// without this override a slot-based `a[i]` loop would skip its offset
    /// producers and the rematerialise fallback would reload them after
    /// their homes expired (the i686 20080122-1 / local-i64-loop class).
    /// The shift must be zero or the access-width scale. Both address
    /// registers must be GPR homes with known index width; staging goes through
    /// x0/d0/s0, which no GPR home can alias, so stores add no constraint.
    fn indexed_fold_ok(&self, info: &crate::backend::generation::IndexedGepInfo) -> bool {
        if info.disp != 0 || info.shift > 3 || !self.indexed_index_type_ok(&info.index) {
            return false;
        }
        // Type mirror of the indexed emitters: every arm below moves its
        // type width-exactly. D64 rides the 64-bit `ldr`/`str` arms; D32
        // rides the w-view arms exactly like U32 (a 32-bit carrier is a
        // 32-bit carrier — moves never interpret the bits; D32 is never
        // FP-homed, so no FP arm can mis-claim it). F128 and wide ints
        // are map-excluded upstream (`is_foldable_mem_ty`) and refused
        // here too, so the decider stays honest if that guarantee ever
        // widens.
        let types_ok = info.access_tys.iter().all(|t| {
            matches!(
                t,
                IrType::F64
                    | IrType::F32
                    | IrType::D64
                    | IrType::D32
                    | IrType::I8
                    | IrType::U8
                    | IrType::I16
                    | IrType::U16
                    | IrType::I32
                    | IrType::U32
                    | IrType::I64
                    | IrType::U64
                    | IrType::Ptr
            )
        });
        if !types_ok {
            return false;
        }
        if !info
            .access_tys
            .iter()
            .all(|ty| Self::indexed_shift_ok(*ty, info.shift))
        {
            return false;
        }
        if self
            .get_phys_reg_for_value(info.index.0)
            .is_none_or(is_arm_fp_phys)
        {
            return false;
        }
        self.get_phys_reg_for_value(info.base.0)
            .is_some_and(|r| !is_arm_fp_phys(r))
    }
    fn supports_fused_fp_cmp_branch(&self) -> bool {
        true
    }
    fn supports_fused_bit_test_branch(&self) -> bool {
        // `tst`/`lsr; tst` + `b.cond` instead of materializing the 0/1 test
        // and branching on it with `cbnz` (same kill switch as x86).
        std::env::var_os("CCC_NO_BT_BRANCH_FUSION").is_none()
    }
    fn supports_fused_bit_test_cmp(&self) -> bool {
        std::env::var_os("CCC_NO_BT_FLAG_FUSION").is_none()
    }
    /// A condition already in its GP home is tested in place, one move less
    /// than `mov x0, xN; cbnz x0`. A 32-bit-or-narrower condition is tested
    /// through its W view (`cond_is_w_view`): an `int` result or argument
    /// may carry an unspecified upper half.
    fn emit_cond_branch_blocks(
        &mut self,
        cond: &Operand,
        true_block: BlockId,
        false_block: BlockId,
    ) {
        let w_view = self.cond_is_w_view(cond);
        if let Some(reg) = self.operand_reg(cond).filter(|r| !is_arm_fp_phys(*r)) {
            let name = if w_view {
                callee_saved_name_32(reg)
            } else {
                callee_saved_name(reg)
            };
            self.state
                .emit_fmt(format_args!("    cbnz {}, {}", name, true_block.as_label()));
        } else {
            self.emit_load_operand(cond);
            if w_view {
                self.state
                    .emit_fmt(format_args!("    cbnz w0, {}", true_block.as_label()));
            } else {
                self.emit_branch_nonzero(&true_block.as_label());
            }
        }
        self.emit_branch_to_block(false_block);
    }
    fn supports_fused_cmp_select(&self) -> bool {
        true
    }
    fn supports_conditional_increment_select(&self) -> bool {
        true
    }
    fn emit_load_indexed(
        &mut self,
        dest: &Value,
        base: &Value,
        index: &Value,
        shift: u8,
        _disp: i64,
        ty: IrType,
    ) -> bool {
        // AArch64 has no `disp + base + index<<scale` addressing form.
        // PF-06 peels `add(iv, const)` into `disp` on the shared IR path;
        // accepting the fold here would drop that displacement (a
        // miscompile). Refuse so generate_load rematerializes the GEP.
        if _disp != 0 {
            return false;
        }
        self.emit_load_indexed_impl(dest, base, index, shift, ty)
    }
    fn emit_store_indexed(
        &mut self,
        val: &Operand,
        base: &Value,
        index: &Value,
        shift: u8,
        _disp: i64,
        ty: IrType,
    ) -> bool {
        if _disp != 0 {
            return false;
        }
        self.emit_store_indexed_impl(val, base, index, shift, ty)
    }
    fn emit_shifted_logical(
        &mut self,
        _shift_dest: &Value,
        shift_op: IrBinOp,
        shift_lhs: &Operand,
        shift_amount: &Operand,
        logical_op: IrBinOp,
        other: &Operand,
        dest: &Value,
        ty: IrType,
    ) {
        self.emit_shifted_logical_impl(
            shift_op,
            shift_lhs,
            shift_amount,
            logical_op,
            other,
            dest,
            ty,
        );
    }
    fn emit_fused_mul_add(
        &mut self,
        mul_dest: &Value,
        mul_lhs: &Operand,
        mul_rhs: &Operand,
        acc: &Operand,
        add_dest: &Value,
        ty: IrType,
    ) {
        if ty == IrType::F32 || ty == IrType::F64 {
            self.emit_fused_mul_add_impl(mul_dest, mul_lhs, mul_rhs, acc, add_dest, ty);
        } else {
            self.emit_int_fused_mul_add_impl(mul_lhs, mul_rhs, acc, add_dest, ty);
        }
    }
    fn supports_fused_int_madd_reg(&self) -> bool {
        // madd latency == mul latency on every shipping AArch64 core; the
        // fusion is strictly one fewer instruction. CCC_NO_INT_MADD restores
        // the slot-homed-only behavior for bisection.
        std::env::var_os("CCC_NO_INT_MADD").is_none()
    }

    fn supports_fused_int_mul_sub(&self) -> bool {
        // msub w0, w1, w2, w3 = w3 - w1*w2 (acc - product only).
        std::env::var_os("CCC_NO_MSUB").is_none()
    }

    fn supports_fused_float_mul_sub(&self) -> bool {
        // Same single-rounding contract as fmadd fusion; the detector is
        // additionally gated on CCC_NO_FMSUB and the accumulator-dest set.
        self.fp_contract == FpContract::Fast
    }
    fn emit_fused_mul_sub(
        &mut self,
        mul_dest: &Value,
        mul_lhs: &Operand,
        mul_rhs: &Operand,
        acc: &Operand,
        sub_dest: &Value,
        ty: IrType,
        mul_is_lhs: bool,
    ) {
        if ty == IrType::F32 || ty == IrType::F64 {
            self.emit_fused_mul_sub_impl(mul_dest, mul_lhs, mul_rhs, acc, sub_dest, ty, mul_is_lhs);
        } else {
            // Integer msub: sub_dest = acc - mul_lhs*mul_rhs. The detector
            // only records integer Subs with the mul on the RHS (levkropp
            // 9f064faa; `a*b - acc` has no msub form).
            debug_assert!(!mul_is_lhs, "integer msub requires acc - product");
            self.emit_int_fused_mul_sub_impl(mul_lhs, mul_rhs, acc, sub_dest, ty);
        }
    }
    fn emit_fused_fma(
        &mut self,
        mul_lhs: &Operand,
        mul_rhs: &Operand,
        acc: &Operand,
        dest: &Value,
        ty: IrType,
        negate_product: bool,
        negate_addend: bool,
    ) {
        debug_assert!(matches!(ty, IrType::F32 | IrType::F64));
        debug_assert!(negate_product || negate_addend);
        self.emit_fused_fma_signed_impl(
            mul_lhs,
            mul_rhs,
            acc,
            dest,
            ty,
            negate_product,
            negate_addend,
        );
    }
    fn state(&mut self) -> &mut CodegenState {
        &mut self.state
    }
    fn state_ref(&self) -> &CodegenState {
        &self.state
    }

    fn get_phys_reg_for_value(&self, val_id: u32) -> Option<PhysReg> {
        self.reg_assignments.get(&val_id).copied()
    }

    fn emit_reg_to_reg_move(&mut self, src: PhysReg, dest: PhysReg) {
        let s_name = callee_saved_name(src);
        let d_name = callee_saved_name(dest);
        self.state
            .emit_fmt(format_args!("    mov {}, {}", d_name, s_name));
    }

    fn emit_acc_to_phys_reg(&mut self, dest: PhysReg) {
        let d_name = callee_saved_name(dest);
        self.state.emit_fmt(format_args!("    mov {}, x0", d_name));
    }

    fn jump_mnemonic(&self) -> &'static str {
        "b"
    }
    fn trap_instruction(&self) -> &'static str {
        "brk #0"
    }

    fn peephole_for_metric(&self, text: String) -> String {
        crate::backend::arm::codegen::peephole::peephole_optimize(text)
    }

    /// Dual-layout metric pair: the metric peephole is a free `text -> text`
    /// function, so both candidates can be evaluated concurrently by the shared
    /// scheduler (policy, counters and instrument labels live there).
    fn peephole_pair_for_metric(&self, first: String, second: String) -> (String, String) {
        crate::backend::metric_pair::run_metric_pair(
            "arm64",
            first,
            second,
            crate::backend::arm::codegen::peephole::peephole_optimize,
        )
    }

    /// Branch to `label` when the accumulator (x0) is non-zero.
    ///
    /// This is the AArch64 analogue of the x86 `test` + `jcc` fusion: a single
    /// `cbnz` instead of the former `cbz .Lskip; b label; .Lskip` triple.  The
    /// compare-and-branch forms reach the same ±1 MB window as `b.cond`, so the
    /// direct form is what the assembler would have produced after relaxation
    /// anyway, without the two extra instructions and the extra taken branch.
    /// Any three-instruction survivors of this shape (from other emitters) are
    /// still folded by `peephole::fuse_branch_over_branch`, which recognises
    /// `cbz`/`cbnz`/`tbz`/`tbnz` heads as well as `b.cc` heads.
    fn emit_branch_nonzero(&mut self, label: &str) {
        self.state.emit_fmt(format_args!("    cbnz x0, {}", label));
    }

    fn emit_jump_indirect(&mut self) {
        self.state.emit("    br x0");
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

    fn supports_switch_tree(&self, ty: IrType) -> bool {
        matches!(
            ty,
            IrType::I32 | IrType::U32 | IrType::I64 | IrType::U64 | IrType::Ptr
        )
    }

    fn emit_switch_tree_below(&mut self, pivot: i64, label: &str, ty: IrType) {
        let word = matches!(ty, IrType::I32 | IrType::U32);
        let (acc, scratch, value) = if word {
            ("w0", "w1", i64::from(pivot as i32))
        } else {
            ("x0", "x1", pivot)
        };
        self.emit_cmp_imm_or_reg(acc, scratch, value);
        // Inverted over an unconditional branch, like every switch compare
        // here (reach); the peephole fuses the pair into `b.lt`/`b.lo`.
        let unsigned = ty.is_unsigned() || ty == IrType::Ptr;
        let skip = self.state.fresh_label("skip");
        let cond = if unsigned { "hs" } else { "ge" };
        self.state.emit_fmt(format_args!("    b.{cond} {skip}"));
        self.state.emit_fmt(format_args!("    b {label}"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_tree_below_or_eq(&mut self, pivot: i64, below: &str, equal: &str, ty: IrType) {
        // One `cmp`, read by both branches (the flags survive them).
        self.emit_switch_tree_below(pivot, below, ty);
        let skip = self.state.fresh_label("skip");
        self.state.emit_fmt(format_args!("    b.ne {skip}"));
        self.state.emit_fmt(format_args!("    b {equal}"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_tree_range(&mut self, lo: i64, hi: i64, label: &str, ty: IrType) {
        // `lo <= x <= hi` as `(x - lo) <=u (hi - lo)` at the selector's
        // width; x1/x2 are emitter scratch outside every allocator pool.
        let word = matches!(ty, IrType::I32 | IrType::U32);
        let (acc, diff, tmp) = if word {
            ("w0", "w1", "w2")
        } else {
            ("x0", "x1", "x2")
        };
        let (lo, span) = if word {
            (
                i64::from(lo as i32),
                i64::from((hi as i32).wrapping_sub(lo as i32) as u32),
            )
        } else {
            (lo, hi.wrapping_sub(lo))
        };
        if (0..=4095).contains(&lo) {
            self.state
                .emit_fmt(format_args!("    sub {diff}, {acc}, #{lo}"));
        } else if (-4095..0).contains(&lo) {
            self.state
                .emit_fmt(format_args!("    add {diff}, {acc}, #{}", -lo));
        } else {
            self.emit_load_imm64(tmp, lo);
            self.state
                .emit_fmt(format_args!("    sub {diff}, {acc}, {tmp}"));
        }
        if (0..=4095).contains(&span) {
            self.state.emit_fmt(format_args!("    cmp {diff}, #{span}"));
        } else {
            self.emit_load_imm64(tmp, span);
            self.state.emit_fmt(format_args!("    cmp {diff}, {tmp}"));
        }
        let skip = self.state.fresh_label("skip");
        self.state.emit_fmt(format_args!("    b.hi {skip}"));
        self.state.emit_fmt(format_args!("    b {label}"));
        self.state.emit_fmt(format_args!("{skip}:"));
    }

    fn emit_switch_case_branch(&mut self, case_val: i64, label: &str, ty: IrType) {
        let use_32bit = matches!(
            ty,
            IrType::I32 | IrType::U32 | IrType::I16 | IrType::U16 | IrType::I8 | IrType::U8
        );
        // The chain only asks "equal?", so a case constant within the
        // 12-bit immediate range of `cmp` (or of `cmn`, which compares with
        // its negation) needs no register: `cmp w0, #35` where the chain used
        // to emit `movz w1, #35; cmp w0, w1` for every case (GCC 16.2 and
        // Clang 23.1.5 use the immediate forms).
        let (acc, scratch, value) = if use_32bit {
            ("w0", "w1", case_val as i32 as i64)
        } else {
            ("x0", "x1", case_val)
        };
        self.emit_cmp_imm_or_reg(acc, scratch, value);
        let skip = self.state.fresh_label("skip");
        self.state.emit_fmt(format_args!("    b.ne {}", skip));
        self.state.emit_fmt(format_args!("    b {}", label));
        self.state.emit_fmt(format_args!("{}:", skip));
    }

    fn emit_switch_jump_table(
        &mut self,
        val: &Operand,
        cases: &[(i64, BlockId)],
        default: &BlockId,
        ty: IrType,
    ) {
        use crate::backend::traits::build_jump_table;
        let (table, min_val, range) = build_jump_table(cases, default);
        let table_label = self.state.fresh_label("jt");
        let default_label = default.as_label();
        let use_32bit = matches!(
            ty,
            IrType::I32 | IrType::U32 | IrType::I16 | IrType::U16 | IrType::I8 | IrType::U8
        );
        // Narrow switch arithmetic is modulo 2^32, just like the compare
        // chain above. A w-write also gives the x0 table index a defined,
        // zero upper half without changing the unsigned range test.
        let (index, scratch) = if use_32bit {
            ("w0", "w17")
        } else {
            ("x0", "x17")
        };
        self.operand_to_x0(val);
        if min_val != 0 {
            if min_val > 0 && min_val <= 4095 {
                self.state
                    .emit_fmt(format_args!("    sub {index}, {index}, #{min_val}"));
            } else if min_val < 0 && min_val.unsigned_abs() <= 4095 {
                self.state.emit_fmt(format_args!(
                    "    add {index}, {index}, #{}",
                    min_val.unsigned_abs()
                ));
            } else {
                self.load_large_imm("x17", min_val);
                self.state
                    .emit_fmt(format_args!("    sub {index}, {index}, {scratch}"));
            }
        } else if use_32bit {
            // AAPCS64 leaves the upper half of a 32-bit argument unspecified.
            // The table address uses x0, so materialize the required zero
            // extension even when no subtraction would otherwise write w0.
            self.state.emit("    mov w0, w0");
        }
        if range <= 4095 {
            self.state
                .emit_fmt(format_args!("    cmp {index}, #{range}"));
        } else {
            self.load_large_imm("x17", range as i64);
            self.state
                .emit_fmt(format_args!("    cmp {index}, {scratch}"));
        }
        let range_skip = self.state.fresh_label("range_ok");
        self.state.emit_fmt(format_args!("    b.lo {}", range_skip));
        self.state.emit_fmt(format_args!("    b {}", default_label));
        self.state.emit_fmt(format_args!("{}:", range_skip));
        self.state
            .emit_fmt(format_args!("    adrp x17, {}", table_label));
        self.state
            .emit_fmt(format_args!("    add x17, x17, :lo12:{}", table_label));
        self.state.emit("    ldr w16, [x17, x0, lsl #2]");
        self.state.emit("    add x17, x17, w16, sxtw");
        self.state.emit("    br x17");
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

    fn ptr_directive(&self) -> PtrDirective {
        PtrDirective::Xword
    }
    fn function_type_directive(&self) -> &'static str {
        "%function"
    }

    // ---- Standard trait methods (kept inline - arch-specific) ----
    fn emit_load_operand(&mut self, op: &Operand) {
        self.operand_to_x0(op);
    }
    fn emit_store_result(&mut self, dest: &Value) {
        self.store_x0_to(dest);
    }
    fn emit_copy_value(&mut self, dest: &Value, src: &Operand) {
        let src_value = match src {
            Operand::Value(v) => Some(*v),
            _ => None,
        };
        // Vector PHIs are lowered to ordinary Copy instructions.  A scalar
        // x-register copy silently discarded the upper half of 128-bit NEON
        // accumulators, so preserve the complete value here.
        let is_vector = self.state.vector_values.contains(&dest.0)
            || src_value.is_some_and(|src| self.state.vector_values.contains(&src.0));
        if is_vector {
            // Prefer NEON register assignments over stack slots: a loop-carried
            // vector accumulator must stay in a q register across the backedge
            // to avoid a str/ldr round-trip per iteration.
            let dest_phys = self
                .get_phys_reg_for_value(dest.0)
                .filter(|r| is_arm_fp_phys(*r));
            let src_phys = src_value
                .and_then(|v| self.get_phys_reg_for_value(v.0))
                .filter(|r| is_arm_fp_phys(*r));
            match (dest_phys, src_phys) {
                (Some(d), Some(s)) => {
                    if d != s {
                        self.state.emit_fmt(format_args!(
                            "    mov {}.16b, {}.16b",
                            arm_vector_name(d),
                            arm_vector_name(s)
                        ));
                    }
                }
                (Some(d), None) => {
                    let d_q = format!("q{}", d.0 - 24);
                    match src_value {
                        Some(src) => {
                            if let Some(slot) = self.state.get_slot(src.0) {
                                self.emit_load_from_sp(&d_q, slot.0, "ldr");
                            }
                        }
                        None => {
                            let d_name = arm_vector_name(d);
                            self.state.emit_fmt(format_args!(
                                "    eor {0}.16b, {0}.16b, {0}.16b",
                                d_name
                            ));
                        }
                    }
                }
                (None, Some(s)) => {
                    if let Some(slot) = self.state.get_slot(dest.0) {
                        let s_q = format!("q{}", s.0 - 24);
                        self.emit_store_to_sp(&s_q, slot.0, "str");
                    }
                }
                (None, None) => {
                    if let Some(src) = src_value {
                        if let Some(slot) = self.state.get_slot(src.0) {
                            self.emit_load_from_sp("q0", slot.0, "ldr");
                        }
                    } else {
                        self.state.emit("    eor v0.16b, v0.16b, v0.16b");
                    }
                    if let Some(slot) = self.state.get_slot(dest.0) {
                        self.emit_store_to_sp("q0", slot.0, "str");
                    }
                }
            }
            self.state.reg_cache.invalidate_acc();
            return;
        }
        let is_promoted = self.loop_promoted_f64_values.iter().any(|v| v.0 == dest.0)
            || src_value
                .is_some_and(|src| self.loop_promoted_f64_values.iter().any(|v| v.0 == src.0));
        if is_promoted {
            // When FP phi coalescing gave src and dest the same register the
            // copy is a no-op — skip the d0 round-trip (fmov d0, dN; fmov dN, d0).
            let dest_fp = self
                .get_phys_reg_for_value(dest.0)
                .filter(|r| is_arm_fp_phys(*r));
            let src_fp = src_value
                .and_then(|v| self.get_phys_reg_for_value(v.0))
                .filter(|r| is_arm_fp_phys(*r));
            if let (Some(d), Some(s)) = (dest_fp, src_fp) {
                if d != s {
                    self.state.emit_fmt(format_args!(
                        "    fmov {}, {}",
                        arm_fp_name(d, IrType::F64),
                        arm_fp_name(s, IrType::F64)
                    ));
                    self.state.reg_cache.invalidate_acc();
                }
                return;
            }
            // Register-held src, stack-homed dest: store the FP register
            // straight to the slot — no d0/x0 round-trip.
            if let (None, Some(s)) = (dest_fp, src_fp) {
                if !self.state.is_alloca(dest.0) {
                    if let Some(slot) = self.state.get_slot(dest.0) {
                        self.emit_store_to_sp(&arm_fp_name(s, IrType::F64), slot.0, "str");
                        self.state.reg_cache.invalidate_acc();
                        return;
                    }
                }
            }
            self.float_operand_to_reg(src, IrType::F64, "d0");
            self.store_float_reg(dest, IrType::F64, "d0");
            self.state.reg_cache.invalidate_acc();
            return;
        }
        // F64 values with FP register assignments (from the Phase 3 scan):
        // copy via the FP register file, never bouncing through x0/stack.
        let dest_fp = self
            .get_phys_reg_for_value(dest.0)
            .filter(|r| is_arm_fp_phys(*r));
        let src_fp = src_value
            .and_then(|v| self.get_phys_reg_for_value(v.0))
            .filter(|r| is_arm_fp_phys(*r));
        if dest_fp.is_some() || src_fp.is_some() {
            match (dest_fp, src_fp) {
                (Some(d), Some(s)) => {
                    if d != s {
                        self.state.emit_fmt(format_args!(
                            "    fmov {}, {}",
                            arm_fp_name(d, IrType::F64),
                            arm_fp_name(s, IrType::F64)
                        ));
                    }
                }
                // Register-held src, stack-homed dest: direct `str dN, [slot]`.
                (None, Some(s))
                    if !self.state.is_alloca(dest.0) && self.state.get_slot(dest.0).is_some() =>
                {
                    let slot = self.state.get_slot(dest.0).unwrap();
                    self.emit_store_to_sp(&arm_fp_name(s, IrType::F64), slot.0, "str");
                }
                _ => {
                    self.float_operand_to_reg(src, IrType::F64, "d0");
                    self.store_float_reg(dest, IrType::F64, "d0");
                }
            }
            self.state.reg_cache.invalidate_acc();
            return;
        }
        let dest_phys = self.get_phys_reg_for_value(dest.0);
        let src_phys = src_value.and_then(|v| self.get_phys_reg_for_value(v.0));
        match (dest_phys, src_phys) {
            (Some(d), Some(s)) => {
                if d.0 != s.0 {
                    self.emit_reg_to_reg_move(s, d);
                }
                self.state.reg_cache.invalidate_acc();
            }
            (Some(d), None) => {
                self.emit_load_operand(src);
                self.emit_acc_to_phys_reg(d);
                self.state.reg_cache.invalidate_acc();
            }
            _ => {
                self.emit_load_operand(src);
                self.emit_store_result(dest);
            }
        }

        // F128 copies must propagate full-precision source tracking — the
        // f128 operand loaders choose between a 16-byte slot load and the
        // lossy f64-extend fallback based on this entry (see the same
        // propagation in the shared default impl). Without it, a Copy
        // through an untracked temporary downgrades every later compare or
        // store of the copy to extend(f64(low qword)).
        if let Operand::Value(sv) = src {
            self.state.track_f128_copy(dest.0, sv.0);
        }
    }
    fn emit_save_acc(&mut self) {
        self.state.emit("    mov x1, x0");
    }
    fn emit_add_secondary_to_acc(&mut self) {
        self.state.emit("    add x0, x1, x0");
    }
    fn emit_gep_add_const_to_acc(&mut self, offset: i64) {
        if offset != 0 {
            self.emit_add_imm_to_acc_impl(offset);
        }
    }

    /// Register-direct GEP: `add dest_reg, base_reg, #imm` with no accumulator
    /// round-trip. Covers the pointer-marching pattern in every array/struct
    /// loop (`p += stride`), which otherwise costs mov+add+mov per iteration.
    fn emit_gep_reg_const(&mut self, dest: &Value, base: &Value, offset: i64) -> bool {
        let base_reg = self
            .get_phys_reg_for_value(base.0)
            .filter(|r| !is_arm_fp_phys(*r));
        let dest_reg = self
            .get_phys_reg_for_value(dest.0)
            .filter(|r| !is_arm_fp_phys(*r));
        let (Some(br), Some(dr)) = (base_reg, dest_reg) else {
            return false;
        };
        let b = callee_saved_name(br);
        let d = callee_saved_name(dr);
        if (0..=4095).contains(&offset) {
            self.state
                .emit_fmt(format_args!("    add {}, {}, #{}", d, b, offset));
        } else if offset < 0 && (-offset) <= 4095 {
            self.state
                .emit_fmt(format_args!("    sub {}, {}, #{}", d, b, -offset));
        } else {
            return false;
        }
        self.state.reg_cache.invalidate_acc();
        true
    }
    fn emit_acc_to_secondary(&mut self) {
        self.state.emit("    mov x1, x0");
    }
    fn emit_reg_to_acc(&mut self, reg: PhysReg) {
        self.state
            .emit_fmt(format_args!("    mov x0, {}", callee_saved_name(reg)));
        // x0 no longer holds whatever the cache recorded. x86-64 and i686
        // both invalidate here; ARM did not, so the default emit_gep's
        // general path (`emit_reg_to_acc(base); emit_acc_to_secondary();
        // emit_load_operand(offset)`) hit a stale acc entry for the OFFSET
        // and skipped its load — the address became base+base and hash_table
        // dereferenced table[h]+table[h] (SIGSEGV at -O2 once LICM hoisted
        // the GlobalAddr into a register home). Same bug class as levkropp
        // f958b6a's emit_load_indexed_impl cache-wipe finding.
        self.state.reg_cache.invalidate_acc();
    }
    fn emit_reg_to_secondary(&mut self, reg: PhysReg) {
        // Single home->secondary move for the default emit_gep's general
        // path: staging a register-resident base must not pass through the
        // accumulator (which may still hold the live GEP offset).  x1 is an
        // untracked scratch in the ARM cache, so no invalidation is needed.
        self.state
            .emit_fmt(format_args!("    mov x1, {}", callee_saved_name(reg)));
    }
    fn emit_reg_to_addr(&mut self, reg: PhysReg) {
        self.state
            .emit_fmt(format_args!("    mov x9, {}", callee_saved_name(reg)));
    }
    fn emit_memcpy_store_dest_from_acc(&mut self) {
        // The shared memcpy skeleton resolves the destination first into the
        // architecture address register (x9), then resolves the source.  On ARM
        // source resolution also uses x9 as its accumulator, so a register- or
        // over-aligned source used to overwrite a register destination:
        //   mov x9, <dest>; mov x9, <src>; mov x10, x9; copy [x10] -> [x9]
        // i.e. source copied to itself.  Save the destination in x11 until the
        // source hook has copied x9 to x10; emit_memcpy_impl may freely reuse
        // x11 afterwards.
        self.state.emit("    mov x11, x9");
    }
    fn emit_memcpy_store_src_from_acc(&mut self) {
        self.state.emit("    mov x10, x9");
        self.state.emit("    mov x9, x11");
    }
    fn emit_call_spill_fptr(&mut self, func_ptr: &Operand) {
        self.operand_to_x0(func_ptr);
        self.state.emit("    str x0, [sp, #-16]!");
    }
    fn emit_call_fptr_spill_size(&self) -> usize {
        16
    }
    fn emit_call_move_f32_to_acc(&mut self) {
        self.state.emit("    fmov w0, s0");
    }
    fn emit_call_move_f64_to_acc(&mut self) {
        self.state.emit("    fmov x0, d0");
    }

    // AArch64 ABI: sret pointer goes in x8, not x0.
    fn sret_uses_dedicated_reg(&self) -> bool {
        true
    }
    fn emit_unaryop(
        &mut self,
        dest: &Value,
        op: crate::ir::reexports::IrUnaryOp,
        src: &Operand,
        ty: IrType,
    ) {
        // `-x` stays in the FP domain: one `fneg` (`emit_float_neg_reg`).
        if op == crate::ir::reexports::IrUnaryOp::Neg && matches!(ty, IrType::F32 | IrType::F64) {
            self.emit_float_neg_reg(dest, src, ty);
            return;
        }
        crate::backend::traits::emit_unaryop_default(self, dest, op, src, ty);
    }
    fn emit_call_sret_setup(&mut self, sret_operand: &Operand, total_sp_adjust: i64) {
        let slot_adjust = if self.state.has_dyn_alloca {
            0
        } else {
            total_sp_adjust
        };
        let needs_adjusted = total_sp_adjust > 0;
        self.emit_load_arg_to_reg(sret_operand, "x8", slot_adjust, 0, needs_adjusted);
        // The callee stores its result through x8.
        if let Some(reads) = self.call_gp_reads.as_mut() {
            *reads |= 1 << 8;
        }
    }

    // ---- Inline asm / intrinsics (kept inline - has extra logic) ----
    fn emit_toplevel_asm(&mut self, template: &str) {
        let (open, close) = super::asm_emitter::USER_ASM_MARKERS;
        self.state.emit(open);
        self.state.emit(template);
        // Always terminate the region, including after user-authored APP
        // comments. No later compiler instruction may inherit the exemption.
        self.state.emit(close);
    }

    fn emit_raw_inline_asm(&mut self, template: &str) {
        self.emit_toplevel_asm(template);
    }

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
    }
    fn emit_intrinsic(
        &mut self,
        dest: &Option<Value>,
        op: &IntrinsicOp,
        dest_ptr: &Option<Value>,
        args: &[Operand],
    ) {
        self.emit_intrinsic_arm(dest, op, dest_ptr, args);
    }

    // ---- Float binop body uses different name ----
    fn emit_float_binop_impl(&mut self, mnemonic: &str, ty: IrType) {
        self.emit_float_binop_body(mnemonic, ty)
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
        fn emit_typed_store_indirect(&mut self, instr: &'static str, ty: IrType) => emit_typed_store_indirect_impl;
        fn emit_typed_load_indirect(&mut self, instr: &'static str) => emit_typed_load_indirect_impl;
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
        fn emit_f128_neg(&mut self, dest: &Value, src: &Operand) => emit_f128_neg_impl;
        fn emit_int_neg(&mut self, ty: IrType) => emit_int_neg_impl;
        fn emit_int_not(&mut self, ty: IrType) => emit_int_not_impl;
        fn emit_int_clz(&mut self, ty: IrType) => emit_int_clz_impl;
        fn emit_int_ctz(&mut self, ty: IrType) => emit_int_ctz_impl;
        fn emit_int_bswap(&mut self, ty: IrType) => emit_int_bswap_impl;
        fn emit_int_bitreverse(&mut self, ty: IrType) => emit_int_bitreverse_impl;
        fn emit_int_popcount(&mut self, ty: IrType) => emit_int_popcount_impl;
        fn emit_int_parity(&mut self, ty: IrType) => emit_int_parity_impl;
        fn emit_int_binop(&mut self, dest: &Value, op: IrBinOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_int_binop_impl;
        fn emit_copy_i128(&mut self, dest: &Value, src: &Operand) => emit_copy_i128_impl;
        // comparison
        fn emit_float_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_float_cmp_impl;
        fn emit_int_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_int_cmp_impl;
        fn emit_f128_cmp(&mut self, dest: &Value, op: IrCmpOp, lhs: &Operand, rhs: &Operand) => emit_f128_cmp_impl;
        fn emit_fused_cmp_branch(&mut self, op: IrCmpOp, lhs: &Operand, rhs: &Operand, ty: IrType, true_label: &str, false_label: &str) => emit_fused_cmp_branch_impl;
        fn emit_fused_bit_test_branch_blocks(&mut self, base: &Operand, index: &Operand, ty: IrType, true_block: BlockId, false_block: BlockId) => emit_fused_bit_test_branch_blocks_impl;
        fn emit_fused_bit_test_cmp(&mut self, dest: &Value, base: &Operand, index: &Operand, ty: IrType, bit_clear: bool) -> bool => emit_fused_bit_test_cmp_impl;
        fn emit_fused_cmp_select(&mut self, op: IrCmpOp, lhs: &Operand, rhs: &Operand, cmp_ty: IrType, true_val: &Operand, false_val: &Operand, dest: &Value, sel_ty: IrType) => emit_fused_cmp_select_impl;
        fn emit_conditional_increment_select(&mut self, dest: &Value, cond: &Operand, base: &Operand, increment_on_true: bool, ty: IrType) => emit_conditional_increment_select_impl;
        fn emit_fused_cmp_conditional_increment_select(&mut self, op: IrCmpOp, lhs: &Operand, rhs: &Operand, cmp_ty: IrType, base: &Operand, increment_on_true: bool, dest: &Value, sel_ty: IrType) => emit_fused_cmp_conditional_increment_select_impl;
        fn emit_select(&mut self, dest: &Value, cond: &Operand, true_val: &Operand, false_val: &Operand, ty: IrType) => emit_select_impl;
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
        fn emit_call_store_i128_result(&mut self, dest: &Value) => emit_call_store_i128_result_impl;
        fn emit_call_store_f128_result(&mut self, dest: &Value) => emit_call_store_f128_result_impl;
        fn emit_call_store_result(&mut self, dest: &Value, return_type: IrType) => emit_call_store_result_impl;
        fn arm_sibcall_candidate(&mut self, info: &crate::ir::reexports::CallInfo) => arm_sibcall_candidate_impl;
        fn emit_call_store_fp_agg_return(&mut self, buffer: &Operand, class: crate::common::types::FpAggClass, dest: Option<&Value>) => emit_call_store_fp_agg_return_impl;
        fn set_call_ret_is_f128_sse(&mut self, is_f128: bool) => set_call_ret_is_f128_sse_impl;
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
        fn emit_va_arg_struct(&mut self, dest_ptr: &Value, va_list_ptr: &Value, size: usize, align: usize) => emit_va_arg_struct_impl;
        fn emit_va_arg_hfa(&mut self, dest_ptr: &Value, va_list_ptr: &Value, size: usize, align: usize, member_size: usize, count: usize) => emit_va_arg_hfa_impl;
        // returns
        fn current_return_type(&self) -> IrType => current_return_type_impl;
        fn emit_return_i128_to_regs(&mut self) => emit_return_i128_to_regs_impl;
        fn emit_return_f128_to_reg(&mut self) => emit_return_f128_to_reg_impl;
        fn emit_return(&mut self, val: Option<&Operand>, frame_size: i64) => emit_return_impl;
        fn emit_return_f32_to_reg(&mut self) => emit_return_f32_to_reg_impl;
        fn emit_return_f64_to_reg(&mut self) => emit_return_f64_to_reg_impl;
        fn emit_return_int_to_reg(&mut self) => emit_return_int_to_reg_impl;
        fn emit_get_return_f64_second(&mut self, dest: &Value) => emit_get_return_f64_second_impl;
        fn emit_set_return_f64_second(&mut self, src: &Operand) => emit_set_return_f64_second_impl;
        fn emit_get_return_f32_second(&mut self, dest: &Value) => emit_get_return_f32_second_impl;
        fn emit_set_return_f32_second(&mut self, src: &Operand) => emit_set_return_f32_second_impl;
        fn emit_get_return_f128_second(&mut self, dest: &Value) => emit_get_return_f128_second_impl;
        fn emit_set_return_f128_second(&mut self, src: &Operand) => emit_set_return_f128_second_impl;
        // atomics
        fn emit_atomic_rmw(&mut self, dest: &Value, op: AtomicRmwOp, ptr: &Operand, val: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_rmw_impl;
        fn emit_atomic_cmpxchg(&mut self, dest: &Value, ptr: &Operand, expected: &Operand, desired: &Operand, ty: IrType, success_ordering: AtomicOrdering, failure_ordering: AtomicOrdering, returns_bool: bool) => emit_atomic_cmpxchg_impl;
        fn emit_atomic_load(&mut self, dest: &Value, ptr: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_load_impl;
        fn emit_atomic_store(&mut self, ptr: &Operand, val: &Operand, ty: IrType, ordering: AtomicOrdering) => emit_atomic_store_impl;
        fn emit_fence(&mut self, ordering: AtomicOrdering) => emit_fence_impl;
        // float binop
        fn emit_float_binop(&mut self, dest: &Value, op: crate::backend::cast::FloatOp, lhs: &Operand, rhs: &Operand, ty: IrType) => emit_float_binop_impl;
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
    }

    /// F128 libcall results live in q0 on aarch64: store all 16 bytes.
    fn emit_store_f128_xmm0(&mut self, dest: &Value) {
        if let Some(slot) = self.state.get_slot(dest.0) {
            self.emit_store_to_sp("q0", slot.0, "str");
        }
        self.state.reg_cache.invalidate_acc();
    }

    // (macro block continues)
    delegate_to_impl! {
        fn emit_float_to_i128_call(&mut self, src: &Operand, to_signed: bool, from_ty: IrType) => emit_float_to_i128_call_impl;
        fn emit_i128_cmp_eq(&mut self, is_ne: bool) => emit_i128_cmp_eq_impl;
        fn emit_i128_cmp_ordered(&mut self, op: IrCmpOp) => emit_i128_cmp_ordered_impl;
        fn emit_i128_cmp_store_result(&mut self, dest: &Value) => emit_i128_cmp_store_result_impl;
    }
}

impl Default for ArmCodegen {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod compare_immediate_tests {
    use super::*;

    #[test]
    fn narrow_unsigned_constants_zero_extend_to_machine_width() {
        assert_eq!(
            ArmCodegen::normalized_cmp_const(&IrConst::I16(-2), IrType::U16),
            Some(65_534)
        );
        assert_eq!(
            ArmCodegen::normalized_cmp_const(&IrConst::I8(-2), IrType::U8),
            Some(254)
        );
        assert_eq!(
            ArmCodegen::const_as_cmn_imm12(&IrConst::I16(-2), IrType::U16),
            None
        );
        assert_eq!(
            ArmCodegen::const_as_cmp_imm12(&IrConst::I8(-2), IrType::U8),
            Some((254, 0))
        );
    }

    #[test]
    fn signed_and_full_width_negative_constants_use_cmn() {
        assert_eq!(
            ArmCodegen::normalized_cmp_const(&IrConst::I16(-2), IrType::I16),
            Some(u32::MAX as u64 - 1)
        );
        assert_eq!(
            ArmCodegen::const_as_cmn_imm12(&IrConst::I16(-2), IrType::I16),
            Some((2, 0))
        );
        assert_eq!(
            ArmCodegen::const_as_cmn_imm12(&IrConst::I32(-2), IrType::U32),
            Some((2, 0))
        );
        assert_eq!(
            ArmCodegen::const_as_cmn_imm12(&IrConst::I64(-2), IrType::U64),
            Some((2, 0))
        );
    }
}

#[cfg(test)]
mod switch_jump_table_tests {
    use super::*;

    fn emit(val: Operand, cases: &[(i64, BlockId)], ty: IrType) -> String {
        let mut cg = ArmCodegen::new();
        cg.emit_switch_jump_table(&val, cases, &BlockId(90), ty);
        cg.state.out.buf
    }

    #[test]
    fn signed_i32_negative_cases_use_a_32bit_index() {
        let asm = emit(
            Operand::Const(IrConst::I32(-3)),
            &[
                (-3, BlockId(1)),
                (-2, BlockId(2)),
                (0, BlockId(3)),
                (2, BlockId(4)),
                (4, BlockId(5)),
            ],
            IrType::I32,
        );
        assert!(asm.contains("add w0, w0, #3"), "{asm}");
        assert!(asm.contains("cmp w0, #8"), "{asm}");
        assert!(asm.contains("[x17, x0, lsl #2]"), "{asm}");
        assert!(!asm.contains("add x0, x0, #3"), "{asm}");
        assert!(!asm.contains("cmp x0, #8"), "{asm}");
    }

    #[test]
    fn zero_based_narrow_switches_define_the_upper_index_half() {
        for ty in [
            IrType::I8,
            IrType::U8,
            IrType::I16,
            IrType::U16,
            IrType::I32,
            IrType::U32,
        ] {
            let asm = emit(
                Operand::Const(IrConst::I32(0)),
                &[(0, BlockId(1)), (1, BlockId(2)), (2, BlockId(3))],
                ty,
            );
            assert!(asm.contains("mov w0, w0"), "{ty:?}: {asm}");
            assert!(asm.contains("cmp w0, #3"), "{ty:?}: {asm}");
            assert!(asm.contains("[x17, x0, lsl #2]"), "{ty:?}: {asm}");
        }
    }

    #[test]
    fn i64_switch_index_remains_64bit() {
        let asm = emit(
            Operand::Const(IrConst::I64(-3)),
            &[(-3, BlockId(1)), (-2, BlockId(2)), (0, BlockId(3))],
            IrType::I64,
        );
        assert!(asm.contains("add x0, x0, #3"), "{asm}");
        assert!(asm.contains("cmp x0, #4"), "{asm}");
        assert!(!asm.contains("add w0, w0, #3"), "{asm}");
        assert!(!asm.contains("cmp w0, #4"), "{asm}");
    }

    #[test]
    fn i64_min_switch_base_uses_subtraction_not_an_overflowed_immediate() {
        let asm = emit(
            Operand::Const(IrConst::I64(i64::MIN)),
            &[
                (i64::MIN, BlockId(1)),
                (i64::MIN + 1, BlockId(2)),
                (i64::MIN + 2, BlockId(3)),
                (i64::MIN + 3, BlockId(4)),
                (i64::MIN + 4, BlockId(5)),
            ],
            IrType::I64,
        );
        assert!(asm.contains("sub x0, x0, x17"), "{asm}");
        assert!(asm.contains("cmp x0, #5"), "{asm}");
        assert!(!asm.contains("#-9223372036854775808"), "{asm}");
    }
}

#[cfg(test)]
mod indexed_fold_contract_tests {
    use super::*;
    use crate::backend::generation::IndexedGepInfo;

    fn gep_info(access_tys: Vec<IrType>, shift: u8) -> IndexedGepInfo {
        IndexedGepInfo {
            base: Value(1),
            index: Value(2),
            shift,
            disp: 0,
            orig_offset: Value(3),
            access_tys,
            index_ty: IrType::I32,
            feeds_store: false,
        }
    }

    /// GPR-homed address registers (PhysReg 0/1 are outside the
    /// `is_arm_fp_phys` ranges), isolating the TYPE verdict from the
    /// home checks.
    fn gpr_homed_cg() -> ArmCodegen {
        let mut cg = ArmCodegen::new();
        cg.reg_assignments.insert(1, PhysReg(0));
        cg.reg_assignments.insert(2, PhysReg(1));
        cg.value_types.insert(2, IrType::I64);
        cg
    }

    #[test]
    fn decider_accepts_every_emitter_armed_type() {
        let cg = gpr_homed_cg();
        // A shifted register offset must scale by the memory access width.
        for ty in [IrType::F64, IrType::D64] {
            assert!(
                cg.indexed_fold_ok(&gep_info(vec![ty], 3)),
                "{ty:?} must fold: the emitter's 64-bit arms move it width-exactly"
            );
        }
        // D32 rides the w-view arms exactly like U32 (zero-extending);
        // F32 rides the s-view arms.
        for ty in [IrType::F32, IrType::D32] {
            assert!(
                cg.indexed_fold_ok(&gep_info(vec![ty], 2)),
                "{ty:?} must fold: the emitter's 32-bit-view arms move it width-exactly"
            );
        }
        for ty in [IrType::I64, IrType::U64, IrType::Ptr] {
            assert!(
                cg.indexed_fold_ok(&gep_info(vec![ty], 3)),
                "{ty:?} must fold"
            );
        }
        for ty in [
            IrType::I8,
            IrType::U8,
            IrType::I16,
            IrType::U16,
            IrType::I32,
            IrType::U32,
        ] {
            assert!(
                cg.indexed_fold_ok(&gep_info(vec![ty], 0)),
                "{ty:?} must fold unshifted"
            );
        }
    }

    #[test]
    fn decider_refuses_map_excluded_types() {
        let cg = gpr_homed_cg();
        // F128 and wide ints are map-excluded upstream and refused here
        // too. (D32 used to be refused as well, before the emitter grew
        // width-exact w-view arms for it; it now folds — see the accept
        // test above.)
        for ty in [IrType::F128, IrType::I128, IrType::U128] {
            assert!(
                !cg.indexed_fold_ok(&gep_info(vec![ty], 2)),
                "{ty:?} must be refused before the fold is guaranteed"
            );
        }
    }

    #[test]
    fn decider_mirrors_the_shift_guard() {
        let cg = gpr_homed_cg();
        assert!(cg.indexed_fold_ok(&gep_info(vec![IrType::F32], 2)));
        assert!(!cg.indexed_fold_ok(&gep_info(vec![IrType::F32], 3)));
        assert!(!cg.indexed_fold_ok(&gep_info(vec![IrType::F64], 2)));
        assert!(cg.indexed_fold_ok(&gep_info(vec![IrType::U16], 1)));
        assert!(!cg.indexed_fold_ok(&gep_info(vec![IrType::F32], 4)));
    }

    #[test]
    fn indexed_width_is_required_before_suppressing_producers() {
        let mut cg = gpr_homed_cg();
        cg.value_types.remove(&2);
        assert!(!cg.indexed_fold_ok(&gep_info(vec![IrType::U8], 0)));
        assert!(!cg.emit_load_indexed_impl(&Value(100), &Value(1), &Value(2), 0, IrType::U8));
        assert!(cg.state.out.buf.is_empty());
    }

    #[test]
    fn indexed_load_extends_the_actual_integer_width() {
        for (ty, extension) in [
            (IrType::I32, "sxtw #0"),
            (IrType::U32, "uxtw #0"),
            (IrType::I8, "sxtb"),
            (IrType::U8, "uxtb"),
            (IrType::I16, "sxth"),
            (IrType::U16, "uxth"),
        ] {
            let mut cg = gpr_homed_cg();
            cg.value_types.insert(2, ty);
            cg.reg_assignments.insert(100, PhysReg(2));
            assert!(cg.indexed_fold_ok(&gep_info(vec![IrType::U8], 0)));
            assert!(cg.emit_load_indexed_impl(&Value(100), &Value(1), &Value(2), 0, IrType::U8));
            assert!(
                cg.state.out.buf.contains(extension),
                "{ty:?}: {}",
                cg.state.out.buf
            );
        }
    }

    #[test]
    fn d32_indexed_load_and_store_move_through_w_regs() {
        // GP-homed dest: `ldr wN, [xB, xI, lsl #2]` — never the x view
        // (a 64-bit load would over-read the packed array element).
        let mut cg = gpr_homed_cg();
        cg.reg_assignments.insert(100, PhysReg(2));
        assert!(cg.emit_load_indexed_impl(&Value(100), &Value(1), &Value(2), 2, IrType::D32));
        let buf = &cg.state.out.buf;
        assert!(
            buf.contains("ldr w") && buf.contains("lsl #2"),
            "D32 indexed load must use the w view, got: {buf:?}"
        );
        assert!(
            !buf.contains("ldr x"),
            "no 64-bit load for D32, got: {buf:?}"
        );

        // GP-homed source: `str wN, [...]` — never the x view (a 64-bit
        // store would clobber the neighboring element).
        let mut cg = gpr_homed_cg();
        cg.reg_assignments.insert(101, PhysReg(2));
        assert!(cg.emit_store_indexed_impl(
            &Operand::Value(Value(101)),
            &Value(1),
            &Value(2),
            2,
            IrType::D32
        ));
        let buf = &cg.state.out.buf;
        assert!(
            buf.contains("str w") && buf.contains("lsl #2"),
            "D32 indexed store must use the w view, got: {buf:?}"
        );
        assert!(
            !buf.contains("str x"),
            "no 64-bit store for D32, got: {buf:?}"
        );
    }

    #[test]
    fn d32_indexed_const_store_uses_str_w0() {
        // Unhomed constant: materialize into x0, then `str w0` (the low
        // 32 bits carry the value; the store must not touch x0's view).
        let mut cg = gpr_homed_cg();
        assert!(cg.emit_store_indexed_impl(
            &Operand::Const(IrConst::D32(5)),
            &Value(1),
            &Value(2),
            2,
            IrType::D32
        ));
        let buf = &cg.state.out.buf;
        assert!(
            buf.contains("str w0, ["),
            "D32 indexed const store must use `str w0`, got: {buf:?}"
        );
        assert!(
            !buf.contains("str x0"),
            "no 64-bit store for D32, got: {buf:?}"
        );
    }

    #[test]
    fn decimal_zero_indexed_stores_use_zero_regs() {
        // `D32(0)` carries the exact zero bits: `str wzr` is exact and
        // skips the per-iteration materialization.
        let mut cg = gpr_homed_cg();
        assert!(cg.emit_store_indexed_impl(
            &Operand::Const(IrConst::D32(0)),
            &Value(1),
            &Value(2),
            2,
            IrType::D32
        ));
        assert!(
            cg.state.out.buf.contains("str wzr, ["),
            "D32(0) indexed store must use `str wzr`, got: {:?}",
            cg.state.out.buf
        );

        // `D64(0)` likewise through `str xzr` at the 8-byte scale.
        let mut cg = gpr_homed_cg();
        assert!(cg.emit_store_indexed_impl(
            &Operand::Const(IrConst::D64(0)),
            &Value(1),
            &Value(2),
            3,
            IrType::D64
        ));
        assert!(
            cg.state.out.buf.contains("str xzr, ["),
            "D64(0) indexed store must use `str xzr`, got: {:?}",
            cg.state.out.buf
        );
    }

    #[test]
    fn d32_indexed_large_const_store_stays_encodable() {
        // A D32 constant past imm16 (garden-variety decimal literals all
        // are: 2.0DF = 0x32000014) must materialize through movz/movk, not
        // a bare `mov x0, #N` — GAS rejects the latter as unencodable.
        let mut cg = gpr_homed_cg();
        assert!(cg.emit_store_indexed_impl(
            &Operand::Const(IrConst::D32(0xdead_beef)),
            &Value(1),
            &Value(2),
            2,
            IrType::D32
        ));
        let buf = &cg.state.out.buf;
        assert!(
            !buf.contains("mov x0, #3735928559"),
            "unencodable mov for large D32 const, got: {buf:?}"
        );
        assert!(
            buf.contains("movz x0, #48879") && buf.contains("movk x0, #57005, lsl #16"),
            "large D32 const must materialize via movz/movk, got: {buf:?}"
        );
        assert!(
            buf.contains("str w0, ["),
            "D32 indexed const store must use `str w0`, got: {buf:?}"
        );
    }
}

#[cfg(test)]
mod operand_const_materialization_tests {
    use super::*;

    fn materialize(c: IrConst) -> String {
        let mut cg = ArmCodegen::new();
        cg.operand_to_x0(&Operand::Const(c));
        cg.state.out.buf.clone()
    }

    #[test]
    fn d32_small_const_is_one_mov() {
        // Through imm16 the movz alias is a single encodable `mov`.
        for (v, want) in [
            (0u32, "mov x0, #0"),
            (5, "mov x0, #5"),
            (65535, "mov x0, #65535"),
        ] {
            let buf = materialize(IrConst::D32(v));
            assert!(
                buf.contains(want) && !buf.contains("movz") && !buf.contains("movk"),
                "D32({v}) must be one `{want}`, got: {buf:?}"
            );
        }
    }

    #[test]
    fn d32_large_const_uses_movz_movk() {
        // Past imm16 a bare `mov` is unencodable: movz/movk instead.
        // 0xDEADBEEF = low half 48879, high half 57005.
        let buf = materialize(IrConst::D32(0xdead_beef));
        assert!(
            !buf.contains("mov x0, #"),
            "no bare mov for D32 past imm16, got: {buf:?}"
        );
        assert!(
            buf.contains("movz x0, #48879") && buf.contains("movk x0, #57005, lsl #16"),
            "D32(0xDEADBEEF) must be movz+movk, got: {buf:?}"
        );
    }

    #[test]
    fn d32_shifted_halfword_is_one_movz() {
        // One nonzero halfword above the low 16 bits is a single
        // shifted `movz` — optimal, and never a bare `mov` (which has
        // no shift field and would be unencodable here).
        let buf = materialize(IrConst::D32(0xffff_0000));
        assert!(
            buf.contains("movz x0, #65535, lsl #16")
                && !buf.contains("movk")
                && !buf.contains("movn"),
            "D32(0xFFFF0000) must be one shifted movz, got: {buf:?}"
        );
    }
}

#[cfg(test)]
mod integer_compare_register_class_tests {
    use super::*;

    #[test]
    fn fp_homes_have_no_gp_alias_and_compare_via_bit_transfer() {
        for reg in [PhysReg(32), PhysReg(38), PhysReg(40), PhysReg(55)] {
            let mut cg = ArmCodegen::new();
            cg.reg_assignments.insert(1, reg);
            assert_eq!(cg.value_reg_name(&Value(1)), None);
            cg.emit_int_cmp_insn(
                &Operand::Value(Value(1)),
                &Operand::Const(IrConst::I64(0)),
                IrType::I64,
            );
            assert!(
                cg.state.out.buf.contains("fmov x0, d"),
                "{}",
                cg.state.out.buf
            );
            assert!(cg.state.out.buf.contains("cmp x0, #0"));
        }
    }

    #[test]
    fn gp_homes_keep_the_one_instruction_compare_path() {
        let mut cg = ArmCodegen::new();
        cg.reg_assignments.insert(1, PhysReg(19));
        assert_eq!(cg.value_reg_name(&Value(1)), Some(("x19", "w19")));
        cg.emit_int_cmp_insn(
            &Operand::Value(Value(1)),
            &Operand::Const(IrConst::I64(0)),
            IrType::I64,
        );
        assert_eq!(cg.state.out.buf.trim(), "cmp x19, #0");
    }
}

#[cfg(test)]
mod condition_width_tests {
    use super::*;
    use crate::ir::reexports::BlockId;

    fn cg_with(ty: IrType, home: PhysReg) -> ArmCodegen {
        let mut cg = ArmCodegen::new();
        cg.reg_assignments.insert(5, home);
        cg.value_types.insert(5, ty);
        cg
    }

    /// AAPCS64 leaves the bits above a 32-bit argument or result
    /// unspecified, so a branch on an `int` (or narrower, canonical) value
    /// tests the W view; a 64-bit value keeps the X view.
    #[test]
    fn branch_on_a_narrow_condition_reads_the_w_view() {
        for (ty, want) in [
            (IrType::I32, "cbnz w19, .LBB1"),
            (IrType::U32, "cbnz w19, .LBB1"),
            (IrType::U8, "cbnz w19, .LBB1"),
            (IrType::I16, "cbnz w19, .LBB1"),
            (IrType::I64, "cbnz x19, .LBB1"),
            (IrType::Ptr, "cbnz x19, .LBB1"),
        ] {
            let mut cg = cg_with(ty, PhysReg(19));
            cg.emit_cond_branch_blocks(&Operand::Value(Value(5)), BlockId(1), BlockId(2));
            assert!(
                cg.state.out.buf.contains(want),
                "{ty:?}: {}",
                cg.state.out.buf
            );
        }
    }

    /// The select's zero test reads exactly the condition's width.
    #[test]
    fn select_zero_test_reads_the_condition_width() {
        for (ty, want) in [
            (IrType::I32, "cmp w19, #0"),
            (IrType::U8, "cmp w19, #0"),
            (IrType::U64, "cmp x19, #0"),
        ] {
            let mut cg = cg_with(ty, PhysReg(19));
            cg.emit_select_cond_cmp_for_test(&Operand::Value(Value(5)));
            assert_eq!(cg.state.out.buf.trim(), want, "{ty:?}");
        }
        // The fixed conditional-increment leaf reads a parameter condition
        // in its ABI register, where nothing canonicalized it.
        for (bytes, want) in [
            (1, "tst w2, #0xff"),
            (2, "tst w2, #0xffff"),
            (4, "cmp w2, #0"),
            (8, "cmp x2, #0"),
        ] {
            let mut cg = cg_with(IrType::U8, PhysReg(2));
            cg.conditional_increment_leaf = true;
            cg.conditional_increment_leaf_condition_bytes = bytes;
            cg.emit_select_cond_cmp_for_test(&Operand::Value(Value(5)));
            assert_eq!(cg.state.out.buf.trim(), want, "{bytes} bytes");
        }
    }
}
